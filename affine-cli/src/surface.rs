//! Edgeless canvas: surface elements (shapes, connectors, text, groups, mindmaps) and
//! canvas blocks (notes, frames, edgeless text).
//!
//! Surface elements live inside the `affine:surface` block:
//! `prop:elements = Y.Map { type: "$blocksuite:internal:native$", value: Y.Map<id, Y.Map> }`.
//! Each element map has `type`, `id`, `index` (layer order, shared with notes), `seed`,
//! `xywh` ("[x,y,w,h]") and type-specific fields. Text fields are Y.Text; group and
//! frame membership are `Y.Map<id, true>`.
//!
//! Mindmaps are a `mindmap` element whose `children` map holds `{ index, parent? }` per
//! node; every node is an ordinary `shape` element. Connectors between nodes are not
//! stored (the editor derives them), but layout is persisted because remote edits do
//! not run the editor's layout watchers. Styles and spacing follow AFFiNE's
//! `mindmap/style.ts` and `layout.ts` (via DAWNCR0W/affine-mcp-server).

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde_json::{Map as JsonMap, Value, json};
use yrs::{Any, Map, MapPrelim, MapRef, Out, ReadTxn, TransactionMut};

use crate::blocks::{self, DEFAULT_NOTE_XYWH};
use crate::error::CliError;
use crate::fail;
use crate::ydoc::{self, Delta, order};

pub fn elements_value_map<T: ReadTxn>(txn: &T, blocks_map: &MapRef) -> Option<MapRef> {
    let surface_id = blocks::find_by_flavour(txn, blocks_map, "affine:surface")?;
    let surface = blocks::block(txn, blocks_map, &surface_id)?;
    let elements = ydoc::get_map(txn, &surface, "prop:elements")?;
    ydoc::get_map(txn, &elements, "value")
}

fn ensure_elements(txn: &mut TransactionMut, blocks_map: &MapRef) -> Result<MapRef> {
    let surface_id = blocks::ensure_surface(txn, blocks_map)?;
    let surface = blocks::require_block(txn, blocks_map, &surface_id)?;
    let elements = ydoc::ensure_map(txn, &surface, "prop:elements");
    if ydoc::get_str(txn, &elements, "type").is_none() {
        ydoc::set_str(txn, &elements, "type", "$blocksuite:internal:native$");
    }
    Ok(ydoc::ensure_map(txn, &elements, "value"))
}

pub fn xywh(x: f64, y: f64, w: f64, h: f64) -> String {
    format!(
        "[{},{},{},{}]",
        fmt_num(x),
        fmt_num(y),
        fmt_num(w),
        fmt_num(h)
    )
}

