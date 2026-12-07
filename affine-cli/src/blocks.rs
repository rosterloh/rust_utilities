//! BlockSuite block tree inside a page doc.
//!
//! ```text
//! blocks: Y.Map<blockId, Y.Map {
//!   "sys:id", "sys:flavour", "sys:version", "sys:parent" (null), "sys:children": Y.Array<id>,
//!   "prop:<name>": value | Y.Text | Y.Map,   // flat dot keys for nested props
//! }>
//! ```
//!
//! A page is `affine:page` -> [`affine:surface` (edgeless canvas), `affine:note`...] and
//! document content lives under the notes. Hierarchy is carried by `sys:children` only
//! (AFFiNE leaves `sys:parent` null), so parents are found by scanning children.
//! Block shapes match AFFiNE 0.27.x (cross-checked with DAWNCR0W/affine-mcp-server).

use std::collections::HashMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use yrs::{Any, Array, ArrayRef, Map, MapPrelim, MapRef, Out, ReadTxn, Transact, TransactionMut};

use crate::error::{CliError, ErrorCode};
use crate::fail;
use crate::ydoc::{self, Delta, YDoc, order};

pub const DEFAULT_NOTE_XYWH: &str = "[0,0,800,92]";

/// Something that can become a block: from markdown, from a `--json` spec, or built in code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BlockSpec {
    Paragraph {
        #[serde(flatten)]
        text: RichText,
    },
    Heading {
        #[serde(default = "default_heading")]
        level: u8,
        #[serde(flatten)]
        text: RichText,
    },
    Quote {
        #[serde(flatten)]
        text: RichText,
    },
    List {
        #[serde(default)]
        style: ListStyle,
        #[serde(default)]
        checked: bool,
        #[serde(flatten)]
        text: RichText,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        children: Vec<BlockSpec>,
    },
    Code {
        #[serde(default)]
        language: Option<String>,
        #[serde(default)]
        text: String,
    },
    Divider,
    Callout {
        #[serde(flatten)]
        text: RichText,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        color: Option<String>,
    },
    Table {
        /// Rows of cells; the first row is the header.
        rows: Vec<Vec<RichText>>,
    },
    Bookmark {
        url: String,
        #[serde(default)]
        caption: Option<String>,
    },
    Image {
        source_id: String,
        #[serde(default)]
        caption: Option<String>,
        #[serde(default)]
        width: Option<f64>,
        #[serde(default)]
        height: Option<f64>,
        #[serde(default)]
        size: Option<f64>,
    },
    Attachment {
        source_id: String,
        name: String,
        #[serde(default)]
        size: f64,
        #[serde(default = "default_mime")]
        mime: String,
        #[serde(default)]
        caption: Option<String>,
    },
    Latex {
        latex: String,
    },
    LinkedDoc {
        doc_id: String,
    },
    SyncedDoc {
        doc_id: String,
    },
    Embed {
        kind: EmbedKind,
        url: String,
        #[serde(default)]
        caption: Option<String>,
    },
    EmbedHtml {
        html: String,
    },
    /// Database block; see `database.rs` for columns, rows and views.
    Database {
        #[serde(default)]
        title: String,
        #[serde(default)]
        kanban: bool,
    },
}

fn default_heading() -> u8 {
    1
}

fn default_mime() -> String {
    "application/octet-stream".to_owned()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ListStyle {
    #[default]
    Bulleted,
    Numbered,
    Todo,
    Toggle,
}

impl ListStyle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bulleted => "bulleted",
            Self::Numbered => "numbered",
            Self::Todo => "todo",
            Self::Toggle => "toggle",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbedKind {
    Youtube,
    Github,
    Figma,
    Loom,
    Iframe,
}

/// Plain `text` or formatted `deltas` (deltas win when both are present).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RichText {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deltas: Option<Vec<Delta>>,
}

impl RichText {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            deltas: None,
        }
    }

    pub fn from_deltas(deltas: Vec<Delta>) -> Self {
        Self {
            text: ydoc::deltas_to_string(&deltas),
            deltas: Some(deltas),
        }
    }

    pub fn deltas(&self) -> Vec<Delta> {
        match &self.deltas {
            Some(d) => d.clone(),
            None if self.text.is_empty() => Vec::new(),
            None => vec![Delta::plain(self.text.clone())],
        }
    }
}

// ── reading ────────────────────────────────────────────────────────────────────

pub fn block<T: ReadTxn>(txn: &T, blocks: &MapRef, id: &str) -> Option<MapRef> {
    ydoc::get_map(txn, blocks, id)
}

pub fn require_block<T: ReadTxn>(txn: &T, blocks: &MapRef, id: &str) -> Result<MapRef> {
    match block(txn, blocks, id) {
        Some(b) => Ok(b),
        None => fail!(BlockNotFound, "block {id} was not found in this document"),
    }
}

pub fn flavour<T: ReadTxn>(txn: &T, block: &MapRef) -> String {
    ydoc::get_str(txn, block, "sys:flavour").unwrap_or_default()
}

pub fn children<T: ReadTxn>(txn: &T, block: &MapRef) -> Vec<String> {
    ydoc::get_array(txn, block, "sys:children")
        .map(|a| ydoc::string_items(txn, &a))
        .unwrap_or_default()
}

pub fn find_by_flavour<T: ReadTxn>(txn: &T, blocks: &MapRef, wanted: &str) -> Option<String> {
    blocks.iter(txn).find_map(|(id, v)| match v {
        Out::YMap(m) if flavour(txn, &m) == wanted => Some(id.to_owned()),
        _ => None,
    })
}

pub fn page_id<T: ReadTxn>(txn: &T, blocks: &MapRef) -> Option<String> {
    find_by_flavour(txn, blocks, "affine:page")
}

/// Parent of a block, found through `sys:children` (AFFiNE keeps `sys:parent` null).
pub fn parent_of<T: ReadTxn>(txn: &T, blocks: &MapRef, child: &str) -> Option<String> {
    if let Some(b) = block(txn, blocks, child)
        && let Some(p) = ydoc::get_str(txn, &b, "sys:parent").filter(|p| !p.is_empty())
    {
        return Some(p);
    }
    blocks.iter(txn).find_map(|(id, v)| match v {
        Out::YMap(m) if children(txn, &m).iter().any(|c| c == child) => Some(id.to_owned()),
        _ => None,
    })
}

