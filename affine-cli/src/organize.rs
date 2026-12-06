//! Sidebar organisation: collections, folders and explorer icons.
//!
//! * Collections live in the workspace root doc: `setting.collections` is a Y.Array of
//!   plain objects `{ id, name, rules: { match, filters }, allowList: [docId] }`.
//! * Folders live in the `db$<workspace>$folders` table sub-doc: one top-level map per
//!   node `{ id, parentId, type: folder|doc|tag|collection, data, index }`. A folder's
//!   `data` is its name; a link's `data` is the target id. Deleted nodes keep only
//!   `id` plus `$$DELETED: true`.
//! * Explorer icons live in `db$<workspace>$explorerIcon`: maps keyed `doc:<id>` /
//!   `folder:<id>` holding `{ id, icon: { type: emoji, unicode } | { type: affine-icon,
//!   name, color? } }`.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use yrs::{Any, Array, Map, Out, Transact};

use crate::error::{CliError, ErrorCode};
use crate::fail;
use crate::meta;
use crate::sync::Session;
use crate::ydoc::{self, YDoc, order};

// ── collections ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Rules {
    #[serde(rename = "match", default = "default_match")]
    pub match_mode: String,
    #[serde(default)]
    pub filters: Vec<Filter>,
}

fn default_match() -> String {
    "all".to_owned()
}

/// `field` title | tag | docId; `operator` contains | equals | startsWith | in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Filter {
    pub field: String,
    pub operator: String,
    pub value: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Collection {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub rules: Rules,
    #[serde(default)]
    pub allow_list: Vec<String>,
}

fn read_collections(root: &YDoc) -> Vec<(u32, Collection)> {
    let setting = root.map("setting");
    let txn = root.doc.transact();
    let Some(arr) = ydoc::get_array(&txn, &setting, "collections") else {
        return Vec::new();
    };
    arr.iter(&txn)
        .enumerate()
        .filter_map(|(i, v)| {
            let mut json = ydoc::out_to_json(&txn, &v);
            if json["rules"].is_null() {
                json["rules"] = json!({ "match": "all", "filters": [] });
            }
            serde_json::from_value::<Collection>(json)
                .ok()
                .map(|c| (i as u32, c))
        })
        .collect()
}

pub fn list_collections(root: &YDoc) -> Vec<Collection> {
    let mut all: Vec<Collection> = read_collections(root).into_iter().map(|(_, c)| c).collect();
    all.sort_by_key(|a| a.name.to_lowercase());
    all
}

pub fn find_collection(root: &YDoc, key: &str) -> Result<(u32, Collection)> {
    let all = read_collections(root);
    if let Some(c) = all.iter().find(|(_, c)| c.id == key) {
        return Ok(c.clone());
    }
    let named: Vec<_> = all
        .iter()
        .filter(|(_, c)| c.name.eq_ignore_ascii_case(key))
        .collect();
    match named.as_slice() {
        [one] => Ok((*one).clone()),
        [] => fail!(CollectionNotFound, "no collection with id or name {key:?}"),
        _ => fail!(
            CollectionAmbiguous,
            "several collections are named {key:?}; use the id"
        ),
    }
}

fn write_collection(root: &YDoc, index: Option<u32>, c: &Collection) {
    let setting = root.map("setting");
    let mut txn = root.doc.transact_mut();
    let arr = ydoc::ensure_array(&mut txn, &setting, "collections");
    let value = ydoc::json_to_any(&serde_json::to_value(c).expect("Collection always serializes"));
    match index {
        Some(i) => {
            arr.remove(&mut txn, i);
            arr.insert(&mut txn, i, value);
        }
        None => {
            arr.push_back(&mut txn, value);
        }
    }
}

pub fn create_collection(root: &YDoc, name: &str, rules: Option<Rules>) -> Result<Collection> {
    if name.trim().is_empty() {
        fail!(InvalidArguments, "collection name must not be empty");
    }
    let mut c = Collection {
        id: ydoc::new_id(),
        name: name.trim().to_owned(),
        rules: rules.unwrap_or_else(|| Rules {
            match_mode: "all".into(),
            filters: vec![],
        }),
        allow_list: Vec::new(),
    };
    if !c.rules.filters.is_empty() {
        c.allow_list = matching_docs(root, &c.rules)?;
    }
    write_collection(root, None, &c);
    Ok(c)
}