fn fmt_num(n: f64) -> String {
    if n.fract() == 0.0 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

pub fn parse_xywh(s: &str) -> Option<[f64; 4]> {
    let v: Vec<f64> = serde_json::from_str(s).ok()?;
    (v.len() == 4 && v.iter().all(|n| n.is_finite())).then(|| [v[0], v[1], v[2], v[3]])
}

fn seed() -> i64 {
    let b = uuid::Uuid::new_v4();
    (u32::from_le_bytes(b.as_bytes()[..4].try_into().unwrap_or([0; 4])) & 0x7fff_ffff) as i64
}

fn element_map<T: ReadTxn>(txn: &T, values: &MapRef, id: &str) -> Option<MapRef> {
    ydoc::get_map(txn, values, id)
}

fn element_json<T: ReadTxn>(txn: &T, id: &str, el: &MapRef) -> Value {
    let mut out = match ydoc::out_to_json(txn, &Out::YMap(el.clone())) {
        Value::Object(m) => m,
        _ => JsonMap::new(),
    };
    out.insert("id".into(), json!(id));
    if let Some(b) = out.get("xywh").and_then(Value::as_str).and_then(parse_xywh) {
        out.insert(
            "bounds".into(),
            json!({ "x": b[0], "y": b[1], "width": b[2], "height": b[3] }),
        );
    }
    Value::Object(out)
}

pub fn list_elements<T: ReadTxn>(txn: &T, blocks_map: &MapRef, kind: Option<&str>) -> Vec<Value> {
    let Some(values) = elements_value_map(txn, blocks_map) else {
        return Vec::new();
    };
    let mut out: Vec<Value> = values
        .iter(txn)
        .filter_map(|(id, v)| match v {
            Out::YMap(m) => Some(element_json(txn, id, &m)),
            _ => None,
        })
        .filter(|e| kind.is_none_or(|k| e["type"] == k))
        .collect();
    out.sort_by(|a, b| {
        a["index"]
            .as_str()
            .unwrap_or("")
            .cmp(b["index"].as_str().unwrap_or(""))
    });
    out
}

/// Everything on the canvas: surface elements plus canvas blocks with bounds.
pub fn canvas<T: ReadTxn>(txn: &T, blocks_map: &MapRef) -> Value {
    let surface_children: HashSet<String> =
        blocks::find_by_flavour(txn, blocks_map, "affine:surface")
            .and_then(|s| blocks::block(txn, blocks_map, &s))
            .map(|s| blocks::children(txn, &s).into_iter().collect())
            .unwrap_or_default();
    let mut canvas_blocks = Vec::new();
    for (id, v) in blocks_map.iter(txn) {
        let Out::YMap(b) = v else { continue };
        let fl = blocks::flavour(txn, &b);
        if fl == "affine:note" || surface_children.contains(id) {
            let mut snap = blocks::snapshot(txn, blocks_map, id).unwrap_or(Value::Null);
            snap["index"] = ydoc::get_json(txn, &b, "prop:index");
            if let Some(bx) = ydoc::get_str(txn, &b, "prop:xywh").and_then(|s| parse_xywh(&s)) {
                snap["bounds"] = json!({ "x": bx[0], "y": bx[1], "width": bx[2], "height": bx[3] });
            }
            if fl == "affine:frame" {
                snap["childElementIds"] = json!(
                    ydoc::get_map(txn, &b, "prop:childElementIds")
                        .map(|m| m.keys(txn).map(str::to_owned).collect::<Vec<_>>())
                        .unwrap_or_default()
                );
            }
            canvas_blocks.push(snap);
        }
    }
    canvas_blocks.sort_by(|a, b| {
        a["index"]
            .as_str()
            .unwrap_or("")
            .cmp(b["index"].as_str().unwrap_or(""))
    });
    json!({ "blocks": canvas_blocks, "elements": list_elements(txn, blocks_map, None) })
}

fn write_fields(txn: &mut TransactionMut, el: &MapRef, fields: &JsonMap<String, Value>) {
    for (k, v) in fields {
        match (k.as_str(), v) {
            ("text" | "title", Value::String(s)) => {
                ydoc::set_text(txn, el, k, &[Delta::plain(s.clone())]);
            }
            ("children" | "childElementIds", Value::Array(ids)) => {
                let m = el.insert(txn, k.as_str(), MapPrelim::default());
                for id in ids.iter().filter_map(Value::as_str) {
                    ydoc::set_any(txn, &m, id, Any::Bool(true));
                }
            }
            (_, Value::Null) => {
                el.remove(txn, k);
            }
            _ => ydoc::set_json(txn, el, k, v),
        }
    }
}

/// Add a surface element. `kind` is shape | connector | text | group; `fields` overrides
/// the defaults (x, y, width, height are folded into `xywh`).
pub fn add_element(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    kind: &str,
    input: &JsonMap<String, Value>,
) -> Result<String> {
    let values = ensure_elements(txn, blocks_map)?;
    let index = blocks::next_canvas_index(txn, blocks_map);
    let num = |k: &str, d: f64| input.get(k).and_then(Value::as_f64).unwrap_or(d);
    let id = ydoc::new_id();
    let mut fields: JsonMap<String, Value> = match kind {
        "shape" => json!({
            "xywh": xywh(num("x", 0.0), num("y", 0.0), num("width", 100.0), num("height", 100.0)),
            "rotate": 0, "shapeType": "rect", "shapeStyle": "General", "radius": 0, "filled": true,
            "fillColor": "--affine-palette-shape-yellow", "strokeWidth": 2,
            "strokeColor": "--affine-palette-line-yellow", "strokeStyle": "solid", "roughness": 1.4,
            "color": "#000000", "fontFamily": "blocksuite:surface:Inter", "fontSize": 20,
            "fontStyle": "normal", "fontWeight": "600", "textAlign": "center",
            "textHorizontalAlign": "center", "textVerticalAlign": "center", "textResizing": 1,
            "maxWidth": false, "padding": [10, 20], "shadow": null,
        }),
        "connector" => {
            let end = |id_key: &str, pos_key: &str| {
                let mut m = JsonMap::new();
                if let Some(id) = input.get(id_key) {
                    m.insert("id".into(), id.clone());
                }
                if let Some(p) = input.get(pos_key) {
                    m.insert("position".into(), p.clone());
                }
                Value::Object(m)
            };
            let source = end("sourceId", "sourcePosition");
            let target = end("targetId", "targetPosition");
            for (label, e) in [("source", &source), ("target", &target)] {
                if e.as_object().is_none_or(|m| m.is_empty()) {
                    fail!("invalid_arguments", "connector needs {label}Id or {label}Position");
                }
                if let Some(eid) = e["id"].as_str()
                    && element_map(txn, &values, eid).is_none() && blocks::block(txn, blocks_map, eid).is_none() {
                        fail!("element_not_found", "connector {label} {eid} does not exist");
                    }
            }
            json!({
                "mode": 2, "stroke": "--affine-text-primary-color", "strokeWidth": 2, "strokeStyle": "solid",
                "roughness": 1.4, "frontEndpointStyle": "None", "rearEndpointStyle": "Arrow",
                "source": source, "target": target, "labelDisplay": true,
                "labelOffset": { "distance": 0.5, "anchor": "center" },
                "labelStyle": { "color": "--affine-text-primary-color", "fontFamily": "blocksuite:surface:Inter",
                    "fontSize": 16, "fontStyle": "normal", "fontWeight": "400", "textAlign": "center" },
                "labelConstraints": { "hasMaxWidth": true, "maxWidth": 280 },
            })
        }
        "text" => json!({
            "xywh": xywh(num("x", 0.0), num("y", 0.0), num("width", 200.0), num("height", 30.0)),
            "rotate": 0, "text": "", "color": "--affine-text-primary-color",
            "fontFamily": "blocksuite:surface:Inter", "fontSize": 16, "fontStyle": "normal",
            "fontWeight": "400", "textAlign": "center", "hasMaxWidth": false,
        }),
        "group" => {
            let kids: Vec<&str> = input.get("children").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            if kids.is_empty() {
                fail!("invalid_arguments", "a group needs children");
            }
            for k in &kids {
                if element_map(txn, &values, k).is_none() && blocks::block(txn, blocks_map, k).is_none() {
                    fail!("element_not_found", "group child {k} does not exist");
                }
            }
            json!({ "children": kids, "title": input.get("title").and_then(Value::as_str).unwrap_or("") })
        }
        other => fail!("invalid_arguments", "surface element type must be shape, connector, text or group, not {other}"),
    }
    .as_object()
    .cloned()
    .unwrap_or_default();
    for (k, v) in input {
        if !matches!(
            k.as_str(),
            "x" | "y"
                | "width"
                | "height"
                | "sourceId"
                | "sourcePosition"
                | "targetId"
                | "targetPosition"
        ) {
            fields.insert(k.clone(), v.clone());
        }
    }
    if kind == "connector"
        && let Some(label) = input.get("label").and_then(Value::as_str)
    {
        fields.remove("label");
        fields.insert("text".into(), json!(label));
    }
    fields.insert("type".into(), json!(kind));
    fields.insert("id".into(), json!(id));
    fields.insert("index".into(), json!(index));
    fields.insert("seed".into(), json!(seed()));
    let el = values.insert(txn, id.as_str(), MapPrelim::default());
    write_fields(txn, &el, &fields);
    Ok(id)
}

pub fn update_element(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    id: &str,
    input: &JsonMap<String, Value>,
) -> Result<Value> {
    let Some(values) = elements_value_map(txn, blocks_map) else {
        fail!("element_not_found", "document has no surface elements");
    };
    let Some(el) = element_map(txn, &values, id) else {
        fail!("element_not_found", "surface element {id} does not exist");
    };
    let mut fields = input.clone();
    for k in ["type", "id", "seed"] {
        if fields.remove(k).is_some() {
            fail!("unsupported_edit", "{k} cannot be changed");
        }
    }
    let geo: Vec<_> = ["x", "y", "width", "height"]
        .iter()
        .filter(|k| fields.contains_key(**k))
        .copied()
        .collect();
    if !geo.is_empty() {
        let cur = ydoc::get_str(txn, &el, "xywh")
            .and_then(|s| parse_xywh(&s))
            .unwrap_or([0.0, 0.0, 100.0, 100.0]);
        let get = |k: &str, i: usize| fields.get(k).and_then(Value::as_f64).unwrap_or(cur[i]);
        let new = xywh(get("x", 0), get("y", 1), get("width", 2), get("height", 3));
        for k in geo {
            fields.remove(k);
        }
        fields.insert("xywh".into(), json!(new));
    }
    if let Some(label) = fields.remove("label") {
        fields.insert("text".into(), label);
    }
    write_fields(txn, &el, &fields);
    Ok(element_json(txn, id, &el))
}

/// Delete an element, detaching it from groups and frames. Mindmaps take their nodes.
pub fn delete_element(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    id: &str,
) -> Result<Vec<String>> {
    let Some(values) = elements_value_map(txn, blocks_map) else {
        fail!("element_not_found", "document has no surface elements");
    };
    let Some(el) = element_map(txn, &values, id) else {
        fail!("element_not_found", "surface element {id} does not exist");
    };
    let mut doomed = vec![id.to_owned()];
    if ydoc::get_str(txn, &el, "type").as_deref() == Some("mindmap")
        && let Some(kids) = ydoc::get_map(txn, &el, "children")
    {
        doomed.extend(kids.keys(txn).map(str::to_owned));
    }
    let owners: Vec<MapRef> = values
        .iter(txn)
        .filter_map(|(_, v)| match v {
            Out::YMap(m) => ydoc::get_map(txn, &m, "children"),
            _ => None,
        })
        .collect();
    for owner in owners {
        for d in &doomed {
            owner.remove(txn, d);
        }
    }
    let frames: Vec<MapRef> = blocks_map
        .iter(txn)
        .filter_map(|(_, v)| match v {
            Out::YMap(b) => ydoc::get_map(txn, &b, "prop:childElementIds"),
            _ => None,
        })
        .collect();
    for m in frames {
        for d in &doomed {
            m.remove(txn, d);
        }
    }
    for d in &doomed {
        values.remove(txn, d);
    }
    Ok(doomed)
}

// ── canvas blocks ──────────────────────────────────────────────────────────────

/// Add a note (page-level, visible in both modes), frame or edgeless-text block.
pub fn add_canvas_block(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    kind: &str,
    input: &JsonMap<String, Value>,
) -> Result<Vec<String>> {
    let num = |k: &str, d: f64| input.get(k).and_then(Value::as_f64).unwrap_or(d);
    let text = input
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    match kind {
        "note" => {
            let Some(page) = blocks::page_id(txn, blocks_map) else {
                fail!("doc_malformed", "document has no affine:page block");
            };
            let page_b = blocks::require_block(txn, blocks_map, &page)?;
            let index = blocks::next_canvas_index(txn, blocks_map);
            let (id, b) = blocks::new_block(txn, blocks_map, "affine:note");
            let xy = if input.contains_key("x") || input.contains_key("y") {
                xywh(
                    num("x", 0.0),
                    num("y", 0.0),
                    num("width", 800.0),
                    num("height", 92.0),
                )
            } else {
                DEFAULT_NOTE_XYWH.to_owned()
            };
            ydoc::set_str(txn, &b, "prop:xywh", &xy);
            ydoc::set_str(txn, &b, "prop:index", &index);
            ydoc::set_any(txn, &b, "prop:lockedBySelf", Any::Bool(false));
            ydoc::set_any(txn, &b, "prop:hidden", Any::Bool(false));
            ydoc::set_str(
                txn,
                &b,
                "prop:displayMode",
                input
                    .get("displayMode")
                    .and_then(Value::as_str)
                    .unwrap_or("both"),
            );
            let bg = ydoc::new_map(txn, &b, "prop:background");
            ydoc::set_str(txn, &bg, "light", "#ffffff");
            ydoc::set_str(txn, &bg, "dark", "#252525");
            let edgeless = ydoc::new_map(txn, &b, "prop:edgeless");
            ydoc::set_json(
                txn,
                &edgeless,
                "style",
                &json!({ "borderRadius": 8, "borderSize": 1, "borderStyle": "solid", "shadowType": "none" }),
            );
            blocks::attach(txn, &page_b, &id, None);
            let mut ids = vec![id.clone()];
            let (pid, p) = blocks::new_block(txn, blocks_map, "affine:paragraph");
            ydoc::set_str(txn, &p, "prop:type", "text");
            ydoc::set_text(txn, &p, "prop:text", &[Delta::plain(text)]);
            blocks::attach(txn, &b, &pid, None);
            ids.push(pid);
            Ok(ids)
        }
        "frame" => {
            let surface = blocks::ensure_surface(txn, blocks_map)?;
            let surface_b = blocks::require_block(txn, blocks_map, &surface)?;
            // Frames sit behind their contents: allocate below the lowest index.
            let lowest = lowest_canvas_index(txn, blocks_map);
            let index = order::key_between(None, lowest.as_deref())?;
            let presentation = next_presentation_index(txn, blocks_map);
            let (id, b) = blocks::new_block(txn, blocks_map, "affine:frame");
            ydoc::set_text(
                txn,
                &b,
                "prop:title",
                &[Delta::plain(if text.is_empty() {
                    "Frame".to_owned()
                } else {
                    text
                })],
            );
            ydoc::set_str(
                txn,
                &b,
                "prop:background",
                input
                    .get("background")
                    .and_then(Value::as_str)
                    .unwrap_or("transparent"),
            );
            ydoc::set_str(
                txn,
                &b,
                "prop:xywh",
                &xywh(
                    num("x", 0.0),
                    num("y", 0.0),
                    num("width", 800.0),
                    num("height", 600.0),
                ),
            );
            ydoc::set_str(txn, &b, "prop:index", &index);
            let kids = ydoc::new_map(txn, &b, "prop:childElementIds");
            for k in input
                .get("children")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                ydoc::set_any(txn, &kids, k, Any::Bool(true));
            }
            ydoc::set_str(txn, &b, "prop:presentationIndex", &presentation);
            ydoc::set_any(txn, &b, "prop:lockedBySelf", Any::Bool(false));
            blocks::attach(txn, &surface_b, &id, None);
            Ok(vec![id])
        }
        "edgeless_text" => {
            let surface = blocks::ensure_surface(txn, blocks_map)?;
            let surface_b = blocks::require_block(txn, blocks_map, &surface)?;
            let index = blocks::next_canvas_index(txn, blocks_map);
            let (id, b) = blocks::new_block(txn, blocks_map, "affine:edgeless-text");
            ydoc::set_str(
                txn,
                &b,
                "prop:xywh",
                &xywh(
                    num("x", 0.0),
                    num("y", 0.0),
                    num("width", 200.0),
                    num("height", 50.0),
                ),
            );
            ydoc::set_str(txn, &b, "prop:index", &index);
            ydoc::set_any(txn, &b, "prop:lockedBySelf", Any::Bool(false));
            ydoc::set_any(txn, &b, "prop:scale", Any::from(1i64));
            ydoc::set_any(txn, &b, "prop:rotate", Any::from(0i64));
            ydoc::set_any(txn, &b, "prop:hasMaxWidth", Any::Bool(false));
            ydoc::set_str(txn, &b, "prop:color", "--affine-text-primary-color");
            ydoc::set_str(txn, &b, "prop:fontFamily", "Inter");
            ydoc::set_str(txn, &b, "prop:fontStyle", "normal");
            ydoc::set_str(txn, &b, "prop:fontWeight", "regular");
            ydoc::set_str(txn, &b, "prop:textAlign", "left");
            blocks::attach(txn, &surface_b, &id, None);
            let mut ids = vec![id.clone()];
            if !text.is_empty() {
                let (pid, p) = blocks::new_block(txn, blocks_map, "affine:paragraph");
                ydoc::set_str(txn, &p, "prop:type", "text");
                ydoc::set_text(txn, &p, "prop:text", &[Delta::plain(text)]);
                blocks::attach(txn, &b, &pid, None);
                ids.push(pid);
            }
            Ok(ids)
        }
        other => fail!(
            "invalid_arguments",
            "canvas block must be note, frame or edgeless_text, not {other}"
        ),
    }
}