/// Blocks in document order (depth-first from the page), then any orphans.
pub fn ordered_ids<T: ReadTxn>(txn: &T, blocks: &MapRef) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut roots: Vec<String> = page_id(txn, blocks).into_iter().collect();
    roots.extend(blocks.keys(txn).map(str::to_owned));
    for root in roots {
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let Some(b) = block(txn, blocks, &id) else {
                continue;
            };
            out.push(id);
            let mut kids = children(txn, &b);
            kids.reverse();
            stack.extend(kids);
        }
    }
    out
}

/// Text-carrying block of a callout (its first paragraph child).
pub fn callout_paragraph<T: ReadTxn>(
    txn: &T,
    blocks: &MapRef,
    callout: &MapRef,
) -> Option<(String, MapRef)> {
    children(txn, callout).into_iter().find_map(|id| {
        let b = block(txn, blocks, &id)?;
        (flavour(txn, &b) == "affine:paragraph").then_some((id, b))
    })
}

/// Child id → parent id for every block, from one pass over `sys:children`.
pub fn parent_map<T: ReadTxn>(txn: &T, blocks: &MapRef) -> HashMap<String, String> {
    let mut parents = HashMap::new();
    for (id, v) in blocks.iter(txn) {
        if let Out::YMap(m) = v {
            for child in children(txn, &m) {
                parents.insert(child, id.to_owned());
            }
        }
    }
    parents
}

/// Snapshots of every block in document order. Linear, unlike calling [`snapshot`] per id.
pub fn snapshot_all<T: ReadTxn>(txn: &T, blocks: &MapRef) -> Vec<Value> {
    let parents = parent_map(txn, blocks);
    ordered_ids(txn, blocks)
        .into_iter()
        .filter_map(|id| {
            snapshot_with_parent(txn, blocks, &id, parents.get(&id).map(String::as_str))
        })
        .collect()
}

/// A JSON view of one block, for listing and searching.
pub fn snapshot<T: ReadTxn>(txn: &T, blocks: &MapRef, id: &str) -> Option<Value> {
    snapshot_with_parent(txn, blocks, id, parent_of(txn, blocks, id).as_deref())
}

fn snapshot_with_parent<T: ReadTxn>(
    txn: &T,
    blocks: &MapRef,
    id: &str,
    parent: Option<&str>,
) -> Option<Value> {
    let b = block(txn, blocks, id)?;
    let flavour = flavour(txn, &b);
    let text_block = if flavour == "affine:callout" {
        callout_paragraph(txn, blocks, &b)
            .map(|(_, p)| p)
            .unwrap_or_else(|| b.clone())
    } else {
        b.clone()
    };
    let deltas = ydoc::prop_deltas(txn, &text_block, "prop:text");
    let mut out = json!({
        "id": id,
        "flavour": flavour,
        "parentId": parent,
        "type": ydoc::get_str(txn, &b, "prop:type"),
        "text": deltas.as_ref().map(|d| ydoc::deltas_to_string(d)),
        "childIds": children(txn, &b),
    });
    if let Some(d) = deltas.filter(|d| d.iter().any(|x| x.attributes.is_some())) {
        out["deltas"] = json!(d);
    }
    for (key, name) in [
        ("prop:checked", "checked"),
        ("prop:language", "language"),
        ("prop:url", "url"),
        ("prop:sourceId", "sourceId"),
        ("prop:pageId", "pageId"),
        ("prop:latex", "latex"),
        ("prop:caption", "caption"),
        ("prop:xywh", "xywh"),
        ("prop:backgroundColorName", "color"),
        ("prop:icon.unicode", "icon"),
    ] {
        let v = ydoc::get_json(txn, &b, key);
        if !v.is_null() {
            out[name] = v;
        }
    }
    if (flavour == "affine:page" || flavour == "affine:database" || flavour == "affine:frame")
        && let Some(t) = ydoc::prop_deltas(txn, &b, "prop:title")
    {
        out["title"] = json!(ydoc::deltas_to_string(&t));
    }
    Some(out)
}

// ── structure ──────────────────────────────────────────────────────────────────

fn block_version(flavour: &str) -> i64 {
    match flavour {
        "affine:page" => 2,
        "affine:surface" => 5,
        _ => 1,
    }
}

/// Insert a bare block map with its `sys:*` fields.
pub fn new_block(txn: &mut TransactionMut, blocks: &MapRef, flavour: &str) -> (String, MapRef) {
    let id = ydoc::new_id();
    let b = blocks.insert(txn, id.as_str(), MapPrelim::default());
    ydoc::set_str(txn, &b, "sys:id", &id);
    ydoc::set_str(txn, &b, "sys:flavour", flavour);
    ydoc::set_any(txn, &b, "sys:version", Any::from(block_version(flavour)));
    ydoc::set_any(txn, &b, "sys:parent", Any::Null);
    ydoc::new_array(txn, &b, "sys:children");
    (id, b)
}

pub fn children_array(txn: &mut TransactionMut, block: &MapRef) -> ArrayRef {
    ydoc::ensure_array(txn, block, "sys:children")
}

/// Attach `child` under `parent` at `index` (append when `None` or out of range).
pub fn attach(txn: &mut TransactionMut, parent: &MapRef, child: &str, index: Option<usize>) {
    let arr = children_array(txn, parent);
    let len = arr.len(txn) as usize;
    let at = index.unwrap_or(len).min(len) as u32;
    arr.insert(txn, at, child);
}

/// Detach a block from every parent's children list.
pub fn detach(txn: &mut TransactionMut, blocks: &MapRef, id: &str) {
    let parents: Vec<MapRef> = blocks
        .iter(txn)
        .filter_map(|(_, v)| match v {
            Out::YMap(m) => Some(m),
            _ => None,
        })
        .collect();
    for p in parents {
        if let Some(arr) = ydoc::get_array(txn, &p, "sys:children") {
            ydoc::remove_str(txn, &arr, id);
        }
    }
}