pub fn update_collection(
    root: &YDoc,
    key: &str,
    name: Option<&str>,
    rules: Option<Rules>,
) -> Result<Collection> {
    let (i, mut c) = find_collection(root, key)?;
    if let Some(n) = name {
        n.trim().clone_into(&mut c.name);
    }
    if let Some(r) = rules {
        c.allow_list = matching_docs(root, &r)?;
        c.rules = r;
    }
    write_collection(root, Some(i), &c);
    Ok(c)
}

pub fn add_to_collection(root: &YDoc, key: &str, doc_id: &str) -> Result<(Collection, bool)> {
    set_collection_doc(root, key, doc_id, true)
}

pub fn remove_from_collection(root: &YDoc, key: &str, doc_id: &str) -> Result<(Collection, bool)> {
    set_collection_doc(root, key, doc_id, false)
}

fn set_collection_doc(
    root: &YDoc,
    key: &str,
    doc_id: &str,
    add: bool,
) -> Result<(Collection, bool)> {
    let (i, mut c) = find_collection(root, key)?;
    if add {
        meta::require_page(root, doc_id)?;
    }
    let present = c.allow_list.iter().any(|d| d == doc_id);
    let changed = if add && !present {
        c.allow_list.push(doc_id.to_owned());
        true
    } else if !add && present {
        c.allow_list.retain(|d| d != doc_id);
        true
    } else {
        false
    };
    if changed {
        write_collection(root, Some(i), &c);
    }
    Ok((c, changed))
}

pub fn delete_collection(root: &YDoc, key: &str) -> Result<Collection> {
    let (i, c) = find_collection(root, key)?;
    let setting = root.map("setting");
    let mut txn = root.doc.transact_mut();
    if let Some(arr) = ydoc::get_array(&txn, &setting, "collections") {
        arr.remove(&mut txn, i);
    }
    Ok(c)
}

fn validate_filter(f: &Filter) -> Result<()> {
    let ok = match f.field.as_str() {
        "title" => matches!(f.operator.as_str(), "contains" | "equals" | "startsWith"),
        "tag" => matches!(f.operator.as_str(), "contains" | "equals" | "in"),
        "docId" => f.operator == "in",
        _ => false,
    };
    if !ok {
        fail!(
            InvalidArguments,
            "unsupported collection rule {} {}",
            f.field,
            f.operator
        );
    }
    Ok(())
}

/// Live doc ids matching the rules (used to rebuild a collection's allow-list).
pub fn matching_docs(root: &YDoc, rules: &Rules) -> Result<Vec<String>> {
    if !matches!(rules.match_mode.as_str(), "all" | "any") {
        fail!(InvalidArguments, "rules.match must be all or any");
    }
    for f in &rules.filters {
        validate_filter(f)?;
    }
    let tags = meta::list_tags(root);
    let values = |v: &Value| -> Vec<String> {
        match v {
            Value::Array(a) => a
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_lowercase)
                .collect(),
            Value::String(s) => vec![s.to_lowercase()],
            _ => vec![],
        }
    };
    let pages = meta::list_pages(root);
    Ok(pages
        .into_iter()
        .filter(|p| !p.in_trash)
        .filter(|p| {
            let title = p.title.clone().unwrap_or_default().to_lowercase();
            let tag_names: Vec<String> = p
                .tags
                .iter()
                .map(|id| {
                    tags.iter()
                        .find(|t| &t.id == id)
                        .map(|t| t.value.to_lowercase())
                        .unwrap_or_else(|| id.to_lowercase())
                })
                .collect();
            let test = |f: &Filter| {
                let vs = values(&f.value);
                match (f.field.as_str(), f.operator.as_str()) {
                    ("title", "contains") => vs.iter().any(|v| title.contains(v)),
                    ("title", "equals") => vs.iter().any(|v| &title == v),
                    ("title", "startsWith") => vs.iter().any(|v| title.starts_with(v)),
                    ("tag", "contains") => {
                        vs.iter().any(|v| tag_names.iter().any(|t| t.contains(v)))
                    }
                    ("tag", "equals" | "in") => vs.iter().any(|v| tag_names.contains(v)),
                    ("docId", "in") => vs.contains(&p.id.to_lowercase()),
                    _ => false,
                }
            };
            if rules.filters.is_empty() {
                return false;
            }
            if rules.match_mode == "any" {
                rules.filters.iter().any(test)
            } else {
                rules.filters.iter().all(test)
            }
        })
        .map(|p| p.id)
        .collect())
}