fn lowest_canvas_index<T: ReadTxn>(txn: &T, blocks_map: &MapRef) -> Option<String> {
    let mut low: Option<String> = None;
    let mut consider = |i: Option<String>| {
        if let Some(i) = i
            && low.as_ref().is_none_or(|l| &i < l)
        {
            low = Some(i);
        }
    };
    for (_, v) in blocks_map.iter(txn) {
        if let Out::YMap(b) = v
            && matches!(
                blocks::flavour(txn, &b).as_str(),
                "affine:note" | "affine:frame" | "affine:edgeless-text" | "affine:image"
            )
        {
            consider(ydoc::get_str(txn, &b, "prop:index"));
        }
    }
    if let Some(values) = elements_value_map(txn, blocks_map) {
        for (_, v) in values.iter(txn) {
            if let Out::YMap(m) = v {
                consider(ydoc::get_str(txn, &m, "index"));
            }
        }
    }
    low
}

fn next_presentation_index<T: ReadTxn>(txn: &T, blocks_map: &MapRef) -> String {
    let top = blocks_map
        .iter(txn)
        .filter_map(|(_, v)| match v {
            Out::YMap(b) if blocks::flavour(txn, &b) == "affine:frame" => {
                ydoc::get_str(txn, &b, "prop:presentationIndex")
            }
            _ => None,
        })
        .max();
    order::key_between(top.as_deref(), None).unwrap_or_else(|_| "a0".to_owned())
}