/// Delete a block and its whole subtree. Returns the deleted ids.
pub fn delete_subtree(txn: &mut TransactionMut, blocks: &MapRef, id: &str) -> Vec<String> {
    detach(txn, blocks, id);
    remove_subtree(txn, blocks, id)
}

/// Delete every child subtree of `parent`, emptying its children list in one step.
/// Returns how many blocks were deleted.
pub fn delete_children(txn: &mut TransactionMut, blocks: &MapRef, parent: &MapRef) -> usize {
    let kids = children(txn, parent);
    if let Some(arr) = ydoc::get_array(txn, parent, "sys:children") {
        let len = arr.len(txn);
        arr.remove_range(txn, 0, len);
    }
    kids.iter()
        .map(|kid| remove_subtree(txn, blocks, kid).len())
        .sum()
}

/// Remove a subtree's block maps without touching any parent's children list.
fn remove_subtree(txn: &mut TransactionMut, blocks: &MapRef, id: &str) -> Vec<String> {
    let mut doomed = Vec::new();
    let mut stack = vec![id.to_owned()];
    while let Some(next) = stack.pop() {
        if let Some(b) = block(txn, blocks, &next) {
            stack.extend(children(txn, &b));
        }
        doomed.push(next);
    }
    for d in &doomed {
        blocks.remove(txn, d);
    }
    doomed
}

fn note_background(txn: &mut TransactionMut, b: &MapRef) {
    let bg = ydoc::new_map(txn, b, "prop:background");
    ydoc::set_str(txn, &bg, "light", "#ffffff");
    ydoc::set_str(txn, &bg, "dark", "#252525");
}

/// Highest canvas layer index among notes and surface children; new canvas items go above.
pub fn next_canvas_index<T: ReadTxn>(txn: &T, blocks: &MapRef) -> String {
    let surface_children: std::collections::HashSet<String> =
        find_by_flavour(txn, blocks, "affine:surface")
            .and_then(|s| block(txn, blocks, &s))
            .map(|s| children(txn, &s).into_iter().collect())
            .unwrap_or_default();
    let mut top: Option<String> = None;
    for (id, v) in blocks.iter(txn) {
        let Out::YMap(m) = v else { continue };
        if (flavour(txn, &m) == "affine:note" || surface_children.contains(id))
            && let Some(index) = ydoc::get_str(txn, &m, "prop:index")
            && top.as_ref().is_none_or(|t| &index > t)
        {
            top = Some(index);
        }
    }
    // Also count surface elements, which share the layer ordering.
    if let Some(elements) = crate::surface::elements_value_map(txn, blocks) {
        for (_, v) in elements.iter(txn) {
            if let Out::YMap(m) = v
                && let Some(index) = ydoc::get_str(txn, &m, "index")
                && top.as_ref().is_none_or(|t| &index > t)
            {
                top = Some(index);
            }
        }
    }
    order::key_between(top.as_deref(), None).unwrap_or_else(|_| "a0".to_owned())
}

/// The first note under the page, creating one (with an empty paragraph) if needed.
pub fn ensure_note(txn: &mut TransactionMut, blocks: &MapRef) -> Result<String> {
    let Some(page) = page_id(txn, blocks) else {
        fail!(DocMalformed, "document has no affine:page block");
    };
    let page_block = require_block(txn, blocks, &page)?;
    if let Some(note) = children(txn, &page_block)
        .into_iter()
        .find(|c| block(txn, blocks, c).is_some_and(|b| flavour(txn, &b) == "affine:note"))
    {
        return Ok(note);
    }
    let index = next_canvas_index(txn, blocks);
    let (note_id, note) = new_block(txn, blocks, "affine:note");
    ydoc::set_str(txn, &note, "prop:xywh", DEFAULT_NOTE_XYWH);
    ydoc::set_str(txn, &note, "prop:index", &index);
    ydoc::set_any(txn, &note, "prop:hidden", Any::Bool(false));
    ydoc::set_str(txn, &note, "prop:displayMode", "both");
    note_background(txn, &note);
    attach(txn, &page_block, &note_id, None);
    Ok(note_id)
}

pub fn ensure_surface(txn: &mut TransactionMut, blocks: &MapRef) -> Result<String> {
    if let Some(id) = find_by_flavour(txn, blocks, "affine:surface") {
        return Ok(id);
    }
    let Some(page) = page_id(txn, blocks) else {
        fail!(DocMalformed, "document has no affine:page block");
    };
    let page_block = require_block(txn, blocks, &page)?;
    let (id, surface) = new_block(txn, blocks, "affine:surface");
    let elements = ydoc::new_map(txn, &surface, "prop:elements");
    ydoc::set_str(txn, &elements, "type", "$blocksuite:internal:native$");
    ydoc::new_map(txn, &elements, "value");
    attach(txn, &page_block, &id, Some(0));
    Ok(id)
}

/// A fresh page doc: page (title) -> surface + note -> one paragraph.
pub fn new_page_doc(title: &str) -> (YDoc, String) {
    let doc = YDoc::new();
    let blocks = doc.blocks();
    let note_id;
    {
        let mut txn = doc.doc.transact_mut();
        let (page_id, page) = new_block(&mut txn, &blocks, "affine:page");
        ydoc::set_text(&mut txn, &page, "prop:title", &[Delta::plain(title)]);
        // The page block has no sys:parent key in editor-created docs.
        page.remove(&mut txn, "sys:parent");
        let _ = page_id;
        let (surface_id, surface) = new_block(&mut txn, &blocks, "affine:surface");
        let elements = ydoc::new_map(&mut txn, &surface, "prop:elements");
        ydoc::set_str(&mut txn, &elements, "type", "$blocksuite:internal:native$");
        ydoc::new_map(&mut txn, &elements, "value");
        attach(&mut txn, &page, &surface_id, None);

        let (nid, note) = new_block(&mut txn, &blocks, "affine:note");
        ydoc::set_str(&mut txn, &note, "prop:xywh", DEFAULT_NOTE_XYWH);
        ydoc::set_str(&mut txn, &note, "prop:index", "a0");
        ydoc::set_any(&mut txn, &note, "prop:hidden", Any::Bool(false));
        ydoc::set_str(&mut txn, &note, "prop:displayMode", "both");
        note_background(&mut txn, &note);
        attach(&mut txn, &page, &nid, None);
        note_id = nid;
    }
    (doc, note_id)
}