// ── folders ────────────────────────────────────────────────────────────────────

/// What a folder-tree node is; `type` in AFFiNE's `folders` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    Folder,
    Doc,
    Tag,
    Collection,
}

impl NodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Folder => "folder",
            Self::Doc => "doc",
            Self::Tag => "tag",
            Self::Collection => "collection",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        [Self::Folder, Self::Doc, Self::Tag, Self::Collection]
            .into_iter()
            .find(|k| k.as_str() == s)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    pub id: String,
    pub parent_id: Option<String>,
    #[serde(rename = "type")]
    pub kind: NodeKind,
    pub data: String,
    pub index: String,
}

pub fn nodes(table: &YDoc) -> Vec<Node> {
    let names = table.root_names();
    let mut out = Vec::new();
    for name in names {
        let m = table.map(&name);
        let txn = table.doc.transact();
        if ydoc::get_bool(&txn, &m, "$$DELETED") == Some(true) || m.len(&txn) == 0 {
            continue;
        }
        let (Some(id), Some(kind), Some(data), Some(index)) = (
            ydoc::get_str(&txn, &m, "id"),
            ydoc::get_str(&txn, &m, "type"),
            ydoc::get_str(&txn, &m, "data"),
            ydoc::get_str(&txn, &m, "index"),
        ) else {
            continue;
        };
        let Some(kind) = NodeKind::parse(&kind) else {
            continue;
        };
        out.push(Node {
            id,
            parent_id: ydoc::get_str(&txn, &m, "parentId"),
            kind,
            data,
            index,
        });
    }
    out.sort_by(|a, b| a.index.cmp(&b.index).then(a.id.cmp(&b.id)));
    out
}

pub fn folder_tree(nodes: &[Node]) -> Value {
    fn build(nodes: &[Node], parent: Option<&str>) -> Vec<Value> {
        nodes
            .iter()
            .filter(|n| n.parent_id.as_deref() == parent)
            .map(|n| {
                let mut v = json!(n);
                if n.kind == NodeKind::Folder {
                    v["name"] = json!(n.data);
                    v["children"] = Value::Array(build(nodes, Some(&n.id)));
                }
                v
            })
            .collect()
    }
    Value::Array(build(nodes, None))
}

/// AFFiNE's sidebar ordering: a fractional key plus a random suffix so concurrent
/// inserts never collide.
fn organize_key(prev: Option<&str>, next: Option<&str>) -> Result<String> {
    const SUFFIX: usize = 32;
    let sub = |k: Option<&str>| {
        k.map(|k| {
            if k.len() <= SUFFIX + 1 {
                k.to_owned()
            } else {
                k[..k.len() - SUFFIX - 1].to_owned()
            }
        })
    };
    let (a, b) = (sub(prev), sub(next));
    let base = match (&a, &b) {
        (Some(x), Some(y)) if (x.starts_with(y.as_str()) || y.starts_with(x.as_str())) => {
            order::key_between(prev, next)?
        }
        _ => order::key_between(a.as_deref(), b.as_deref())?,
    };
    Ok(format!(
        "{base}0{}",
        ydoc::random_string(
            SUFFIX,
            b"123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
        )
    ))
}

fn last_index(nodes: &[Node], parent: Option<&str>) -> Option<String> {
    nodes
        .iter()
        .filter(|n| n.parent_id.as_deref() == parent)
        .map(|n| n.index.clone())
        .max()
}