/// Move/resize a canvas block or change its background.
pub fn update_canvas_block(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    id: &str,
    input: &JsonMap<String, Value>,
) -> Result<Value> {
    let b = blocks::require_block(txn, blocks_map, id)?;
    let fl = blocks::flavour(txn, &b);
    if b.get(txn, "prop:xywh").is_none() {
        fail!("unsupported_edit", "{fl} block {id} is not a canvas block");
    }
    let cur = ydoc::get_str(txn, &b, "prop:xywh")
        .and_then(|s| parse_xywh(&s))
        .unwrap_or([0.0; 4]);
    if ["x", "y", "width", "height"]
        .iter()
        .any(|k| input.contains_key(*k))
    {
        let get = |k: &str, i: usize| input.get(k).and_then(Value::as_f64).unwrap_or(cur[i]);
        ydoc::set_str(
            txn,
            &b,
            "prop:xywh",
            &xywh(get("x", 0), get("y", 1), get("width", 2), get("height", 3)),
        );
    }
    if let Some(bg) = input.get("background").and_then(Value::as_str) {
        ydoc::set_str(txn, &b, "prop:background", bg);
    }
    if let Some(title) = input.get("title").and_then(Value::as_str) {
        if fl != "affine:frame" {
            fail!("unsupported_edit", "only frames have a title");
        }
        match ydoc::get_text(txn, &b, "prop:title") {
            Some(t) => ydoc::replace_text(txn, &t, &[Delta::plain(title)]),
            None => {
                ydoc::set_text(txn, &b, "prop:title", &[Delta::plain(title)]);
            }
        }
    }
    if let Some(mode) = input.get("displayMode").and_then(Value::as_str) {
        if fl != "affine:note" {
            fail!("unsupported_edit", "only notes have a display mode");
        }
        if !matches!(mode, "both" | "doc" | "edgeless") {
            fail!(
                "invalid_arguments",
                "displayMode must be both, doc or edgeless"
            );
        }
        ydoc::set_str(txn, &b, "prop:displayMode", mode);
    }
    Ok(blocks::snapshot(txn, blocks_map, id).unwrap_or(Value::Null))
}

/// Replace which elements/blocks a frame owns.
pub fn set_frame_children(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    frame: &str,
    children: &[String],
) -> Result<()> {
    let b = blocks::require_block(txn, blocks_map, frame)?;
    if blocks::flavour(txn, &b) != "affine:frame" {
        fail!("not_a_frame", "block {frame} is not a frame");
    }
    let values = elements_value_map(txn, blocks_map);
    for c in children {
        let exists = values
            .as_ref()
            .is_some_and(|v| element_map(txn, v, c).is_some())
            || blocks::block(txn, blocks_map, c).is_some();
        if !exists {
            fail!("element_not_found", "frame child {c} does not exist");
        }
    }
    let m = b.insert(txn, "prop:childElementIds", MapPrelim::default());
    for c in children {
        ydoc::set_any(txn, &m, c, Any::Bool(true));
    }
    Ok(())
}

// ── mindmaps ───────────────────────────────────────────────────────────────────

pub const LAYOUTS: &[(&str, i64)] = &[("right", 0), ("left", 1), ("balance", 2)];

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, PartialEq)]
pub struct Outline {
    pub text: String,
    #[serde(default)]
    pub children: Vec<Outline>,
}

struct Node {
    id: String,
    parent: Option<String>,
    index: String,
    collapsed: bool,
    children: Vec<String>,
}

struct Tree {
    map: MapRef,
    nodes: HashMap<String, Node>,
    root: String,
}