pub fn page_title(doc: &YDoc) -> String {
    let blocks = doc.blocks();
    let txn = doc.doc.transact();
    page_id(&txn, &blocks)
        .and_then(|p| block(&txn, &blocks, &p))
        .and_then(|p| ydoc::prop_deltas(&txn, &p, "prop:title"))
        .map(|d| ydoc::deltas_to_string(&d))
        .unwrap_or_default()
}

pub fn set_page_title(doc: &YDoc, title: &str) -> Result<()> {
    let blocks = doc.blocks();
    let mut txn = doc.doc.transact_mut();
    let Some(page) = page_id(&txn, &blocks) else {
        fail!(DocMalformed, "document has no affine:page block");
    };
    let page = require_block(&txn, &blocks, &page)?;
    match ydoc::get_text(&txn, &page, "prop:title") {
        Some(t) => ydoc::replace_text(&mut txn, &t, &[Delta::plain(title)]),
        None => {
            ydoc::set_text(&mut txn, &page, "prop:title", &[Delta::plain(title)]);
        }
    }
    Ok(())
}

// ── creating blocks ────────────────────────────────────────────────────────────

fn text_block(
    txn: &mut TransactionMut,
    blocks: &MapRef,
    flavour: &str,
    kind: &str,
    text: &RichText,
) -> (String, MapRef) {
    let (id, b) = new_block(txn, blocks, flavour);
    ydoc::set_str(txn, &b, "prop:type", kind);
    ydoc::set_text(txn, &b, "prop:text", &text.deltas());
    (id, b)
}

fn canvas_props(txn: &mut TransactionMut, b: &MapRef, index: &str, xywh: &str) {
    ydoc::set_str(txn, b, "prop:index", index);
    ydoc::set_str(txn, b, "prop:xywh", xywh);
    ydoc::set_any(txn, b, "prop:lockedBySelf", Any::Bool(false));
    ydoc::set_any(txn, b, "prop:rotate", Any::from(0i64));
}

fn opt_str(value: Option<&str>) -> Any {
    value.map_or(Any::Null, Any::from)
}

