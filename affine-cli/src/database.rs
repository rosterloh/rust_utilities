//! Database blocks (`affine:database`) and simple tables (`affine:table`).
//!
//! Database block:
//! ```text
//! prop:title    Y.Text
//! prop:columns  Y.Array<Y.Map { id, name, type, width, data: Y.Map }>   // first is the title column
//! prop:views    Y.Array<Y.Map { id, name, mode: table|kanban, columns: Y.Array<{id,width,hide}>,
//!                                filter, groupBy, sort, header }>
//! prop:cells    Y.Map<rowId, Y.Map<columnId, Y.Map { columnId, value }>>
//! sys:children  row ids; each row is an affine:paragraph whose prop:text is the row title
//! ```
//! Table block (flat dot keys on the block map):
//! ```text
//! prop:rows.<rowId>.rowId / .order       prop:columns.<colId>.columnId / .order / .width
//! prop:cells.<rowId>:<colId>.text  (Y.Text)
//! ```

use anyhow::Result;
use serde::Serialize;
use serde_json::{Map as JsonMap, Value, json};
use yrs::{
    Any, Array, ArrayPrelim, ArrayRef, Map, MapPrelim, MapRef, Out, ReadTxn, TransactionMut,
};

use crate::blocks::{self, RichText};
use crate::error::{CliError, ErrorCode};
use crate::fail;
use crate::ydoc::{self, Delta, order};

const SELECT_COLORS: &[&str] = &[
    "var(--affine-tag-blue)",
    "var(--affine-tag-green)",
    "var(--affine-tag-red)",
    "var(--affine-tag-orange)",
    "var(--affine-tag-purple)",
    "var(--affine-tag-yellow)",
    "var(--affine-tag-teal)",
    "var(--affine-tag-pink)",
    "var(--affine-tag-gray)",
];

pub const COLUMN_TYPES: &[&str] = &[
    "rich-text",
    "number",
    "checkbox",
    "select",
    "multi-select",
    "date",
    "link",
];

// ── creation ───────────────────────────────────────────────────────────────────

fn push_map(txn: &mut TransactionMut, array: &ArrayRef) -> MapRef {
    array.push_back(txn, MapPrelim::default())
}

fn add_option(txn: &mut TransactionMut, options: &ArrayRef, value: &str) -> String {
    let n = options.len(txn) as usize;
    let opt = push_map(txn, options);
    let id = ydoc::new_id();
    ydoc::set_str(txn, &opt, "id", &id);
    ydoc::set_str(txn, &opt, "value", value);
    ydoc::set_str(txn, &opt, "color", SELECT_COLORS[n % SELECT_COLORS.len()]);
    id
}

fn column_data(txn: &mut TransactionMut, column: &MapRef, kind: &str, options: &[String]) {
    // AFFiNE's cell renderers read `data` without fallbacks; blank cells otherwise.
    let data = ydoc::new_map(txn, column, "data");
    match kind {
        "number" => {
            ydoc::set_any(txn, &data, "decimal", Any::from(0i64));
            ydoc::set_str(txn, &data, "format", "number");
        }
        "select" | "multi-select" => {
            let opts = ydoc::new_array(txn, &data, "options");
            for o in options {
                add_option(txn, &opts, o);
            }
        }
        _ => {}
    }
}

fn push_column(
    txn: &mut TransactionMut,
    columns: &ArrayRef,
    name: &str,
    kind: &str,
    width: i64,
    options: &[String],
) -> String {
    let id = ydoc::new_id();
    let col = push_map(txn, columns);
    ydoc::set_str(txn, &col, "id", &id);
    ydoc::set_str(txn, &col, "name", name);
    ydoc::set_str(txn, &col, "type", kind);
    ydoc::set_any(txn, &col, "width", Any::from(width));
    column_data(txn, &col, kind, options);
    id
}

fn push_view_column(
    txn: &mut TransactionMut,
    view_columns: &ArrayRef,
    id: &str,
    width: i64,
    hide: bool,
) {
    let c = push_map(txn, view_columns);
    ydoc::set_str(txn, &c, "id", id);
    ydoc::set_any(txn, &c, "width", Any::from(width));
    ydoc::set_any(txn, &c, "hide", Any::Bool(hide));
}

fn push_view(
    txn: &mut TransactionMut,
    views: &ArrayRef,
    name: &str,
    mode: &str,
    columns: &[(String, i64)],
    title_column: Option<&str>,
    group_by: Option<&str>,
) -> String {
    let id = ydoc::new_id();
    let view = push_map(txn, views);
    ydoc::set_str(txn, &view, "id", &id);
    ydoc::set_str(txn, &view, "name", name);
    ydoc::set_str(txn, &view, "mode", mode);
    let vc = ydoc::new_array(txn, &view, "columns");
    for (cid, width) in columns {
        push_view_column(txn, &vc, cid, *width, false);
    }
    ydoc::set_json(
        txn,
        &view,
        "filter",
        &json!({ "type": "group", "op": "and", "conditions": [] }),
    );
    match group_by {
        Some(col) => {
            ydoc::set_json(
                txn,
                &view,
                "groupBy",
                &json!({ "columnId": col, "name": "select", "type": "groupBy" }),
            );
            ydoc::set_json(txn, &view, "groupProperties", &json!([]));
        }
        None => ydoc::set_any(txn, &view, "groupBy", Any::Null),
    }
    ydoc::set_any(txn, &view, "sort", Any::Null);
    ydoc::set_json(
        txn,
        &view,
        "header",
        &json!({ "titleColumn": title_column, "iconColumn": "type" }),
    );
    id
}

/// How a database view lays out rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Table,
    Kanban,
}

impl ViewMode {
    pub fn from_kanban(kanban: bool) -> Self {
        if kanban { Self::Kanban } else { Self::Table }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::Kanban => "kanban",
        }
    }
}