fn read_tree<T: ReadTxn>(txn: &T, values: &MapRef, mindmap_id: &str) -> Result<Tree> {
    let Some(map) = element_map(txn, values, mindmap_id) else {
        fail!(
            "mindmap_not_found",
            "{mindmap_id} is not an element of this document"
        );
    };
    if ydoc::get_str(txn, &map, "type").as_deref() != Some("mindmap") {
        fail!("mindmap_not_found", "{mindmap_id} is not a mindmap");
    }
    let Some(details) = ydoc::get_map(txn, &map, "children") else {
        fail!(
            "mindmap_malformed",
            "mindmap {mindmap_id} has no children map"
        );
    };
    let mut nodes = HashMap::new();
    for (id, v) in details.iter(txn) {
        let d = ydoc::out_to_json(txn, &v);
        let Some(index) = d["index"].as_str() else {
            fail!("mindmap_malformed", "node {id} has no index");
        };
        let el = element_map(txn, values, id);
        if el
            .as_ref()
            .is_none_or(|e| ydoc::get_str(txn, e, "type").as_deref() != Some("shape"))
        {
            fail!("mindmap_malformed", "node {id} is not a shape element");
        }
        nodes.insert(
            id.to_owned(),
            Node {
                id: id.to_owned(),
                parent: d["parent"].as_str().map(str::to_owned),
                index: index.to_owned(),
                collapsed: d["collapsed"].as_bool().unwrap_or(false),
                children: Vec::new(),
            },
        );
    }
    let roots: Vec<String> = nodes
        .values()
        .filter(|n| n.parent.is_none())
        .map(|n| n.id.clone())
        .collect();
    if roots.len() != 1 {
        fail!(
            "mindmap_malformed",
            "mindmap {mindmap_id} must have exactly one root, found {}",
            roots.len()
        );
    }
    let mut links: Vec<(String, String, String)> = nodes
        .values()
        .filter_map(|n| n.parent.clone().map(|p| (p, n.index.clone(), n.id.clone())))
        .collect();
    links.sort();
    for (p, _, c) in links {
        match nodes.get_mut(&p) {
            Some(parent) => parent.children.push(c),
            None => fail!("mindmap_malformed", "node {c} has a missing parent {p}"),
        }
    }
    // Cycle check.
    for start in nodes.keys() {
        let mut seen = HashSet::new();
        let mut cur = Some(start.clone());
        while let Some(c) = cur {
            if !seen.insert(c.clone()) {
                fail!("mindmap_malformed", "mindmap {mindmap_id} contains a cycle");
            }
            cur = nodes.get(&c).and_then(|n| n.parent.clone());
        }
    }
    Ok(Tree {
        map,
        nodes,
        root: roots[0].clone(),
    })
}

fn node_bounds<T: ReadTxn>(txn: &T, values: &MapRef, id: &str) -> [f64; 4] {
    element_map(txn, values, id)
        .and_then(|e| ydoc::get_str(txn, &e, "xywh"))
        .and_then(|s| parse_xywh(&s))
        .unwrap_or([0.0, 0.0, 100.0, 30.0])
}

fn node_style(style: i64, root: bool, branch: usize, depth: usize) -> Value {
    let black = json!({ "light": "#000000", "dark": "#ffffff" });
    let mut s = json!({ "textResizing": 0, "maxWidth": 512, "filled": true, "color": "#000000", "fontFamily": "blocksuite:surface:Poppins" });
    let extra = match style {
        4 => {
            json!({ "radius": 0, "strokeWidth": 0, "strokeColor": "transparent", "fillColor": "transparent", "color": black,
            "fontFamily": "blocksuite:surface:Kalam", "fontSize": if root { 22 } else { 18 }, "fontWeight": "700",
            "padding": if root { json!([0, 10]) } else { json!([1.5, 10]) } })
        }
        3 => json!({ "radius": 10, "strokeWidth": if root { 0 } else { 2 },
            "strokeColor": if root { "transparent" } else { ["#fcd34d", "#3cbc36", "#5cc7ba"][(depth.max(1) - 1) % 3] },
            "fillColor": if root { "#fcd34d" } else { "#ffffff" }, "fontSize": 16, "fontWeight": "500",
            "padding": if root { json!([10, 22]) } else { json!([6, 22]) },
            "shadow": { "blur": 12, "offsetX": 0, "offsetY": 0, "color": "rgba(66, 65, 73, 0.18)" } }),
        2 => json!({ "radius": 3, "strokeWidth": 3, "strokeColor": black,
            "fillColor": if root { "#fcd34d" } else { ["#84cfff", "#7ae2d5", "#fcd34d"][(depth.max(1) - 1).min(2)] },
            "fontSize": if root { 18 } else { 16 }, "fontWeight": "600",
            "padding": if root { json!([11, 22]) } else { json!([6, 22]) },
            "shadow": { "blur": 0, "offsetX": 3, "offsetY": 3, "color": black } }),
        _ => json!({ "radius": 8, "strokeWidth": if root { 4 } else { 3 },
            "strokeColor": if root { "#53b2ef" } else { ["#6e52df", "#e96cab", "#ff8c38", "#fcd34d", "#3cbc36", "#7ae2d5"][branch % 6] },
            "fillColor": "#ffffff", "fontSize": if root { 20 } else { 16 }, "fontWeight": if root { "600" } else { "500" },
            "padding": if root { json!([11, 22]) } else { json!([6, 22]) },
            "shadow": { "offsetX": 0, "offsetY": 6, "blur": 12, "color": "rgba(0, 0, 0, 0.14)" } }),
    };
    if let (Some(s), Some(e)) = (s.as_object_mut(), extra.as_object()) {
        s.extend(e.clone());
    }
    s
}

/// Estimate label bounds until the editor measures the text itself.
fn resize_label(txn: &mut TransactionMut, el: &MapRef) {
    let [x, y, _, _] = ydoc::get_str(txn, el, "xywh")
        .and_then(|s| parse_xywh(&s))
        .unwrap_or([0.0; 4]);
    let font = ydoc::get_f64(txn, el, "fontSize").unwrap_or(20.0);
    let pad = ydoc::get_json(txn, el, "padding");
    let (py, px) = (
        pad[0].as_f64().unwrap_or(10.0),
        pad[1].as_f64().unwrap_or(20.0),
    );
    let max = ydoc::get_f64(txn, el, "maxWidth").unwrap_or(512.0);
    let label = ydoc::get_str(txn, el, "text").unwrap_or_default();
    let widths: Vec<f64> = label
        .split('\n')
        .map(|l| l.chars().count() as f64 * font * 0.65)
        .collect();
    let width = widths
        .iter()
        .fold(100.0f64, |m, w| m.max(w + px * 2.0))
        .min(max);
    let lines: f64 = widths
        .iter()
        .map(|w| (w / (width - px * 2.0).max(1.0)).ceil().max(1.0))
        .sum();
    ydoc::set_str(
        txn,
        el,
        "xywh",
        &xywh(x, y, width, (lines * font * 1.4 + py * 2.0).max(30.0)),
    );
}

fn style_tree(txn: &mut TransactionMut, values: &MapRef, tree: &Tree) {
    let style = ydoc::get_f64(txn, &tree.map, "style").unwrap_or(1.0) as i64;
    let mut stack = vec![(tree.root.clone(), 0usize, 0usize)];
    while let Some((id, branch, depth)) = stack.pop() {
        let Some(el) = element_map(txn, values, &id) else {
            continue;
        };
        let s = node_style(style, depth == 0, branch, depth);
        if let Some(obj) = s.as_object() {
            for (k, v) in obj {
                ydoc::set_json(txn, &el, k, v);
            }
            if !obj.contains_key("shadow") {
                el.remove(txn, "shadow");
            }
        }
        resize_label(txn, &el);
        for (i, c) in tree.nodes[&id].children.iter().enumerate() {
            stack.push((c.clone(), if depth == 0 { i } else { branch }, depth + 1));
        }
    }
}