/// Create one block (and its children). Returns the ids created, root first. The block
/// is not attached; use [`insert`] to place it.
pub fn create(txn: &mut TransactionMut, blocks: &MapRef, spec: &BlockSpec) -> Result<Vec<String>> {
    // The index scan is O(blocks); only canvas-capable blocks need it.
    let index = if matches!(
        spec,
        BlockSpec::Bookmark { .. }
            | BlockSpec::Image { .. }
            | BlockSpec::Attachment { .. }
            | BlockSpec::Latex { .. }
            | BlockSpec::LinkedDoc { .. }
            | BlockSpec::SyncedDoc { .. }
            | BlockSpec::Embed { .. }
            | BlockSpec::EmbedHtml { .. }
    ) {
        next_canvas_index(txn, blocks)
    } else {
        String::new()
    };
    let mut created = Vec::new();
    match spec {
        BlockSpec::Paragraph { text } => {
            created.push(text_block(txn, blocks, "affine:paragraph", "text", text).0);
        }
        BlockSpec::Heading { level, text } => {
            if !(1..=6).contains(level) {
                fail!(InvalidArguments, "heading level must be 1-6, got {level}");
            }
            created.push(text_block(txn, blocks, "affine:paragraph", &format!("h{level}"), text).0);
        }
        BlockSpec::Quote { text } => {
            created.push(text_block(txn, blocks, "affine:paragraph", "quote", text).0);
        }
        BlockSpec::List {
            style,
            checked,
            text,
            children: kids,
        } => {
            let (id, b) = text_block(txn, blocks, "affine:list", style.as_str(), text);
            ydoc::set_any(
                txn,
                &b,
                "prop:checked",
                Any::Bool(*style == ListStyle::Todo && *checked),
            );
            created.push(id);
            for kid in kids {
                let ids = create(txn, blocks, kid)?;
                attach(txn, &b, &ids[0], None);
                created.extend(ids);
            }
        }
        BlockSpec::Code { language, text } => {
            let (id, b) = new_block(txn, blocks, "affine:code");
            ydoc::set_str(
                txn,
                &b,
                "prop:language",
                language.as_deref().unwrap_or("plain text"),
            );
            ydoc::set_text(txn, &b, "prop:text", &[Delta::plain(text.clone())]);
            created.push(id);
        }
        BlockSpec::Divider => created.push(new_block(txn, blocks, "affine:divider").0),
        BlockSpec::Callout { text, icon, color } => {
            let (id, b) = new_block(txn, blocks, "affine:callout");
            ydoc::set_str(txn, &b, "prop:icon.type", "emoji");
            ydoc::set_str(
                txn,
                &b,
                "prop:icon.unicode",
                icon.as_deref().unwrap_or("💡"),
            );
            ydoc::set_str(
                txn,
                &b,
                "prop:backgroundColorName",
                color.as_deref().unwrap_or("grey"),
            );
            let (pid, _) = text_block(txn, blocks, "affine:paragraph", "text", text);
            attach(txn, &b, &pid, None);
            created.push(id);
            created.push(pid);
        }
        BlockSpec::Table { rows } => {
            created.push(crate::database::create_table(txn, blocks, rows)?)
        }
        BlockSpec::Bookmark { url, caption } => {
            let (id, b) = new_block(txn, blocks, "affine:bookmark");
            ydoc::set_str(txn, &b, "prop:style", "horizontal");
            ydoc::set_str(txn, &b, "prop:url", url);
            ydoc::set_any(txn, &b, "prop:caption", opt_str(caption.as_deref()));
            for key in [
                "prop:description",
                "prop:icon",
                "prop:image",
                "prop:title",
                "prop:footnoteIdentifier",
            ] {
                ydoc::set_any(txn, &b, key, Any::Null);
            }
            canvas_props(txn, &b, &index, "[0,0,0,0]");
            created.push(id);
        }
        BlockSpec::Image {
            source_id,
            caption,
            width,
            height,
            size,
        } => {
            let (id, b) = new_block(txn, blocks, "affine:image");
            ydoc::set_str(txn, &b, "prop:caption", caption.as_deref().unwrap_or(""));
            ydoc::set_str(txn, &b, "prop:sourceId", source_id);
            ydoc::set_any(txn, &b, "prop:width", Any::from(width.unwrap_or(0.0)));
            ydoc::set_any(txn, &b, "prop:height", Any::from(height.unwrap_or(0.0)));
            ydoc::set_any(txn, &b, "prop:size", Any::from(size.unwrap_or(-1.0)));
            canvas_props(txn, &b, &index, "[0,0,0,0]");
            created.push(id);
        }
        BlockSpec::Attachment {
            source_id,
            name,
            size,
            mime,
            caption,
        } => {
            let (id, b) = new_block(txn, blocks, "affine:attachment");
            ydoc::set_str(txn, &b, "prop:name", name);
            ydoc::set_any(txn, &b, "prop:size", Any::from(*size));
            ydoc::set_str(txn, &b, "prop:type", mime);
            ydoc::set_str(txn, &b, "prop:sourceId", source_id);
            ydoc::set_any(txn, &b, "prop:caption", opt_str(caption.as_deref()));
            ydoc::set_any(txn, &b, "prop:embed", Any::Bool(false));
            ydoc::set_str(txn, &b, "prop:style", "horizontalThin");
            ydoc::set_any(txn, &b, "prop:footnoteIdentifier", Any::Null);
            canvas_props(txn, &b, &index, "[0,0,0,0]");
            created.push(id);
        }
        BlockSpec::Latex { latex } => {
            let (id, b) = new_block(txn, blocks, "affine:latex");
            canvas_props(txn, &b, &index, "[0,0,16,16]");
            ydoc::set_any(txn, &b, "prop:scale", Any::from(1i64));
            ydoc::set_str(txn, &b, "prop:latex", latex);
            created.push(id);
        }
        BlockSpec::LinkedDoc { doc_id } => {
            let (id, b) = new_block(txn, blocks, "affine:embed-linked-doc");
            canvas_props(txn, &b, &index, "[0,0,0,0]");
            ydoc::set_str(txn, &b, "prop:style", "horizontal");
            ydoc::set_any(txn, &b, "prop:caption", Any::Null);
            ydoc::set_str(txn, &b, "prop:pageId", doc_id);
            ydoc::set_any(txn, &b, "prop:footnoteIdentifier", Any::Null);
            created.push(id);
        }
        BlockSpec::SyncedDoc { doc_id } => {
            let (id, b) = new_block(txn, blocks, "affine:embed-synced-doc");
            canvas_props(txn, &b, &index, "[0,0,800,100]");
            ydoc::set_str(txn, &b, "prop:style", "syncedDoc");
            ydoc::set_str(txn, &b, "prop:pageId", doc_id);
            created.push(id);
        }
        BlockSpec::Embed { kind, url, caption } => {
            let (flavour, style) = match kind {
                EmbedKind::Youtube => ("affine:embed-youtube", "video"),
                EmbedKind::Github => ("affine:embed-github", "horizontal"),
                EmbedKind::Figma => ("affine:embed-figma", "figma"),
                EmbedKind::Loom => ("affine:embed-loom", "video"),
                EmbedKind::Iframe => ("affine:embed-iframe", ""),
            };
            let (id, b) = new_block(txn, blocks, flavour);
            canvas_props(txn, &b, &index, "[0,0,0,0]");
            if !style.is_empty() {
                ydoc::set_str(txn, &b, "prop:style", style);
            }
            ydoc::set_str(txn, &b, "prop:url", url);
            ydoc::set_any(txn, &b, "prop:caption", opt_str(caption.as_deref()));
            ydoc::set_any(txn, &b, "prop:title", Any::Null);
            ydoc::set_any(txn, &b, "prop:description", Any::Null);
            match kind {
                EmbedKind::Iframe => {
                    b.remove(txn, "prop:rotate");
                    ydoc::set_any(txn, &b, "prop:scale", Any::from(1i64));
                    ydoc::set_str(txn, &b, "prop:iframeUrl", url);
                }
                EmbedKind::Github => {
                    for key in ["prop:owner", "prop:repo", "prop:githubId"] {
                        ydoc::set_str(txn, &b, key, "");
                    }
                    ydoc::set_str(txn, &b, "prop:githubType", "issue");
                    for key in [
                        "prop:image",
                        "prop:status",
                        "prop:statusReason",
                        "prop:createdAt",
                        "prop:assignees",
                    ] {
                        ydoc::set_any(txn, &b, key, Any::Null);
                    }
                }
                EmbedKind::Youtube | EmbedKind::Loom => {
                    for key in ["prop:image", "prop:videoId"] {
                        ydoc::set_any(txn, &b, key, Any::Null);
                    }
                    if *kind == EmbedKind::Youtube {
                        for key in ["prop:creator", "prop:creatorUrl", "prop:creatorImage"] {
                            ydoc::set_any(txn, &b, key, Any::Null);
                        }
                    }
                }
                EmbedKind::Figma => {}
            }
            created.push(id);
        }
        BlockSpec::EmbedHtml { html } => {
            let (id, b) = new_block(txn, blocks, "affine:embed-html");
            canvas_props(txn, &b, &index, "[0,0,0,0]");
            ydoc::set_str(txn, &b, "prop:style", "html");
            ydoc::set_any(txn, &b, "prop:caption", Any::Null);
            ydoc::set_str(txn, &b, "prop:html", html);
            created.push(id);
        }
        BlockSpec::Database { title, kanban } => {
            created.push(crate::database::create_database(
                txn,
                blocks,
                title,
                crate::database::ViewMode::from_kanban(*kanban),
            ));
        }
    }
    Ok(created)
}