fn require_folder(nodes: &[Node], id: &str) -> Result<Node> {
    match nodes.iter().find(|n| n.id == id) {
        Some(n) if n.kind == NodeKind::Folder => Ok(n.clone()),
        Some(_) => fail!(NotAFolder, "{id} is a link, not a folder"),
        None => fail!(FolderNotFound, "no folder {id}"),
    }
}

fn write_node(table: &YDoc, node: &Node) {
    let m = table.map(&node.id);
    let mut txn = table.doc.transact_mut();
    m.remove(&mut txn, "$$DELETED");
    ydoc::set_str(&mut txn, &m, "id", &node.id);
    match &node.parent_id {
        Some(p) => ydoc::set_str(&mut txn, &m, "parentId", p),
        None => ydoc::set_any(&mut txn, &m, "parentId", Any::Null),
    }
    ydoc::set_str(&mut txn, &m, "type", node.kind.as_str());
    ydoc::set_str(&mut txn, &m, "data", &node.data);
    ydoc::set_str(&mut txn, &m, "index", &node.index);
}

fn delete_node(table: &YDoc, id: &str) {
    let m = table.map(id);
    let mut txn = table.doc.transact_mut();
    let keys: Vec<String> = m
        .keys(&txn)
        .filter(|k| *k != "id")
        .map(str::to_owned)
        .collect();
    for k in keys {
        m.remove(&mut txn, &k);
    }
    ydoc::set_any(&mut txn, &m, "$$DELETED", Any::Bool(true));
}

pub async fn list_folders(session: &mut Session) -> Result<Vec<Node>> {
    Ok(nodes(&session.load_table("folders").await?))
}

pub async fn create_folder(
    session: &mut Session,
    name: &str,
    parent: Option<&str>,
) -> Result<Node> {
    if name.trim().is_empty() {
        fail!(InvalidArguments, "folder name must not be empty");
    }
    let (node, _) = session
        .update_table("folders", |t| {
            let all = nodes(t);
            if let Some(p) = parent {
                require_folder(&all, p)?;
            }
            let node = Node {
                id: ydoc::new_id(),
                parent_id: parent.map(str::to_owned),
                kind: NodeKind::Folder,
                data: name.trim().to_owned(),
                index: organize_key(last_index(&all, parent).as_deref(), None)?,
            };
            write_node(t, &node);
            Ok(node)
        })
        .await?;
    Ok(node)
}

/// Link a doc, tag or collection into a folder. Returns the new node id.
pub async fn add_link(
    session: &mut Session,
    folder: &str,
    kind: NodeKind,
    target: &str,
) -> Result<String> {
    if kind == NodeKind::Folder {
        fail!(InvalidArguments, "link type must be doc, tag or collection");
    }
    let root = session.load_root().await?;
    match kind {
        NodeKind::Doc => {
            meta::require_page(&root, target)?;
        }
        NodeKind::Tag => {
            meta::resolve_tag(&root, target)?;
        }
        NodeKind::Collection | NodeKind::Folder => {
            find_collection(&root, target)?;
        }
    }
    let (id, _) = session
        .update_table("folders", |t| {
            let all = nodes(t);
            require_folder(&all, folder)?;
            if let Some(existing) = all.iter().find(|n| {
                n.parent_id.as_deref() == Some(folder) && n.kind == kind && n.data == target
            }) {
                return Ok(existing.id.clone());
            }
            let node = Node {
                id: ydoc::new_id(),
                parent_id: Some(folder.to_owned()),
                kind,
                data: target.to_owned(),
                index: organize_key(last_index(&all, Some(folder)).as_deref(), None)?,
            };
            write_node(t, &node);
            Ok(node.id)
        })
        .await?;
    Ok(id)
}

pub async fn rename_folder(session: &mut Session, folder: &str, name: &str) -> Result<Node> {
    let (node, _) = session
        .update_table("folders", |t| {
            let mut node = require_folder(&nodes(t), folder)?;
            name.trim().clone_into(&mut node.data);
            write_node(t, &node);
            Ok(node)
        })
        .await?;
    Ok(node)
}