fn layout_tree(txn: &mut TransactionMut, values: &MapRef, tree: &Tree) {
    fn height(
        txn: &TransactionMut,
        values: &MapRef,
        tree: &Tree,
        id: &str,
        cache: &mut HashMap<String, f64>,
    ) -> f64 {
        if let Some(h) = cache.get(id) {
            return *h;
        }
        let node = &tree.nodes[id];
        let own = node_bounds(txn, values, id)[3];
        let span = if node.collapsed {
            0.0
        } else {
            span(txn, values, tree, &node.children, cache)
        };
        let h = own.max(span);
        cache.insert(id.to_owned(), h);
        h
    }
    fn span(
        txn: &TransactionMut,
        values: &MapRef,
        tree: &Tree,
        kids: &[String],
        cache: &mut HashMap<String, f64>,
    ) -> f64 {
        if kids.is_empty() {
            return 0.0;
        }
        kids.iter()
            .map(|k| height(txn, values, tree, k, cache))
            .sum::<f64>()
            + 45.0 * (kids.len() - 1) as f64
    }
    #[allow(clippy::too_many_arguments)]
    fn place(
        txn: &mut TransactionMut,
        values: &MapRef,
        tree: &Tree,
        id: &str,
        kids: &[String],
        right: bool,
        first: bool,
        cache: &mut HashMap<String, f64>,
    ) {
        if tree.nodes[id].collapsed {
            return;
        }
        let [x, y, w, h] = node_bounds(txn, values, id);
        let tree_h = if first {
            h.max(span(txn, values, tree, kids, cache))
        } else {
            height(txn, values, tree, id, cache)
        };
        let mut cursor = y + (h - tree_h) / 2.0;
        if h >= tree_h && !kids.is_empty() {
            cursor += (h - node_bounds(txn, values, &kids[0])[3]) / 2.0;
        }
        for k in kids {
            let [_, _, cw, ch] = node_bounds(txn, values, k);
            let bh = height(txn, values, tree, k, cache);
            let gap = if first { 200.0 } else { 110.0 };
            let cx = if right { x + w + gap } else { x - gap - cw };
            if let Some(el) = element_map(txn, values, k) {
                ydoc::set_str(
                    txn,
                    &el,
                    "xywh",
                    &xywh(cx, cursor + (bh - ch) / 2.0, cw, ch),
                );
            }
            let grand = tree.nodes[k].children.clone();
            place(txn, values, tree, k, &grand, right, false, cache);
            cursor += bh + 45.0;
        }
    }
    let mut cache = HashMap::new();
    let kids = tree.nodes[&tree.root].children.clone();
    let layout = ydoc::get_f64(txn, &tree.map, "layoutType").unwrap_or(0.0) as i64;
    if layout == 2 {
        let split = kids.len().div_ceil(2);
        place(
            txn,
            values,
            tree,
            &tree.root,
            &kids[..split],
            true,
            true,
            &mut cache,
        );
        let mut left: Vec<String> = kids[split..].to_vec();
        left.reverse();
        place(
            txn, values, tree, &tree.root, &left, false, true, &mut cache,
        );
    } else {
        place(
            txn,
            values,
            tree,
            &tree.root,
            &kids,
            layout == 0,
            true,
            &mut cache,
        );
    }
}

fn add_node_shape(txn: &mut TransactionMut, blocks_map: &MapRef, label: &str) -> Result<String> {
    if label.trim().is_empty() {
        fail!("invalid_arguments", "mindmap node text must not be blank");
    }
    let mut input = JsonMap::new();
    input.insert("text".into(), json!(label));
    add_element(txn, blocks_map, "shape", &input)
}

fn set_detail(
    txn: &mut TransactionMut,
    details: &MapRef,
    id: &str,
    index: &str,
    parent: Option<&str>,
    collapsed: bool,
) {
    let mut d = JsonMap::new();
    d.insert("index".into(), json!(index));
    if let Some(p) = parent {
        d.insert("parent".into(), json!(p));
    }
    if collapsed {
        d.insert("collapsed".into(), json!(true));
    }
    ydoc::set_json(txn, details, id, &Value::Object(d));
}

fn relayout(txn: &mut TransactionMut, blocks_map: &MapRef, mindmap_id: &str) -> Result<()> {
    let values = ensure_elements(txn, blocks_map)?;
    let tree = read_tree(txn, &values, mindmap_id)?;
    style_tree(txn, &values, &tree);
    let tree = read_tree(txn, &values, mindmap_id)?;
    layout_tree(txn, &values, &tree);
    Ok(())
}

fn layout_code(layout: &str) -> Result<i64> {
    LAYOUTS
        .iter()
        .find(|(n, _)| *n == layout)
        .map(|(_, c)| *c)
        .ok_or_else(|| {
            CliError::new("invalid_arguments", "layout must be right, left or balance").into()
        })
}

/// Create a mindmap with a root and an optional nested outline. Returns (mindmapId, rootId).
pub fn create_mindmap(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    root: &Outline,
    layout: &str,
    style: i64,
    x: f64,
    y: f64,
) -> Result<(String, String)> {
    if !(1..=4).contains(&style) {
        fail!("invalid_arguments", "mindmap style must be 1-4");
    }
    let layout = layout_code(layout)?;
    let values = ensure_elements(txn, blocks_map)?;
    let root_id = add_node_shape(txn, blocks_map, &root.text)?;
    if let Some(el) = element_map(txn, &values, &root_id) {
        let [_, _, w, h] = node_bounds(txn, &values, &root_id);
        ydoc::set_str(txn, &el, "xywh", &xywh(x, y, w, h));
    }
    let mindmap_id = ydoc::random_string(
        10,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-",
    );
    let index = blocks::next_canvas_index(txn, blocks_map);
    let mm = values.insert(txn, mindmap_id.as_str(), MapPrelim::default());
    ydoc::set_str(txn, &mm, "id", &mindmap_id);
    ydoc::set_str(txn, &mm, "type", "mindmap");
    ydoc::set_str(txn, &mm, "index", &index);
    ydoc::set_any(txn, &mm, "seed", Any::from(seed()));
    ydoc::set_any(txn, &mm, "style", Any::from(style));
    ydoc::set_any(txn, &mm, "lockedBySelf", Any::Bool(false));
    ydoc::set_any(txn, &mm, "layoutType", Any::from(layout));
    let details = ydoc::new_map(txn, &mm, "children");
    set_detail(txn, &details, &root_id, "a0", None, false);
    let mut stack: Vec<(String, &Outline)> = vec![(root_id.clone(), root)];
    while let Some((parent, node)) = stack.pop() {
        let keys = order::keys_after(None, node.children.len())?;
        for (child, key) in node.children.iter().zip(keys) {
            let id = add_node_shape(txn, blocks_map, &child.text)?;
            set_detail(txn, &details, &id, &key, Some(&parent), false);
            stack.push((id, child));
        }
    }
    relayout(txn, blocks_map, &mindmap_id)?;
    Ok((mindmap_id, root_id))
}