/// Where to put new blocks.
#[derive(Debug, Clone, Default)]
pub struct Placement {
    pub parent_id: Option<String>,
    pub after: Option<String>,
    pub before: Option<String>,
    pub index: Option<usize>,
}

/// Resolve `(parent, index)` for a placement; defaults to the end of the first note.
pub fn resolve_placement(
    txn: &mut TransactionMut,
    blocks: &MapRef,
    placement: &Placement,
) -> Result<(String, Option<usize>)> {
    if let Some(reference) = placement.after.as_ref().or(placement.before.as_ref()) {
        require_block(txn, blocks, reference)?;
        let Some(parent) = parent_of(txn, blocks, reference) else {
            fail!(InvalidPlacement, "block {reference} has no parent");
        };
        let siblings = children(txn, &require_block(txn, blocks, &parent)?);
        let pos = siblings
            .iter()
            .position(|c| c == reference)
            .unwrap_or(siblings.len());
        let index = if placement.after.is_some() {
            pos + 1
        } else {
            pos
        };
        return Ok((parent, Some(index)));
    }
    let parent = match &placement.parent_id {
        Some(p) => {
            require_block(txn, blocks, p)?;
            p.clone()
        }
        None => ensure_note(txn, blocks)?,
    };
    Ok((parent, placement.index))
}

/// Create blocks and attach them in order at `placement`. Returns all created ids.
pub fn insert(
    txn: &mut TransactionMut,
    blocks: &MapRef,
    specs: &[BlockSpec],
    placement: &Placement,
) -> Result<Vec<String>> {
    let (parent_id, mut index) = resolve_placement(txn, blocks, placement)?;
    let parent = require_block(txn, blocks, &parent_id)?;
    let parent_flavour = flavour(txn, &parent);
    if parent_flavour == "affine:page" || parent_flavour == "affine:surface" {
        return Err(CliError::new(
            ErrorCode::InvalidPlacement,
            format!("content blocks cannot be placed directly under {parent_flavour}"),
        )
        .guidance("Place them under a note (the default) or another content block.")
        .into());
    }
    let mut all = Vec::new();
    for spec in specs {
        let ids = create(txn, blocks, spec)?;
        attach(txn, &parent, &ids[0], index);
        if let Some(i) = index.as_mut() {
            *i += 1;
        }
        all.extend(ids);
    }
    Ok(all)
}

/// Move a block (with its subtree) to a new placement.
pub fn move_block(
    txn: &mut TransactionMut,
    blocks: &MapRef,
    id: &str,
    placement: &Placement,
) -> Result<(String, usize)> {
    require_block(txn, blocks, id)?;
    if placement.after.as_deref() == Some(id) || placement.before.as_deref() == Some(id) {
        fail!(
            InvalidPlacement,
            "a block cannot be placed relative to itself"
        );
    }
    // Refuse moving a block inside its own subtree.
    let mut cursor = placement.parent_id.clone().or_else(|| {
        placement
            .after
            .as_ref()
            .or(placement.before.as_ref())
            .and_then(|r| parent_of(txn, blocks, r))
    });
    while let Some(c) = cursor {
        if c == id {
            fail!(InvalidPlacement, "cannot move block {id} inside itself");
        }
        cursor = parent_of(txn, blocks, &c);
    }
    detach(txn, blocks, id);
    let (parent_id, index) = resolve_placement(txn, blocks, placement)?;
    let parent = require_block(txn, blocks, &parent_id)?;
    attach(txn, &parent, id, index);
    let position = children(txn, &parent)
        .iter()
        .position(|c| c == id)
        .unwrap_or(0);
    Ok((parent_id, position))
}

/// `prop:type` of a paragraph or list block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum BlockType {
    #[serde(alias = "paragraph")]
    #[value(alias = "paragraph")]
    Text,
    Quote,
    H1,
    H2,
    H3,
    H4,
    H5,
    H6,
    Bulleted,
    Numbered,
    Todo,
    Toggle,
}

impl BlockType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Quote => "quote",
            Self::H1 => "h1",
            Self::H2 => "h2",
            Self::H3 => "h3",
            Self::H4 => "h4",
            Self::H5 => "h5",
            Self::H6 => "h6",
            Self::Bulleted => "bulleted",
            Self::Numbered => "numbered",
            Self::Todo => "todo",
            Self::Toggle => "toggle",
        }
    }

    fn flavour(self) -> &'static str {
        match self {
            Self::Bulleted | Self::Numbered | Self::Todo | Self::Toggle => "affine:list",
            _ => "affine:paragraph",
        }
    }
}

/// Editable fields of an existing block.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BlockEdit {
    pub text: Option<RichText>,
    pub kind: Option<BlockType>,
    pub checked: Option<bool>,
    pub language: Option<String>,
    pub icon: Option<String>,
    pub color: Option<String>,
    pub url: Option<String>,
    pub caption: Option<String>,
    pub latex: Option<String>,
}