/// Create a database block with a Title column (and a Status column for kanban).
pub fn create_database(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    title: &str,
    mode: ViewMode,
) -> String {
    let (id, b) = blocks::new_block(txn, blocks_map, "affine:database");
    ydoc::set_text(txn, &b, "prop:title", &[Delta::plain(title)]);
    ydoc::new_map(txn, &b, "prop:cells");
    let columns = ydoc::new_array(txn, &b, "prop:columns");
    let title_col = push_column(txn, &columns, "Title", "title", 320, &[]);
    let mut view_cols = vec![(title_col.clone(), 320)];
    let mut group = None;
    if mode == ViewMode::Kanban {
        let status = push_column(
            txn,
            &columns,
            "Status",
            "select",
            200,
            &[
                "Todo".to_owned(),
                "In Progress".to_owned(),
                "Done".to_owned(),
            ],
        );
        view_cols.push((status.clone(), 200));
        group = Some(status);
    }
    let views = ydoc::new_array(txn, &b, "prop:views");
    let name = match mode {
        ViewMode::Kanban => "Kanban View",
        ViewMode::Table => "Table View",
    };
    let mode = mode.as_str();
    push_view(
        txn,
        &views,
        name,
        mode,
        &view_cols,
        Some(&title_col),
        group.as_deref(),
    );
    id
}

// ── reading ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Column {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub options: Vec<SelectOption>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SelectOption {
    pub id: String,
    pub value: String,
}

pub fn require_database<T: ReadTxn>(txn: &T, blocks_map: &MapRef, id: &str) -> Result<MapRef> {
    let b = blocks::require_block(txn, blocks_map, id)?;
    if blocks::flavour(txn, &b) != "affine:database" {
        fail!(
            NotADatabase,
            "block {id} is {}, not a database",
            blocks::flavour(txn, &b)
        );
    }
    Ok(b)
}