pub fn read_mindmap<T: ReadTxn>(txn: &T, blocks_map: &MapRef, mindmap_id: &str) -> Result<Value> {
    let Some(values) = elements_value_map(txn, blocks_map) else {
        fail!("mindmap_not_found", "document has no surface elements");
    };
    let tree = read_tree(txn, &values, mindmap_id)?;
    let mut ordered = Vec::new();
    let mut stack = vec![tree.root.clone()];
    while let Some(id) = stack.pop() {
        let n = &tree.nodes[&id];
        let el = element_map(txn, &values, &id);
        ordered.push(json!({
            "nodeId": id, "parentId": n.parent, "index": n.index, "collapsed": n.collapsed,
            "text": el.as_ref().and_then(|e| ydoc::get_str(txn, e, "text")),
            "xywh": el.as_ref().and_then(|e| ydoc::get_str(txn, e, "xywh")),
            "children": n.children,
        }));
        stack.extend(n.children.iter().rev().cloned());
    }
    let layout = ydoc::get_f64(txn, &tree.map, "layoutType").unwrap_or(0.0) as i64;
    Ok(json!({
        "mindmapId": mindmap_id,
        "rootId": tree.root,
        "layout": LAYOUTS.iter().find(|(_, c)| *c == layout).map(|(n, _)| *n),
        "style": ydoc::get_f64(txn, &tree.map, "style").unwrap_or(1.0) as i64,
        "locked": ydoc::get_bool(txn, &tree.map, "lockedBySelf").unwrap_or(false),
        "nodes": ordered,
    }))
}

fn check_unlocked<T: ReadTxn>(txn: &T, tree: &Tree) -> Result<()> {
    if ydoc::get_bool(txn, &tree.map, "lockedBySelf").unwrap_or(false) {
        fail!("mindmap_locked", "the mindmap is locked; unlock it first");
    }
    Ok(())
}

fn index_before(
    tree: &Tree,
    parent: &str,
    before: Option<&str>,
    exclude: Option<&str>,
) -> Result<String> {
    let sibs: Vec<&Node> = tree.nodes[parent]
        .children
        .iter()
        .filter(|c| Some(c.as_str()) != exclude)
        .map(|c| &tree.nodes[c])
        .collect();
    let pos = match before {
        None => sibs.len(),
        Some(b) => match sibs.iter().position(|n| n.id == b) {
            Some(p) => p,
            None => fail!("invalid_arguments", "{b} is not a child of {parent}"),
        },
    };
    order::key_between(
        pos.checked_sub(1).map(|i| sibs[i].index.as_str()),
        sibs.get(pos).map(|n| n.index.as_str()),
    )
}

pub fn add_mindmap_node(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    mindmap_id: &str,
    parent: &str,
    text: &str,
    before: Option<&str>,
) -> Result<String> {
    let values = ensure_elements(txn, blocks_map)?;
    let tree = read_tree(txn, &values, mindmap_id)?;
    check_unlocked(txn, &tree)?;
    if !tree.nodes.contains_key(parent) {
        fail!(
            "node_not_found",
            "{parent} is not a node of mindmap {mindmap_id}"
        );
    }
    let index = index_before(&tree, parent, before, None)?;
    let id = add_node_shape(txn, blocks_map, text)?;
    let details = ydoc::get_map(txn, &tree.map, "children").expect("checked by read_tree");
    set_detail(txn, &details, &id, &index, Some(parent), false);
    relayout(txn, blocks_map, mindmap_id)?;
    Ok(id)
}

pub fn update_mindmap_node(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    mindmap_id: &str,
    node: &str,
    text: Option<&str>,
    collapsed: Option<bool>,
) -> Result<()> {
    let values = ensure_elements(txn, blocks_map)?;
    let tree = read_tree(txn, &values, mindmap_id)?;
    check_unlocked(txn, &tree)?;
    let Some(n) = tree.nodes.get(node) else {
        fail!(
            "node_not_found",
            "{node} is not a node of mindmap {mindmap_id}"
        );
    };
    if let Some(t) = text {
        if t.trim().is_empty() {
            fail!("invalid_arguments", "node text must not be blank");
        }
        let el = element_map(txn, &values, node).expect("checked by read_tree");
        ydoc::set_text(txn, &el, "text", &[Delta::plain(t)]);
    }
    if let Some(c) = collapsed {
        let details = ydoc::get_map(txn, &tree.map, "children").expect("checked by read_tree");
        set_detail(txn, &details, node, &n.index, n.parent.as_deref(), c);
    }
    relayout(txn, blocks_map, mindmap_id)
}

pub fn reparent_mindmap_node(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    mindmap_id: &str,
    node: &str,
    parent: &str,
    before: Option<&str>,
) -> Result<()> {
    let values = ensure_elements(txn, blocks_map)?;
    let tree = read_tree(txn, &values, mindmap_id)?;
    check_unlocked(txn, &tree)?;
    if node == tree.root {
        fail!("invalid_arguments", "the root node cannot be moved");
    }
    if !tree.nodes.contains_key(node) || !tree.nodes.contains_key(parent) {
        fail!(
            "node_not_found",
            "node or parent is not part of mindmap {mindmap_id}"
        );
    }
    let mut cur = Some(parent.to_owned());
    while let Some(c) = cur {
        if c == node {
            fail!(
                "invalid_arguments",
                "cannot move a node under its own subtree"
            );
        }
        cur = tree.nodes[&c].parent.clone();
    }
    let index = index_before(&tree, parent, before, Some(node))?;
    let details = ydoc::get_map(txn, &tree.map, "children").expect("checked by read_tree");
    set_detail(
        txn,
        &details,
        node,
        &index,
        Some(parent),
        tree.nodes[node].collapsed,
    );
    relayout(txn, blocks_map, mindmap_id)
}