pub fn edit_block(
    txn: &mut TransactionMut,
    blocks: &MapRef,
    id: &str,
    edit: &BlockEdit,
) -> Result<Vec<&'static str>> {
    let b = require_block(txn, blocks, id)?;
    let flavour = flavour(txn, &b);
    let mut changed = Vec::new();
    if let Some(text) = &edit.text {
        let target = if flavour == "affine:callout" {
            callout_paragraph(txn, blocks, &b)
                .map(|(_, p)| p)
                .unwrap_or_else(|| b.clone())
        } else {
            b.clone()
        };
        match ydoc::get_text(txn, &target, "prop:text") {
            Some(t) => ydoc::replace_text(txn, &t, &text.deltas()),
            None if target.get(txn, "prop:text").is_some()
                || matches!(
                    flavour.as_str(),
                    "affine:paragraph" | "affine:list" | "affine:code" | "affine:callout"
                ) =>
            {
                ydoc::set_text(txn, &target, "prop:text", &text.deltas());
            }
            None => fail!(UnsupportedEdit, "{flavour} blocks have no editable text"),
        }
        changed.push("text");
    }
    if let Some(kind) = edit.kind {
        if kind.flavour() != flavour {
            fail!(
                UnsupportedEdit,
                "type {} is not valid for {flavour}",
                kind.as_str()
            );
        }
        ydoc::set_str(txn, &b, "prop:type", kind.as_str());
        changed.push("type");
    }
    let mut set = |key: &'static str,
                   name: &'static str,
                   value: Any,
                   allowed: &[&str],
                   txn: &mut TransactionMut|
     -> Result<()> {
        if !allowed.contains(&flavour.as_str()) {
            fail!(UnsupportedEdit, "{name} cannot be set on {flavour}");
        }
        ydoc::set_any(txn, &b, key, value);
        changed.push(name);
        Ok(())
    };
    if let Some(v) = edit.checked {
        set(
            "prop:checked",
            "checked",
            Any::Bool(v),
            &["affine:list"],
            txn,
        )?;
    }
    if let Some(v) = &edit.language {
        set(
            "prop:language",
            "language",
            Any::from(v.as_str()),
            &["affine:code"],
            txn,
        )?;
    }
    if let Some(v) = &edit.icon {
        set(
            "prop:icon.unicode",
            "icon",
            Any::from(v.as_str()),
            &["affine:callout"],
            txn,
        )?;
        ydoc::set_str(txn, &b, "prop:icon.type", "emoji");
    }
    if let Some(v) = &edit.color {
        set(
            "prop:backgroundColorName",
            "color",
            Any::from(v.as_str()),
            &["affine:callout"],
            txn,
        )?;
    }
    let url_blocks = [
        "affine:bookmark",
        "affine:embed-youtube",
        "affine:embed-github",
        "affine:embed-figma",
        "affine:embed-loom",
        "affine:embed-iframe",
    ];
    if let Some(v) = &edit.url {
        set("prop:url", "url", Any::from(v.as_str()), &url_blocks, txn)?;
    }
    if let Some(v) = &edit.caption {
        let mut allowed = url_blocks.to_vec();
        allowed.extend([
            "affine:image",
            "affine:attachment",
            "affine:code",
            "affine:embed-linked-doc",
        ]);
        set(
            "prop:caption",
            "caption",
            Any::from(v.as_str()),
            &allowed,
            txn,
        )?;
    }
    if let Some(v) = &edit.latex {
        set(
            "prop:latex",
            "latex",
            Any::from(v.as_str()),
            &["affine:latex"],
            txn,
        )?;
    }
    if changed.is_empty() {
        fail!(InvalidArguments, "no block fields to change were given");
    }
    Ok(changed)
}

/// Blocks whose text contains `query` (case-insensitive), optionally by flavour.
pub fn find<T: ReadTxn>(
    txn: &T,
    blocks: &MapRef,
    query: Option<&str>,
    flavour_filter: Option<&str>,
) -> Vec<Value> {
    let needle = query.map(str::to_lowercase);
    snapshot_all(txn, blocks)
        .into_iter()
        .filter(|s| {
            flavour_filter.is_none_or(|f| {
                let fl = s["flavour"].as_str().unwrap_or("");
                fl == f || fl.trim_start_matches("affine:") == f
            })
        })
        .filter(|s| match &needle {
            None => true,
            Some(n) => {
                s["text"]
                    .as_str()
                    .is_some_and(|t| t.to_lowercase().contains(n))
                    || s["title"]
                        .as_str()
                        .is_some_and(|t| t.to_lowercase().contains(n))
            }
        })
        .collect()
}

fn database_row_ids<T: ReadTxn>(txn: &T, blocks: &MapRef) -> std::collections::HashSet<String> {
    blocks
        .iter(txn)
        .filter_map(|(_, v)| match v {
            Out::YMap(m) if flavour(txn, &m) == "affine:database" => Some(children(txn, &m)),
            _ => None,
        })
        .flatten()
        .collect()
}