/// Move a folder or link under another folder (or to the top level).
pub async fn move_node(session: &mut Session, id: &str, parent: Option<&str>) -> Result<Node> {
    let (node, _) = session
        .update_table("folders", |t| {
            let all = nodes(t);
            let Some(mut node) = all.iter().find(|n| n.id == id).cloned() else {
                fail!(NodeNotFound, "no sidebar node {id}");
            };
            match parent {
                Some(p) => {
                    require_folder(&all, p)?;
                    let mut cur = Some(p.to_owned());
                    while let Some(c) = cur {
                        if c == id {
                            fail!(InvalidArguments, "cannot move a folder inside itself");
                        }
                        cur = all
                            .iter()
                            .find(|n| n.id == c)
                            .and_then(|n| n.parent_id.clone());
                    }
                }
                None if node.kind != NodeKind::Folder => {
                    return Err(CliError::new(
                        ErrorCode::InvalidArguments,
                        "only folders can sit at the top level",
                    )
                    .into());
                }
                None => {}
            }
            node.index = organize_key(last_index(&all, parent).as_deref(), None)?;
            node.parent_id = parent.map(str::to_owned);
            write_node(t, &node);
            Ok(node)
        })
        .await?;
    Ok(node)
}

/// Delete a node; folders take their whole subtree (targets themselves are untouched).
pub async fn delete_node_tree(session: &mut Session, id: &str) -> Result<Vec<String>> {
    let (gone, _) = session
        .update_table("folders", |t| {
            let all = nodes(t);
            if !all.iter().any(|n| n.id == id) {
                fail!(NodeNotFound, "no sidebar node {id}");
            }
            let mut gone = Vec::new();
            let mut stack = vec![id.to_owned()];
            while let Some(c) = stack.pop() {
                stack.extend(
                    all.iter()
                        .filter(|n| n.parent_id.as_deref() == Some(c.as_str()))
                        .map(|n| n.id.clone()),
                );
                gone.push(c);
            }
            for g in &gone {
                delete_node(t, g);
            }
            Ok(gone)
        })
        .await?;
    Ok(gone)
}

/// Create a folder structure in one go: `[{ "name": "...", "children": [...] }]`.
#[derive(Debug, Clone, Deserialize)]
pub struct Blueprint {
    pub name: String,
    #[serde(default)]
    pub children: Vec<Blueprint>,
}

pub async fn create_blueprint(
    session: &mut Session,
    folders: &[Blueprint],
    parent: Option<&str>,
) -> Result<Vec<Node>> {
    let (created, _) = session
        .update_table("folders", |t| {
            let mut created = Vec::new();
            let mut all = nodes(t);
            if let Some(p) = parent {
                require_folder(&all, p)?;
            }
            let mut stack: Vec<(Option<String>, &Blueprint)> = folders
                .iter()
                .rev()
                .map(|b| (parent.map(str::to_owned), b))
                .collect();
            while let Some((p, b)) = stack.pop() {
                if b.name.trim().is_empty() {
                    fail!(InvalidArguments, "folder names must not be empty");
                }
                let node = Node {
                    id: ydoc::new_id(),
                    parent_id: p.clone(),
                    kind: NodeKind::Folder,
                    data: b.name.trim().to_owned(),
                    index: organize_key(last_index(&all, p.as_deref()).as_deref(), None)?,
                };
                write_node(t, &node);
                all.push(node.clone());
                for c in b.children.iter().rev() {
                    stack.push((Some(node.id.clone()), c));
                }
                created.push(node);
            }
            Ok(created)
        })
        .await?;
    Ok(created)
}

// ── icons ──────────────────────────────────────────────────────────────────────

/// `emoji` (any non-ascii string) or `name[:color]` for an AFFiNE icon; `None` clears.
pub fn parse_icon(input: Option<&str>) -> Result<Option<Value>> {
    let Some(raw) = input.map(str::trim) else {
        return Ok(None);
    };
    if raw.is_empty() {
        fail!(
            InvalidArguments,
            "icon must not be empty; use --clear to remove it"
        );
    }
    if !raw.is_ascii() {
        return Ok(Some(json!({ "type": "emoji", "unicode": raw })));
    }
    let (name, color) = match raw.split_once(':') {
        Some((n, c)) => (n, Some(c)),
        None => (raw, None),
    };
    let mut v = json!({ "type": "affine-icon", "name": name });
    if let Some(c) = color {
        v["color"] = json!(c);
    }
    Ok(Some(v))
}