fn column_maps<T: ReadTxn>(txn: &T, db: &MapRef) -> Vec<(u32, MapRef)> {
    ydoc::get_array(txn, db, "prop:columns")
        .map(|a| {
            a.iter(txn)
                .enumerate()
                .filter_map(|(i, v)| match v {
                    Out::YMap(m) => Some((i as u32, m)),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn option_list<T: ReadTxn>(txn: &T, col: &MapRef) -> Vec<SelectOption> {
    let Some(data) = ydoc::get_map(txn, col, "data") else {
        return Vec::new();
    };
    match data.get(txn, "options") {
        Some(Out::YArray(a)) => a
            .iter(txn)
            .filter_map(|v| {
                let j = ydoc::out_to_json(txn, &v);
                Some(SelectOption {
                    id: j.get("id")?.as_str()?.to_owned(),
                    value: j
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                })
            })
            .collect(),
        Some(Out::Any(Any::Array(items))) => items
            .iter()
            .filter_map(|v| {
                let j = ydoc::any_to_json(v);
                Some(SelectOption {
                    id: j.get("id")?.as_str()?.to_owned(),
                    value: j
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub fn columns<T: ReadTxn>(txn: &T, db: &MapRef) -> Vec<Column> {
    column_maps(txn, db)
        .into_iter()
        .map(|(_, m)| Column {
            id: ydoc::get_str(txn, &m, "id").unwrap_or_default(),
            name: ydoc::get_str(txn, &m, "name").unwrap_or_default(),
            kind: ydoc::get_str(txn, &m, "type").unwrap_or_default(),
            options: option_list(txn, &m),
        })
        .collect()
}

fn column_map<T: ReadTxn>(txn: &T, db: &MapRef, column_id: &str) -> Option<MapRef> {
    column_maps(txn, db)
        .into_iter()
        .map(|(_, m)| m)
        .find(|m| ydoc::get_str(txn, m, "id").as_deref() == Some(column_id))
}

/// Find a column by id or case-insensitive name.
pub fn resolve_column(cols: &[Column], key: &str) -> Result<Column> {
    if let Some(c) = cols.iter().find(|c| c.id == key) {
        return Ok(c.clone());
    }
    let matches: Vec<_> = cols
        .iter()
        .filter(|c| c.name.eq_ignore_ascii_case(key))
        .collect();
    match matches.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(
            CliError::new(ErrorCode::ColumnNotFound, format!("no column {key:?}"))
                .guidance(format!(
                    "Available columns: {}",
                    cols.iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
                .into(),
        ),
        _ => fail!(
            ColumnAmbiguous,
            "several columns are named {key:?}; use the column id"
        ),
    }
}

fn row_title<T: ReadTxn>(txn: &T, blocks_map: &MapRef, row: &str) -> (String, Option<String>) {
    let Some(b) = blocks::block(txn, blocks_map, row) else {
        return (String::new(), None);
    };
    let deltas = ydoc::prop_deltas(txn, &b, "prop:text").unwrap_or_default();
    let linked = deltas.iter().find_map(|d| {
        d.attr("reference")
            .filter(|r| r["type"] == "LinkedPage")
            .and_then(|r| r["pageId"].as_str())
            .map(str::to_owned)
    });
    (ydoc::deltas_to_string(&deltas), linked)
}

fn decode_cell<T: ReadTxn>(txn: &T, col: &Column, raw: Option<Out>) -> Value {
    let value = match raw {
        Some(Out::YMap(cell)) => cell.get(txn, "value"),
        Some(Out::Any(Any::Map(m))) => m.get("value").cloned().map(Out::Any),
        _ => None,
    };
    let Some(value) = value else {
        return Value::Null;
    };
    match col.kind.as_str() {
        "select" => {
            let id = ydoc::out_to_json(txn, &value);
            let label = col
                .options
                .iter()
                .find(|o| Some(o.id.as_str()) == id.as_str())
                .map(|o| o.value.clone());
            label.map(Value::String).unwrap_or(id)
        }
        "multi-select" => {
            let ids = ydoc::out_to_json(txn, &value);
            Value::Array(
                ids.as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|id| {
                        col.options
                            .iter()
                            .find(|o| Some(o.id.as_str()) == id.as_str())
                            .map(|o| Value::String(o.value.clone()))
                            .unwrap_or(id)
                    })
                    .collect(),
            )
        }
        _ => ydoc::out_to_json(txn, &value),
    }
}

/// Rows with decoded cells, keyed by column name.
pub fn rows<T: ReadTxn>(txn: &T, blocks_map: &MapRef, db: &MapRef) -> Vec<Value> {
    let cols = columns(txn, db);
    let cells = ydoc::get_map(txn, db, "prop:cells");
    blocks::children(txn, db)
        .into_iter()
        .map(|row| {
            let (title, linked) = row_title(txn, blocks_map, &row);
            let mut out = JsonMap::new();
            let row_cells = cells.as_ref().and_then(|c| c.get(txn, &row));
            for col in &cols {
                if col.kind == "title" {
                    out.insert(col.name.clone(), Value::String(title.clone()));
                    continue;
                }
                let raw = match &row_cells {
                    Some(Out::YMap(m)) => m.get(txn, &col.id),
                    Some(Out::Any(Any::Map(m))) => m.get(&col.id).cloned().map(Out::Any),
                    _ => None,
                };
                out.insert(col.name.clone(), decode_cell(txn, col, raw));
            }
            json!({ "rowId": row, "title": title, "linkedDocId": linked, "cells": out })
        })
        .collect()
}

pub fn views<T: ReadTxn>(txn: &T, db: &MapRef) -> Vec<Value> {
    ydoc::get_array(txn, db, "prop:views")
        .map(|a| a.iter(txn).map(|v| ydoc::out_to_json(txn, &v)).collect())
        .unwrap_or_default()
}

pub fn describe<T: ReadTxn>(txn: &T, blocks_map: &MapRef, db_id: &str) -> Result<Value> {
    let db = require_database(txn, blocks_map, db_id)?;
    let title = ydoc::prop_deltas(txn, &db, "prop:title").map(|d| ydoc::deltas_to_string(&d));
    Ok(json!({
        "databaseId": db_id,
        "title": title,
        "columns": columns(txn, &db),
        "views": views(txn, &db),
        "rows": rows(txn, blocks_map, &db),
    }))
}

// ── columns ────────────────────────────────────────────────────────────────────

pub fn add_column(
    txn: &mut TransactionMut,
    db: &MapRef,
    name: &str,
    kind: &str,
    options: &[String],
) -> Result<String> {
    if !COLUMN_TYPES.contains(&kind) {
        fail!(
            InvalidArguments,
            "column type must be one of {}",
            COLUMN_TYPES.join(", ")
        );
    }
    if let Some(existing) = columns(txn, db)
        .into_iter()
        .find(|c| c.name.eq_ignore_ascii_case(name))
    {
        if existing.kind != kind {
            fail!(
                ColumnExists,
                "column {name:?} already exists with type {}",
                existing.kind
            );
        }
        return Ok(existing.id);
    }
    let cols = ydoc::ensure_array(txn, db, "prop:columns");
    let id = push_column(txn, &cols, name, kind, 200, options);
    if let Some(views) = ydoc::get_array(txn, db, "prop:views") {
        let view_maps: Vec<MapRef> = views
            .iter(txn)
            .filter_map(|v| match v {
                Out::YMap(m) => Some(m),
                _ => None,
            })
            .collect();
        for view in view_maps {
            let vc = ydoc::ensure_array(txn, &view, "columns");
            push_view_column(txn, &vc, &id, 200, false);
        }
    }
    Ok(id)
}

#[derive(Debug, Default)]
pub struct ColumnUpdate {
    pub name: Option<String>,
    /// Replace select/multi-select options (labels).
    pub options: Option<Vec<String>>,
    pub width: Option<i64>,
}

pub fn update_column(
    txn: &mut TransactionMut,
    db: &MapRef,
    column: &str,
    update: &ColumnUpdate,
) -> Result<Column> {
    let col = resolve_column(&columns(txn, db), column)?;
    let Some(m) = column_map(txn, db, &col.id) else {
        fail!(ColumnNotFound, "column {column} not found");
    };
    if let Some(name) = &update.name {
        if col.kind == "title" && name.trim().is_empty() {
            fail!(InvalidArguments, "column name must not be empty");
        }
        ydoc::set_str(txn, &m, "name", name);
    }
    if let Some(width) = update.width {
        ydoc::set_any(txn, &m, "width", Any::from(width));
    }
    if let Some(labels) = &update.options {
        if col.kind != "select" && col.kind != "multi-select" {
            fail!(UnsupportedEdit, "only select columns have options");
        }
        let data = ydoc::ensure_map(txn, &m, "data");
        // Keep ids of options whose label survives so existing cells stay valid.
        let keep: Vec<(String, String)> = col
            .options
            .iter()
            .map(|o| (o.value.clone(), o.id.clone()))
            .collect();
        let opts = data.insert(txn, "options", ArrayPrelim::default());
        for (i, label) in labels.iter().enumerate() {
            let opt = push_map(txn, &opts);
            let id = keep
                .iter()
                .find(|(v, _)| v == label)
                .map(|(_, id)| id.clone())
                .unwrap_or_else(ydoc::new_id);
            ydoc::set_str(txn, &opt, "id", &id);
            ydoc::set_str(txn, &opt, "value", label);
            ydoc::set_str(txn, &opt, "color", SELECT_COLORS[i % SELECT_COLORS.len()]);
        }
    }
    resolve_column(&columns(txn, db), &col.id)
}

pub fn delete_column(txn: &mut TransactionMut, db: &MapRef, column: &str) -> Result<Column> {
    let col = resolve_column(&columns(txn, db), column)?;
    if col.kind == "title" {
        fail!(UnsupportedEdit, "the title column cannot be deleted");
    }
    if let Some(cols) = ydoc::get_array(txn, db, "prop:columns")
        && let Some((i, _)) = column_maps(txn, db)
            .into_iter()
            .find(|(_, m)| ydoc::get_str(txn, m, "id").as_deref() == Some(col.id.as_str()))
    {
        cols.remove(txn, i);
    }
    if let Some(views) = ydoc::get_array(txn, db, "prop:views") {
        let view_maps: Vec<MapRef> = views
            .iter(txn)
            .filter_map(|v| match v {
                Out::YMap(m) => Some(m),
                _ => None,
            })
            .collect();
        for view in view_maps {
            if let Some(vc) = ydoc::get_array(txn, &view, "columns") {
                let ids: Vec<Option<String>> = vc
                    .iter(txn)
                    .map(|v| ydoc::out_to_json(txn, &v)["id"].as_str().map(str::to_owned))
                    .collect();
                for (i, id) in ids.iter().enumerate().rev() {
                    if id.as_deref() == Some(col.id.as_str()) {
                        vc.remove(txn, i as u32);
                    }
                }
            }
        }
    }
    if let Some(cells) = ydoc::get_map(txn, db, "prop:cells") {
        let rows: Vec<MapRef> = cells
            .iter(txn)
            .filter_map(|(_, v)| match v {
                Out::YMap(m) => Some(m),
                _ => None,
            })
            .collect();
        for row in rows {
            row.remove(txn, &col.id);
        }
    }
    Ok(col)
}

// ── rows and cells ─────────────────────────────────────────────────────────────

fn select_option_id(
    txn: &mut TransactionMut,
    db: &MapRef,
    col: &Column,
    label: &str,
    create: bool,
) -> Result<String> {
    if let Some(o) = col
        .options
        .iter()
        .find(|o| o.value == label || o.id == label)
    {
        return Ok(o.id.clone());
    }
    if let Some(o) = col
        .options
        .iter()
        .find(|o| o.value.eq_ignore_ascii_case(label))
    {
        return Ok(o.id.clone());
    }
    if !create {
        fail!(
            OptionNotFound,
            "column {} has no option {label:?}",
            col.name
        );
    }
    let m = column_map(txn, db, &col.id)
        .ok_or_else(|| CliError::new(ErrorCode::ColumnNotFound, col.name.clone()))?;
    let data = ydoc::ensure_map(txn, &m, "data");
    let opts = ydoc::ensure_array(txn, &data, "options");
    Ok(add_option(txn, &opts, label))
}

fn write_cell(
    txn: &mut TransactionMut,
    db: &MapRef,
    row_cells: &MapRef,
    col: &Column,
    value: &Value,
) -> Result<()> {
    if value.is_null() {
        row_cells.remove(txn, &col.id);
        return Ok(());
    }
    let any = match col.kind.as_str() {
        "number" => {
            let n = value
                .as_f64()
                .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()));
            match n {
                Some(n) => Any::from(n),
                None => fail!(
                    InvalidCellValue,
                    "column {}: expected a number, got {value}",
                    col.name
                ),
            }
        }
        "checkbox" => Any::Bool(match value {
            Value::Bool(b) => *b,
            Value::String(s) => {
                matches!(s.trim().to_lowercase().as_str(), "true" | "1" | "yes" | "x")
            }
            Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
            _ => false,
        }),
        "date" => {
            let ms = value
                .as_f64()
                .or_else(|| value.as_str().and_then(parse_date_ms));
            match ms {
                Some(ms) => Any::from(ms),
                None => fail!(
                    InvalidCellValue,
                    "column {}: expected a timestamp or YYYY-MM-DD, got {value}",
                    col.name
                ),
            }
        }
        "select" => {
            let label = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            Any::from(select_option_id(txn, db, col, &label, true)?)
        }
        "multi-select" => {
            let labels: Vec<String> = match value {
                Value::Array(items) => items
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .collect(),
                Value::String(s) => s
                    .split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect(),
                other => vec![other.to_string()],
            };
            let mut ids = Vec::new();
            for l in labels {
                ids.push(Any::from(select_option_id(txn, db, col, &l, true)?));
            }
            Any::Array(ids.into())
        }
        "link" => Any::from(
            value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string()),
        ),
        _ => {
            // rich-text: store as Y.Text.
            let cell = row_cells.insert(txn, col.id.as_str(), MapPrelim::default());
            ydoc::set_str(txn, &cell, "columnId", &col.id);
            let text = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            ydoc::set_text(txn, &cell, "value", &[Delta::plain(text)]);
            return Ok(());
        }
    };
    let cell = row_cells.insert(txn, col.id.as_str(), MapPrelim::default());
    ydoc::set_str(txn, &cell, "columnId", &col.id);
    ydoc::set_any(txn, &cell, "value", any);
    Ok(())
}

/// `YYYY-MM-DD` (UTC midnight) to epoch ms.
pub fn parse_date_ms(s: &str) -> Option<f64> {
    let parts: Vec<i64> = s.trim().split('-').filter_map(|p| p.parse().ok()).collect();
    let [y, m, d] = parts.as_slice() else {
        return None;
    };
    if !(1..=12).contains(m) || !(1..=31).contains(d) {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y = if *m <= 2 { y - 1 } else { *y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400_000) as f64)
}

fn row_cells_map(txn: &mut TransactionMut, db: &MapRef, row: &str) -> MapRef {
    let cells = ydoc::ensure_map(txn, db, "prop:cells");
    match cells.get(txn, row) {
        Some(Out::YMap(m)) => m,
        _ => cells.insert(txn, row, MapPrelim::default()),
    }
}

/// Add a row. `cells` maps column name/id -> value; `title` (or a "Title" cell) names it.
pub fn add_row(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    db_id: &str,
    title: Option<&str>,
    linked_doc: Option<&str>,
    cells: &JsonMap<String, Value>,
    creator: Option<&str>,
) -> Result<String> {
    let db = require_database(txn, blocks_map, db_id)?;
    let cols = columns(txn, &db);
    let title_col = cols.iter().find(|c| c.kind == "title");
    let mut title_value = title.map(str::to_owned);
    let mut targets = Vec::new();
    for (key, value) in cells {
        let col = match resolve_column(&cols, key) {
            Ok(c) => c,
            Err(_) if key.eq_ignore_ascii_case("title") => {
                title_value.get_or_insert_with(|| value.as_str().unwrap_or_default().to_owned());
                continue;
            }
            Err(e) => return Err(e),
        };
        if Some(&col.id) == title_col.map(|c| &c.id) {
            title_value.get_or_insert_with(|| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string())
            });
        } else {
            targets.push((col, value.clone()));
        }
    }

    let (row_id, row) = blocks::new_block(txn, blocks_map, "affine:paragraph");
    ydoc::set_str(txn, &row, "sys:parent", db_id);
    ydoc::set_str(txn, &row, "prop:type", "text");
    if let Some(c) = creator {
        ydoc::set_str(txn, &row, "prop:meta:createdBy", c);
    }
    ydoc::set_any(txn, &row, "prop:meta:createdAt", Any::from(ydoc::now_ms()));
    match linked_doc {
        Some(doc) => {
            ydoc::set_text(txn, &row, "prop:text", &[ydoc::linked_page_delta(doc)]);
        }
        None => {
            ydoc::set_text(
                txn,
                &row,
                "prop:text",
                &[Delta::plain(title_value.unwrap_or_default())],
            );
        }
    }
    blocks::attach(txn, &db, &row_id, None);
    let row_cells = row_cells_map(txn, &db, &row_id);
    for (col, value) in targets {
        let col = resolve_column(&columns(txn, &db), &col.id)?;
        write_cell(txn, &db, &row_cells, &col, &value)?;
    }
    Ok(row_id)
}

pub fn update_row(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    db_id: &str,
    row_id: &str,
    title: Option<&str>,
    cells: &JsonMap<String, Value>,
) -> Result<()> {
    let db = require_database(txn, blocks_map, db_id)?;
    if !blocks::children(txn, &db).iter().any(|r| r == row_id) {
        fail!(RowNotFound, "row {row_id} is not in database {db_id}");
    }
    let mut title = title.map(str::to_owned);
    let row_cells = row_cells_map(txn, &db, row_id);
    for (key, value) in cells {
        let cols = columns(txn, &db);
        let col = match resolve_column(&cols, key) {
            Ok(c) => c,
            Err(_) if key.eq_ignore_ascii_case("title") => {
                title = value.as_str().map(str::to_owned);
                continue;
            }
            Err(e) => return Err(e),
        };
        if col.kind == "title" {
            title = value.as_str().map(str::to_owned);
            continue;
        }
        write_cell(txn, &db, &row_cells, &col, value)?;
    }
    if let Some(t) = title {
        let row = blocks::require_block(txn, blocks_map, row_id)?;
        match ydoc::get_text(txn, &row, "prop:text") {
            Some(text) => ydoc::replace_text(txn, &text, &[Delta::plain(t)]),
            None => {
                ydoc::set_text(txn, &row, "prop:text", &[Delta::plain(t)]);
            }
        }
    }
    Ok(())
}

pub fn delete_row(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    db_id: &str,
    row_id: &str,
) -> Result<()> {
    let db = require_database(txn, blocks_map, db_id)?;
    if !blocks::children(txn, &db).iter().any(|r| r == row_id) {
        fail!(RowNotFound, "row {row_id} is not in database {db_id}");
    }
    blocks::delete_subtree(txn, blocks_map, row_id);
    if let Some(cells) = ydoc::get_map(txn, &db, "prop:cells") {
        cells.remove(txn, row_id);
    }
    Ok(())
}

// ── views ──────────────────────────────────────────────────────────────────────

fn view_maps<T: ReadTxn>(txn: &T, db: &MapRef) -> Vec<(u32, MapRef)> {
    ydoc::get_array(txn, db, "prop:views")
        .map(|a| {
            a.iter(txn)
                .enumerate()
                .filter_map(|(i, v)| match v {
                    Out::YMap(m) => Some((i as u32, m)),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn resolve_view<T: ReadTxn>(txn: &T, db: &MapRef, view: &str) -> Result<(u32, MapRef)> {
    let all = view_maps(txn, db);
    if let Some(v) = all
        .iter()
        .find(|(_, m)| ydoc::get_str(txn, m, "id").as_deref() == Some(view))
    {
        return Ok(v.clone());
    }
    let named: Vec<_> = all
        .iter()
        .filter(|(_, m)| {
            ydoc::get_str(txn, m, "name").is_some_and(|n| n.eq_ignore_ascii_case(view))
        })
        .collect();
    match named.as_slice() {
        [one] => Ok((*one).clone()),
        [] => fail!(ViewNotFound, "no view {view:?}"),
        _ => fail!(
            ViewAmbiguous,
            "several views are named {view:?}; use the view id"
        ),
    }
}

pub fn add_view(
    txn: &mut TransactionMut,
    db: &MapRef,
    name: &str,
    mode: ViewMode,
    group_by: Option<&str>,
) -> Result<String> {
    let cols = columns(txn, db);
    let title_col = cols
        .iter()
        .find(|c| c.kind == "title")
        .map(|c| c.id.clone());
    let group = if mode == ViewMode::Kanban {
        let col = match group_by {
            Some(g) => resolve_column(&cols, g)?,
            None => match cols.iter().find(|c| c.kind == "select") {
                Some(c) => c.clone(),
                None => fail!(
                    InvalidArguments,
                    "a kanban view needs a select column to group by; add one first"
                ),
            },
        };
        if col.kind != "select" {
            fail!(
                InvalidArguments,
                "kanban views group by a select column, {} is {}",
                col.name,
                col.kind
            );
        }
        Some(col.id)
    } else {
        None
    };
    let view_cols: Vec<(String, i64)> = cols
        .iter()
        .map(|c| (c.id.clone(), if c.kind == "title" { 320 } else { 200 }))
        .collect();
    let views = ydoc::ensure_array(txn, db, "prop:views");
    Ok(push_view(
        txn,
        &views,
        name,
        mode.as_str(),
        &view_cols,
        title_col.as_deref(),
        group.as_deref(),
    ))
}

#[derive(Debug, Default)]
pub struct ViewUpdate {
    pub name: Option<String>,
    pub hide: Vec<String>,
    pub show: Vec<String>,
    pub group_by: Option<String>,
}

pub fn update_view(
    txn: &mut TransactionMut,
    db: &MapRef,
    view: &str,
    update: &ViewUpdate,
) -> Result<Value> {
    let (_, v) = resolve_view(txn, db, view)?;
    let cols = columns(txn, db);
    if let Some(name) = &update.name {
        ydoc::set_str(txn, &v, "name", name);
    }
    for (keys, hide) in [(&update.hide, true), (&update.show, false)] {
        for key in keys.iter() {
            let col = resolve_column(&cols, key)?;
            let vc = ydoc::ensure_array(txn, &v, "columns");
            let entries: Vec<Out> = vc.iter(txn).collect();
            let mut found = false;
            for entry in entries {
                if let Out::YMap(m) = entry
                    && ydoc::get_str(txn, &m, "id").as_deref() == Some(col.id.as_str())
                {
                    ydoc::set_any(txn, &m, "hide", Any::Bool(hide));
                    found = true;
                }
            }
            if !found {
                push_view_column(txn, &vc, &col.id, 200, hide);
            }
        }
    }
    if let Some(g) = &update.group_by {
        let col = resolve_column(&cols, g)?;
        if col.kind != "select" {
            fail!(
                InvalidArguments,
                "views group by a select column, {} is {}",
                col.name,
                col.kind
            );
        }
        ydoc::set_json(
            txn,
            &v,
            "groupBy",
            &json!({ "columnId": col.id, "name": "select", "type": "groupBy" }),
        );
    }
    Ok(ydoc::out_to_json(txn, &Out::YMap(v)))
}

pub fn delete_view(txn: &mut TransactionMut, db: &MapRef, view: &str) -> Result<()> {
    if view_maps(txn, db).len() <= 1 {
        fail!(UnsupportedEdit, "a database needs at least one view");
    }
    let (i, _) = resolve_view(txn, db, view)?;
    if let Some(views) = ydoc::get_array(txn, db, "prop:views") {
        views.remove(txn, i);
    }
    Ok(())
}

// ── tables ─────────────────────────────────────────────────────────────────────

/// Create an `affine:table` from rows of cells (first row is the header, shown bold).
pub fn create_table(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    rows: &[Vec<RichText>],
) -> Result<String> {
    let n_rows = rows.len().max(1);
    let n_cols = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
    let (id, b) = blocks::new_block(txn, blocks_map, "affine:table");
    let row_orders = order::keys_after(None, n_rows)?;
    let col_orders = order::keys_after(None, n_cols)?;
    let row_ids: Vec<String> = (0..n_rows).map(|_| ydoc::new_id()).collect();
    let col_ids: Vec<String> = (0..n_cols).map(|_| ydoc::new_id()).collect();
    for (rid, ord) in row_ids.iter().zip(&row_orders) {
        ydoc::set_str(txn, &b, &format!("prop:rows.{rid}.rowId"), rid);
        ydoc::set_str(txn, &b, &format!("prop:rows.{rid}.order"), ord);
    }
    for (cid, ord) in col_ids.iter().zip(&col_orders) {
        ydoc::set_str(txn, &b, &format!("prop:columns.{cid}.columnId"), cid);
        ydoc::set_str(txn, &b, &format!("prop:columns.{cid}.order"), ord);
    }
    for (r, rid) in row_ids.iter().enumerate() {
        for (c, cid) in col_ids.iter().enumerate() {
            let cell = rows
                .get(r)
                .and_then(|row| row.get(c))
                .cloned()
                .unwrap_or_default();
            write_table_text(txn, &b, rid, cid, &cell, r == 0);
        }
    }
    Ok(id)
}

fn write_table_text(
    txn: &mut TransactionMut,
    b: &MapRef,
    rid: &str,
    cid: &str,
    cell: &RichText,
    header: bool,
) {
    let mut deltas = cell.deltas();
    if header {
        for d in &mut deltas {
            d.attributes
                .get_or_insert_with(JsonMap::new)
                .insert("bold".into(), Value::Bool(true));
        }
    }
    let key = format!("prop:cells.{rid}:{cid}.text");
    match ydoc::get_text(txn, b, &key) {
        Some(t) => ydoc::replace_text(txn, &t, &deltas),
        None => {
            ydoc::set_text(txn, b, &key, &deltas);
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableData {
    pub row_ids: Vec<String>,
    pub column_ids: Vec<String>,
    pub column_widths: Vec<Option<f64>>,
    pub cells: Vec<Vec<String>>,
    #[serde(skip)]
    pub cell_deltas: Vec<Vec<Vec<Delta>>>,
}

pub fn require_table<T: ReadTxn>(txn: &T, blocks_map: &MapRef, id: &str) -> Result<MapRef> {
    let b = blocks::require_block(txn, blocks_map, id)?;
    if blocks::flavour(txn, &b) != "affine:table" {
        fail!(
            NotATable,
            "block {id} is {}, not a table",
            blocks::flavour(txn, &b)
        );
    }
    Ok(b)
}

pub fn read_table<T: ReadTxn>(txn: &T, b: &MapRef) -> TableData {
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut cols: Vec<(String, String)> = Vec::new();
    for key in b.keys(txn) {
        if let Some(rest) = key.strip_prefix("prop:rows.") {
            if let Some(rid) = rest.strip_suffix(".order") {
                rows.push((
                    ydoc::get_str(txn, b, key).unwrap_or_else(|| rid.to_owned()),
                    rid.to_owned(),
                ));
            }
        } else if let Some(rest) = key.strip_prefix("prop:columns.")
            && let Some(cid) = rest.strip_suffix(".order")
        {
            cols.push((
                ydoc::get_str(txn, b, key).unwrap_or_else(|| cid.to_owned()),
                cid.to_owned(),
            ));
        }
    }
    rows.sort();
    cols.sort();
    let mut cell_deltas = Vec::new();
    for (_, rid) in &rows {
        let mut row = Vec::new();
        for (_, cid) in &cols {
            row.push(
                ydoc::prop_deltas(txn, b, &format!("prop:cells.{rid}:{cid}.text"))
                    .unwrap_or_default(),
            );
        }
        cell_deltas.push(row);
    }
    TableData {
        row_ids: rows.iter().map(|(_, r)| r.clone()).collect(),
        column_widths: cols
            .iter()
            .map(|(_, c)| ydoc::get_f64(txn, b, &format!("prop:columns.{c}.width")))
            .collect(),
        column_ids: cols.into_iter().map(|(_, c)| c).collect(),
        cells: cell_deltas
            .iter()
            .map(|r| r.iter().map(|d| ydoc::deltas_to_string(d)).collect())
            .collect(),
        cell_deltas,
    }
}

fn order_at(
    ids: &[String],
    b: &MapRef,
    txn: &TransactionMut,
    kind: &str,
    index: usize,
) -> Result<String> {
    let order_of = |id: &String| ydoc::get_str(txn, b, &format!("prop:{kind}.{id}.order"));
    let before = index
        .checked_sub(1)
        .and_then(|i| ids.get(i))
        .and_then(order_of);
    let after = ids.get(index).and_then(order_of);
    order::key_between(before.as_deref(), after.as_deref())
}

/// Insert rows of cell text at `index` (append when `None`). Returns new row ids.
pub fn add_table_rows(
    txn: &mut TransactionMut,
    b: &MapRef,
    rows: &[Vec<String>],
    index: Option<usize>,
) -> Result<Vec<String>> {
    let data = read_table(txn, b);
    let start = index.unwrap_or(data.row_ids.len()).min(data.row_ids.len());
    let mut ids = data.row_ids.clone();
    let mut created = Vec::new();
    for (at, row) in (start..).zip(rows) {
        let ord = order_at(&ids, b, txn, "rows", at)?;
        let rid = ydoc::new_id();
        ydoc::set_str(txn, b, &format!("prop:rows.{rid}.rowId"), &rid);
        ydoc::set_str(txn, b, &format!("prop:rows.{rid}.order"), &ord);
        for (c, cid) in data.column_ids.iter().enumerate() {
            let text = row.get(c).cloned().unwrap_or_default();
            write_table_text(txn, b, &rid, cid, &RichText::plain(text), false);
        }
        ids.insert(at, rid.clone());
        created.push(rid);
    }
    Ok(created)
}

pub fn insert_table_column(
    txn: &mut TransactionMut,
    b: &MapRef,
    index: Option<usize>,
    values: &[String],
) -> Result<String> {
    let data = read_table(txn, b);
    let at = index
        .unwrap_or(data.column_ids.len())
        .min(data.column_ids.len());
    let ord = order_at(&data.column_ids, b, txn, "columns", at)?;
    let cid = ydoc::new_id();
    ydoc::set_str(txn, b, &format!("prop:columns.{cid}.columnId"), &cid);
    ydoc::set_str(txn, b, &format!("prop:columns.{cid}.order"), &ord);
    for (r, rid) in data.row_ids.iter().enumerate() {
        let text = values.get(r).cloned().unwrap_or_default();
        write_table_text(txn, b, rid, &cid, &RichText::plain(text), r == 0);
    }
    Ok(cid)
}

pub fn set_table_cell(
    txn: &mut TransactionMut,
    b: &MapRef,
    row: usize,
    col: usize,
    text: &RichText,
) -> Result<()> {
    let data = read_table(txn, b);
    let (Some(rid), Some(cid)) = (data.row_ids.get(row), data.column_ids.get(col)) else {
        fail!(
            CellOutOfRange,
            "table is {}x{}, no cell at row {row}, column {col}",
            data.row_ids.len(),
            data.column_ids.len()
        );
    };
    write_table_text(txn, b, rid, cid, text, row == 0);
    Ok(())
}

fn remove_prefixed(txn: &mut TransactionMut, b: &MapRef, matches: impl Fn(&str) -> bool) {
    let keys: Vec<String> = b
        .keys(txn)
        .filter(|k| matches(k))
        .map(str::to_owned)
        .collect();
    for k in keys {
        b.remove(txn, &k);
    }
}

pub fn delete_table_row(txn: &mut TransactionMut, b: &MapRef, row: usize) -> Result<String> {
    let data = read_table(txn, b);
    if data.row_ids.len() <= 1 {
        fail!(UnsupportedEdit, "a table needs at least one row");
    }
    let Some(rid) = data.row_ids.get(row).cloned() else {
        fail!(CellOutOfRange, "table has {} rows", data.row_ids.len());
    };
    let rows_prefix = format!("prop:rows.{rid}.");
    let cells_prefix = format!("prop:cells.{rid}:");
    remove_prefixed(txn, b, |k| {
        k.starts_with(&rows_prefix) || k.starts_with(&cells_prefix)
    });
    Ok(rid)
}

pub fn delete_table_column(txn: &mut TransactionMut, b: &MapRef, col: usize) -> Result<String> {
    let data = read_table(txn, b);
    if data.column_ids.len() <= 1 {
        fail!(UnsupportedEdit, "a table needs at least one column");
    }
    let Some(cid) = data.column_ids.get(col).cloned() else {
        fail!(
            CellOutOfRange,
            "table has {} columns",
            data.column_ids.len()
        );
    };
    let col_prefix = format!("prop:columns.{cid}.");
    let cell_suffix = format!(":{cid}.text");
    remove_prefixed(txn, b, |k| {
        k.starts_with(&col_prefix) || (k.starts_with("prop:cells.") && k.ends_with(&cell_suffix))
    });
    Ok(cid)
}

pub fn set_table_column_widths(
    txn: &mut TransactionMut,
    b: &MapRef,
    widths: &[Option<f64>],
) -> Result<()> {
    let data = read_table(txn, b);
    if widths.len() > data.column_ids.len() {
        fail!(
            InvalidArguments,
            "table has {} columns, got {} widths",
            data.column_ids.len(),
            widths.len()
        );
    }
    for (cid, w) in data.column_ids.iter().zip(widths) {
        let key = format!("prop:columns.{cid}.width");
        match w {
            Some(w) if *w > 0.0 => ydoc::set_any(txn, b, &key, Any::from(*w)),
            _ => {
                b.remove(txn, &key);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::{BlockSpec, Placement, insert, new_page_doc};
    use yrs::Transact;

    #[test]
    fn database_rows_cells_and_views() {
        let (doc, _) = new_page_doc("T");
        let bm = doc.blocks();
        let mut txn = doc.doc.transact_mut();
        let ids = insert(
            &mut txn,
            &bm,
            &[BlockSpec::Database {
                title: "Tasks".into(),
                kanban: true,
            }],
            &Placement::default(),
        )
        .unwrap();
        let db_id = ids[0].clone();
        let db = require_database(&txn, &bm, &db_id).unwrap();
        add_column(&mut txn, &db, "Points", "number", &[]).unwrap();
        add_column(&mut txn, &db, "Tags", "multi-select", &["a".into()]).unwrap();
        add_column(&mut txn, &db, "Due", "date", &[]).unwrap();
        let mut cells = JsonMap::new();
        cells.insert("Status".into(), json!("Done"));
        cells.insert("points".into(), json!("3"));
        cells.insert("Tags".into(), json!(["a", "b"]));
        cells.insert("Due".into(), json!("2026-12-06"));
        let row = add_row(
            &mut txn,
            &bm,
            &db_id,
            Some("Ship it"),
            None,
            &cells,
            Some("u1"),
        )
        .unwrap();
        let rows = rows(&txn, &bm, &db);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["cells"]["Title"], "Ship it");
        assert_eq!(rows[0]["cells"]["Status"], "Done");
        assert_eq!(rows[0]["cells"]["Points"], 3);
        assert_eq!(rows[0]["cells"]["Tags"], json!(["a", "b"]));
        assert_eq!(rows[0]["cells"]["Due"], json!(1796515200000i64));

        let mut upd = JsonMap::new();
        upd.insert("Title".into(), json!("Shipped"));
        upd.insert("Points".into(), Value::Null);
        update_row(&mut txn, &bm, &db_id, &row, None, &upd).unwrap();
        let r = rows_after(&txn, &bm, &db);
        assert_eq!(r["cells"]["Title"], "Shipped");
        assert!(r["cells"]["Points"].is_null());

        add_view(&mut txn, &db, "Board", ViewMode::Kanban, Some("Status")).unwrap();
        update_view(
            &mut txn,
            &db,
            "Board",
            &ViewUpdate {
                hide: vec!["Tags".into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(views(&txn, &db).len(), 2);
        delete_column(&mut txn, &db, "Tags").unwrap();
        assert!(columns(&txn, &db).iter().all(|c| c.name != "Tags"));
        delete_row(&mut txn, &bm, &db_id, &row).unwrap();
        assert!(super::rows(&txn, &bm, &db).is_empty());
    }

    fn rows_after<T: ReadTxn>(txn: &T, bm: &MapRef, db: &MapRef) -> Value {
        rows(txn, bm, db).remove(0)
    }

    #[test]
    fn table_editing_keeps_order() {
        let (doc, _) = new_page_doc("T");
        let bm = doc.blocks();
        let mut txn = doc.doc.transact_mut();
        let rows = vec![
            vec![RichText::plain("h1"), RichText::plain("h2")],
            vec![RichText::plain("a"), RichText::plain("b")],
        ];
        let ids = insert(
            &mut txn,
            &bm,
            &[BlockSpec::Table { rows }],
            &Placement::default(),
        )
        .unwrap();
        let t = require_table(&txn, &bm, &ids[0]).unwrap();
        add_table_rows(&mut txn, &t, &[vec!["mid".into()]], Some(1)).unwrap();
        insert_table_column(
            &mut txn,
            &t,
            Some(0),
            &["H0".into(), "x".into(), "y".into()],
        )
        .unwrap();
        set_table_cell(&mut txn, &t, 2, 2, &RichText::plain("B")).unwrap();
        let data = read_table(&txn, &t);
        assert_eq!(
            data.cells,
            vec![
                vec!["H0", "h1", "h2"],
                vec!["x", "mid", ""],
                vec!["y", "a", "B"]
            ]
        );
        assert!(data.cell_deltas[0][1][0].flag("bold"));
        delete_table_row(&mut txn, &t, 1).unwrap();
        delete_table_column(&mut txn, &t, 0).unwrap();
        set_table_column_widths(&mut txn, &t, &[Some(120.0)]).unwrap();
        let data = read_table(&txn, &t);
        assert_eq!(data.cells, vec![vec!["h1", "h2"], vec!["a", "B"]]);
        assert_eq!(data.column_widths, vec![Some(120.0), None]);
    }

    #[test]
    fn parses_dates() {
        assert_eq!(parse_date_ms("1970-01-01"), Some(0.0));
        assert_eq!(parse_date_ms("2026-12-06"), Some(1_796_515_200_000.0));
        assert_eq!(parse_date_ms("2026-13-01"), None);
    }
}