/// Docs this page links to as children: linked/synced embeds and inline references
/// (database row titles are cell values, not child links).
pub fn linked_doc_ids<T: ReadTxn>(txn: &T, blocks: &MapRef) -> Vec<String> {
    let rows = database_row_ids(txn, blocks);
    let mut out = Vec::new();
    for id in ordered_ids(txn, blocks) {
        let Some(b) = block(txn, blocks, &id) else {
            continue;
        };
        let fl = flavour(txn, &b);
        if (fl == "affine:embed-linked-doc" || fl == "affine:embed-synced-doc")
            && let Some(p) = ydoc::get_str(txn, &b, "prop:pageId").filter(|p| !p.is_empty())
        {
            out.push(p);
        }
        if rows.contains(&id) {
            continue;
        }
        for d in ydoc::prop_deltas(txn, &b, "prop:text").unwrap_or_default() {
            if let Some(page) = d
                .attr("reference")
                .filter(|r| r["type"] == "LinkedPage")
                .and_then(|r| r["pageId"].as_str())
            {
                out.push(page.to_owned());
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|id| seen.insert(id.clone()));
    out
}

/// Remove every embed and inline reference to `doc_id`. Returns how many were removed.
pub fn unlink_doc(txn: &mut TransactionMut, blocks: &MapRef, doc_id: &str) -> usize {
    let rows = database_row_ids(txn, blocks);
    let mut removed = 0;
    let embeds: Vec<String> = blocks
        .iter(txn)
        .filter_map(|(id, v)| match v {
            Out::YMap(m)
                if matches!(
                    flavour(txn, &m).as_str(),
                    "affine:embed-linked-doc" | "affine:embed-synced-doc"
                ) && ydoc::get_str(txn, &m, "prop:pageId").as_deref() == Some(doc_id) =>
            {
                Some(id.to_owned())
            }
            _ => None,
        })
        .collect();
    for id in embeds {
        delete_subtree(txn, blocks, &id);
        removed += 1;
    }
    let texts: Vec<(String, yrs::TextRef)> = blocks
        .iter(txn)
        .filter(|(id, _)| !rows.contains(*id))
        .filter_map(|(id, v)| match v {
            Out::YMap(m) => ydoc::get_text(txn, &m, "prop:text").map(|t| (id.to_owned(), t)),
            _ => None,
        })
        .collect();
    for (_, text) in texts {
        let deltas = ydoc::text_deltas(txn, &text);
        if !deltas
            .iter()
            .any(|d| d.attr("reference").is_some_and(|r| r["pageId"] == doc_id))
        {
            continue;
        }
        let kept: Vec<Delta> = deltas
            .into_iter()
            .filter_map(|mut d| {
                if d.attr("reference").is_some_and(|r| r["pageId"] == doc_id) {
                    removed += 1;
                    // The placeholder space goes; real text keeps its other formatting.
                    if d.insert.trim_matches([' ', '\u{200b}']).is_empty() {
                        return None;
                    }
                    if let Some(a) = d.attributes.as_mut() {
                        a.remove("reference");
                    }
                }
                Some(d)
            })
            .collect();
        ydoc::replace_text(txn, &text, &kept);
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Insert, read and clear must stay linear: 5000 blocks took ~15 s when each
    /// block rescanned the whole map.
    #[test]
    fn large_docs_scale_linearly() {
        let (doc, note) = new_page_doc("Big");
        let blocks = doc.blocks();
        let mut txn = doc.doc.transact_mut();
        let specs: Vec<BlockSpec> = (0..5000)
            .map(|i| BlockSpec::Paragraph {
                text: RichText::plain(format!("paragraph {i}")),
            })
            .collect();
        let start = std::time::Instant::now();
        let placement = Placement {
            parent_id: Some(note.clone()),
            ..Placement::default()
        };
        insert(&mut txn, &blocks, &specs, &placement).unwrap();
        assert_eq!(snapshot_all(&txn, &blocks).len(), 5000 + 3);
        let note_b = block(&txn, &blocks, &note).unwrap();
        assert_eq!(delete_children(&mut txn, &blocks, &note_b), 5000);
        assert!(children(&txn, &note_b).is_empty());
        let took = start.elapsed();
        assert!(took.as_secs() < 3, "5000-block round trip took {took:?}");
    }

    #[test]
    fn new_page_has_editor_shape() {
        let (doc, note) = new_page_doc("Hello");
        let blocks = doc.blocks();
        let txn = doc.doc.transact();
        let page = page_id(&txn, &blocks).unwrap();
        let kids = children(&txn, &block(&txn, &blocks, &page).unwrap());
        assert_eq!(kids.len(), 2);
        assert_eq!(
            flavour(&txn, &block(&txn, &blocks, &kids[0]).unwrap()),
            "affine:surface"
        );
        assert_eq!(kids[1], note);
        drop(txn);
        assert_eq!(page_title(&doc), "Hello");
    }

    #[test]
    fn inserts_moves_and_deletes() {
        let (doc, note) = new_page_doc("T");
        let blocks = doc.blocks();
        let mut txn = doc.doc.transact_mut();
        let specs = vec![
            BlockSpec::Heading {
                level: 2,
                text: RichText::plain("Title"),
            },
            BlockSpec::List {
                style: ListStyle::Todo,
                checked: true,
                text: RichText::plain("task"),
                children: vec![BlockSpec::Paragraph {
                    text: RichText::plain("nested"),
                }],
            },
            BlockSpec::Callout {
                text: RichText::plain("note"),
                icon: None,
                color: None,
            },
        ];
        let ids = insert(&mut txn, &blocks, &specs, &Placement::default()).unwrap();
        assert_eq!(ids.len(), 5);
        let note_block = block(&txn, &blocks, &note).unwrap();
        assert_eq!(
            children(&txn, &note_block),
            vec![ids[0].clone(), ids[1].clone(), ids[3].clone()]
        );
        assert_eq!(
            parent_of(&txn, &blocks, &ids[2]).as_deref(),
            Some(ids[1].as_str())
        );

        // Move the callout before the heading.
        move_block(
            &mut txn,
            &blocks,
            &ids[3],
            &Placement {
                before: Some(ids[0].clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(children(&txn, &note_block)[0], ids[3]);
        // Cannot move a block into its own subtree.
        assert!(
            move_block(
                &mut txn,
                &blocks,
                &ids[1],
                &Placement {
                    parent_id: Some(ids[2].clone()),
                    ..Default::default()
                }
            )
            .is_err()
        );

        // Edit text and type.
        edit_block(
            &mut txn,
            &blocks,
            &ids[0],
            &BlockEdit {
                text: Some(RichText::plain("New")),
                kind: Some(BlockType::H3),
                ..Default::default()
            },
        )
        .unwrap();
        let snap = snapshot(&txn, &blocks, &ids[0]).unwrap();
        assert_eq!(snap["text"], "New");
        assert_eq!(snap["type"], "h3");
        // Callout text edits go to its paragraph.
        edit_block(
            &mut txn,
            &blocks,
            &ids[3],
            &BlockEdit {
                text: Some(RichText::plain("x")),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(snapshot(&txn, &blocks, &ids[3]).unwrap()["text"], "x");

        let deleted = delete_subtree(&mut txn, &blocks, &ids[1]);
        assert_eq!(deleted.len(), 2);
        assert!(block(&txn, &blocks, &ids[2]).is_none());
        assert_eq!(find(&txn, &blocks, Some("NEW"), Some("paragraph")).len(), 1);
    }

    #[test]
    fn spec_json_shapes() {
        let spec: BlockSpec =
            serde_json::from_str(r#"{"type":"heading","level":2,"text":"Hi"}"#).unwrap();
        assert_eq!(
            spec,
            BlockSpec::Heading {
                level: 2,
                text: RichText::plain("Hi")
            }
        );
        let spec: BlockSpec =
            serde_json::from_str(r#"{"type":"embed","kind":"youtube","url":"https://y"}"#).unwrap();
        assert!(matches!(
            spec,
            BlockSpec::Embed {
                kind: EmbedKind::Youtube,
                ..
            }
        ));
    }
}