pub async fn set_icon(session: &mut Session, key: &str, icon: Option<Value>) -> Result<bool> {
    let (changed, _) = session
        .update_table("explorerIcon", |t| {
            let m = t.map(key);
            let mut txn = t.doc.transact_mut();
            ydoc::set_str(&mut txn, &m, "id", key);
            match &icon {
                Some(v) => ydoc::set_json(&mut txn, &m, "icon", v),
                None => {
                    m.remove(&mut txn, "icon");
                }
            }
            Ok(true)
        })
        .await?;
    Ok(changed)
}

pub async fn get_icon(session: &mut Session, key: &str) -> Result<Value> {
    let t = session.load_table("explorerIcon").await?;
    if !t.root_names().iter().any(|n| n == key) {
        return Ok(Value::Null);
    }
    let m = t.map(key);
    let txn = t.doc.transact();
    Ok(match m.get(&txn, "icon") {
        Some(v @ (Out::Any(_) | Out::YMap(_))) => ydoc::out_to_json(&txn, &v),
        _ => Value::Null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_rules_select_docs() {
        let root = YDoc::new();
        meta::add_page(&root, "d1", "Robot arm build");
        meta::add_page(&root, "d2", "Groceries");
        let (tag, _) = meta::create_tag(&root, "hardware", None).unwrap();
        meta::assign_tag(&root, "d2", &tag.id).unwrap();
        let rules: Rules = serde_json::from_value(json!({ "match": "any", "filters": [
            { "field": "title", "operator": "contains", "value": "robot" },
            { "field": "tag", "operator": "equals", "value": "Hardware" }
        ]}))
        .unwrap();
        let c = create_collection(&root, "Hardware", Some(rules)).unwrap();
        assert_eq!(c.allow_list, vec!["d1", "d2"]);
        let (c, changed) = set_collection_doc(&root, "hardware", "d1", false).unwrap();
        assert!(changed && c.allow_list == vec!["d2"]);
        assert_eq!(list_collections(&root).len(), 1);
        delete_collection(&root, &c.id).unwrap();
        assert!(list_collections(&root).is_empty());
        assert!(
            matching_docs(
                &root,
                &Rules {
                    match_mode: "all".into(),
                    filters: vec![Filter {
                        field: "body".into(),
                        operator: "contains".into(),
                        value: json!("x")
                    }]
                }
            )
            .is_err()
        );
    }

    #[test]
    fn folder_nodes_round_trip() {
        let t = YDoc::new();
        let f = Node {
            id: "f1".into(),
            parent_id: None,
            kind: NodeKind::Folder,
            data: "Work".into(),
            index: organize_key(None, None).unwrap(),
        };
        write_node(&t, &f);
        let l = Node {
            id: "l1".into(),
            parent_id: Some("f1".into()),
            kind: NodeKind::Doc,
            data: "doc1".into(),
            index: organize_key(None, None).unwrap(),
        };
        write_node(&t, &l);
        let loaded = YDoc::from_b64(&t.full_b64()).unwrap();
        let all = nodes(&loaded);
        assert_eq!(all.len(), 2);
        let tree = folder_tree(&all);
        assert_eq!(tree[0]["name"], "Work");
        assert_eq!(tree[0]["children"][0]["data"], "doc1");
        delete_node(&loaded, "l1");
        assert_eq!(nodes(&loaded).len(), 1);
    }

    #[test]
    fn organize_keys_sort_after() {
        let a = organize_key(None, None).unwrap();
        let b = organize_key(Some(&a), None).unwrap();
        assert!(b > a);
        assert_eq!(a.len(), 2 + 1 + 32);
    }

    #[test]
    fn icons_parse() {
        assert_eq!(parse_icon(Some("🧪")).unwrap().unwrap()["type"], "emoji");
        let v = parse_icon(Some("FlagPanel:red")).unwrap().unwrap();
        assert_eq!(v["name"], "FlagPanel");
        assert_eq!(v["color"], "red");
        assert!(parse_icon(None).unwrap().is_none());
    }
}