/// Remove a node and its subtree from a mindmap.
pub fn delete_mindmap_node(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    mindmap_id: &str,
    node: &str,
) -> Result<Vec<String>> {
    let values = ensure_elements(txn, blocks_map)?;
    let tree = read_tree(txn, &values, mindmap_id)?;
    check_unlocked(txn, &tree)?;
    if node == tree.root {
        fail!(
            "invalid_arguments",
            "delete the whole mindmap to remove its root"
        );
    }
    if !tree.nodes.contains_key(node) {
        fail!(
            "node_not_found",
            "{node} is not a node of mindmap {mindmap_id}"
        );
    }
    let mut doomed = Vec::new();
    let mut stack = vec![node.to_owned()];
    while let Some(n) = stack.pop() {
        stack.extend(tree.nodes[&n].children.clone());
        doomed.push(n);
    }
    let details = ydoc::get_map(txn, &tree.map, "children").expect("checked by read_tree");
    for d in &doomed {
        details.remove(txn, d);
        values.remove(txn, d);
    }
    relayout(txn, blocks_map, mindmap_id)?;
    Ok(doomed)
}

pub fn set_mindmap(
    txn: &mut TransactionMut,
    blocks_map: &MapRef,
    mindmap_id: &str,
    layout: Option<&str>,
    style: Option<i64>,
    locked: Option<bool>,
) -> Result<()> {
    let values = ensure_elements(txn, blocks_map)?;
    let tree = read_tree(txn, &values, mindmap_id)?;
    if let Some(l) = locked {
        ydoc::set_any(txn, &tree.map, "lockedBySelf", Any::Bool(l));
    }
    if layout.is_none() && style.is_none() {
        return Ok(());
    }
    check_unlocked(txn, &tree)?;
    if let Some(l) = layout {
        ydoc::set_any(txn, &tree.map, "layoutType", Any::from(layout_code(l)?));
    }
    if let Some(s) = style {
        if !(1..=4).contains(&s) {
            fail!("invalid_arguments", "mindmap style must be 1-4");
        }
        ydoc::set_any(txn, &tree.map, "style", Any::from(s));
    }
    relayout(txn, blocks_map, mindmap_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::new_page_doc;
    use yrs::Transact;

    #[test]
    fn elements_and_frames() {
        let (doc, note) = new_page_doc("T");
        let bm = doc.blocks();
        let mut txn = doc.doc.transact_mut();
        let mut a = JsonMap::new();
        a.insert("text".into(), json!("A"));
        a.insert("x".into(), json!(10));
        let s1 = add_element(&mut txn, &bm, "shape", &a).unwrap();
        let s2 = add_element(&mut txn, &bm, "shape", &JsonMap::new()).unwrap();
        let mut c = JsonMap::new();
        c.insert("sourceId".into(), json!(s1));
        c.insert("targetId".into(), json!(s2));
        c.insert("label".into(), json!("to"));
        let conn = add_element(&mut txn, &bm, "connector", &c).unwrap();
        assert!(add_element(&mut txn, &bm, "connector", &JsonMap::new()).is_err());
        let els = list_elements(&txn, &bm, None);
        assert_eq!(els.len(), 3);
        assert!(els[0]["index"].as_str() < els[2]["index"].as_str());
        assert_eq!(els.iter().find(|e| e["id"] == conn).unwrap()["text"], "to");
        let mut upd = JsonMap::new();
        upd.insert("width".into(), json!(300));
        let e = update_element(&mut txn, &bm, &s1, &upd).unwrap();
        assert_eq!(e["xywh"], "[10,0,300,100]");

        let mut f = JsonMap::new();
        f.insert("children".into(), json!([s1, note]));
        let frame = add_canvas_block(&mut txn, &bm, "frame", &f).unwrap()[0].clone();
        let fi = ydoc::get_str(
            &txn,
            &blocks::block(&txn, &bm, &frame).unwrap(),
            "prop:index",
        )
        .unwrap();
        assert!(
            els.iter()
                .all(|e| e["index"].as_str().unwrap() > fi.as_str())
        );
        let deleted = delete_element(&mut txn, &bm, &s1).unwrap();
        assert_eq!(deleted, vec![s1.clone()]);
        let canvas = canvas(&txn, &bm);
        let fr = canvas["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == frame)
            .unwrap();
        assert_eq!(fr["childElementIds"], json!([note]));
    }

    #[test]
    fn mindmap_lifecycle() {
        let (doc, _) = new_page_doc("T");
        let bm = doc.blocks();
        let mut txn = doc.doc.transact_mut();
        let outline: Outline = serde_json::from_value(json!({
            "text": "Root", "children": [{ "text": "A", "children": [{ "text": "A1" }] }, { "text": "B" }]
        }))
        .unwrap();
        let (mm, root) = create_mindmap(&mut txn, &bm, &outline, "balance", 1, 0.0, 0.0).unwrap();
        let read = read_mindmap(&txn, &bm, &mm).unwrap();
        assert_eq!(read["nodes"].as_array().unwrap().len(), 4);
        assert_eq!(read["nodes"][1]["text"], "A");
        // Balanced: first child right of root, second left.
        let rx = parse_xywh(read["nodes"][0]["xywh"].as_str().unwrap()).unwrap();
        let ax = parse_xywh(read["nodes"][1]["xywh"].as_str().unwrap()).unwrap();
        let bx = parse_xywh(read["nodes"][3]["xywh"].as_str().unwrap()).unwrap();
        assert!(ax[0] > rx[0] && bx[0] < rx[0]);

        let b = read["nodes"][3]["nodeId"].as_str().unwrap().to_owned();
        let a = read["nodes"][1]["nodeId"].as_str().unwrap().to_owned();
        let c = add_mindmap_node(&mut txn, &bm, &mm, &root, "C", Some(&b)).unwrap();
        let order: Vec<String> = read_mindmap(&txn, &bm, &mm).unwrap()["nodes"][0]["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(order, vec![a.clone(), c.clone(), b.clone()]);
        assert!(
            reparent_mindmap_node(
                &mut txn,
                &bm,
                &mm,
                &a,
                read["nodes"][2]["nodeId"].as_str().unwrap(),
                None
            )
            .is_err()
        );
        reparent_mindmap_node(&mut txn, &bm, &mm, &b, &a, None).unwrap();
        set_mindmap(&mut txn, &bm, &mm, None, None, Some(true)).unwrap();
        assert!(update_mindmap_node(&mut txn, &bm, &mm, &a, Some("x"), None).is_err());
        set_mindmap(&mut txn, &bm, &mm, Some("right"), Some(2), Some(false)).unwrap();
        let removed = delete_mindmap_node(&mut txn, &bm, &mm, &a).unwrap();
        assert_eq!(removed.len(), 3);
        let deleted = delete_element(&mut txn, &bm, &mm).unwrap();
        assert_eq!(deleted.len(), 3);
        assert!(list_elements(&txn, &bm, None).is_empty());
    }
}
