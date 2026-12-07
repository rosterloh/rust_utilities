//! Document-level operations over the sync session: create, read, export, edit
//! content, hierarchy (linked docs), templates and deletion.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use serde_json::{Value, json};
use yrs::{
    Any, Array, ArrayPrelim, Map, MapPrelim, MapRef, Out, ReadTxn, Transact, TransactionMut,
};

use crate::blocks::{self, BlockSpec, Placement, RichText};
use crate::client::AffineClient;
use crate::error::{CliError, ErrorCode};
use crate::fail;
use crate::markdown;
use crate::meta;
use crate::sync::Session;
use crate::ydoc::{self, Delta, YDoc};

pub async fn current_user_id(client: &AffineClient) -> Result<String> {
    let data = client
        .graphql(
            "query CurrentDocumentCreator { currentUser { id } }",
            None,
            json!({}),
        )
        .await?;
    match data["currentUser"]["id"].as_str() {
        Some(id) if !id.is_empty() => Ok(id.to_owned()),
        _ => fail!(AuthRequired, "could not resolve the signed-in AFFiNE user"),
    }
}

/// Record the creator in the workspace `docProperties` table, as the editor does.
async fn set_creator(session: &mut Session, doc_id: &str, creator: &str) -> Result<()> {
    session
        .update_table("docProperties", |t| {
            let record = t.map(doc_id);
            let mut txn = t.doc.transact_mut();
            if ydoc::get_str(&txn, &record, "id").as_deref() != Some(doc_id) {
                ydoc::set_str(&mut txn, &record, "id", doc_id);
            }
            if ydoc::get_str(&txn, &record, "createdBy").is_none_or(|c| c.trim().is_empty()) {
                ydoc::set_str(&mut txn, &record, "createdBy", creator);
            }
            Ok(())
        })
        .await?;
    Ok(())
}

fn require_parse(md: &str, strict: bool) -> Result<markdown::ParseResult> {
    let parsed = markdown::parse(md);
    if strict && parsed.lossy {
        return Err(CliError::new(
            ErrorCode::MarkdownLossy,
            "the Markdown uses features AFFiNE blocks cannot hold",
        )
        .guidance(format!(
            "Rerun without --strict to accept: {}",
            parsed.warnings.join(" ")
        ))
        .into());
    }
    Ok(parsed)
}

#[derive(Debug, Default)]
pub struct NewDoc {
    pub title: String,
    pub markdown: Option<String>,
    pub specs: Vec<BlockSpec>,
    pub parent: Option<String>,
    pub folder: Option<String>,
    pub tags: Vec<String>,
    pub strict: bool,
}

pub async fn create(client: &AffineClient, session: &mut Session, input: NewDoc) -> Result<Value> {
    session.writable()?;
    let mut warnings = Vec::new();
    let mut specs = input.specs.clone();
    if let Some(md) = &input.markdown {
        let parsed = require_parse(md, input.strict)?;
        warnings.extend(parsed.warnings.clone());
        specs.extend(parsed.blocks);
    }
    if specs.is_empty() {
        // Mirror BlockSuite's default doc so the editor does not re-seed another note.
        specs.push(BlockSpec::Paragraph {
            text: RichText::default(),
        });
    }
    // Check targets before writing anything.
    let root = session.load_root().await?;
    if let Some(parent) = &input.parent {
        meta::require_page(&root, parent)?;
    }
    let creator = current_user_id(client).await?;

    let doc_id = ydoc::new_id();
    let (mut doc, _) = blocks::new_page_doc(&input.title);
    {
        let bm = doc.blocks();
        let mut txn = doc.doc.transact_mut();
        blocks::insert(&mut txn, &bm, &specs, &Placement::default())?;
    }
    session.create(&doc_id, &mut doc).await?;

    // Register the page; tags resolve (or are created) by name.
    let tags = input.tags.clone();
    let (tag_ids, _) = session
        .update_root(|root| {
            meta::add_page(root, &doc_id, &input.title);
            let mut ids = Vec::new();
            for t in &tags {
                let tag = match meta::resolve_tag(root, t) {
                    Ok(tag) => tag,
                    Err(_) => meta::create_tag(root, t, None)?.0,
                };
                meta::assign_tag(root, &doc_id, &tag.id)?;
                ids.push(tag.id);
            }
            Ok(ids)
        })
        .await
        .map_err(|e| {
            partial(
                &e,
                &doc_id,
                "the content was saved but the page could not be registered",
            )
        })?;
    set_creator(session, &doc_id, &creator).await.map_err(|e| {
        partial(
            &e,
            &doc_id,
            "the doc was created but its creator could not be recorded",
        )
    })?;

    let mut linked_to_parent = false;
    if let Some(parent) = &input.parent {
        match link_child(session, parent, &doc_id).await {
            Ok(()) => linked_to_parent = true,
            Err(e) => warnings.push(format!("created, but linking under {parent} failed: {e:#}")),
        }
    }
    let mut folder_node = None;
    if let Some(folder) = &input.folder {
        match crate::organize::add_link(session, folder, crate::organize::NodeKind::Doc, &doc_id)
            .await
        {
            Ok(node) => folder_node = Some(node),
            Err(e) => warnings.push(format!(
                "created, but adding to folder {folder} failed: {e:#}"
            )),
        }
    }
    Ok(json!({
        "status": "created",
        "workspaceId": session.workspace_id,
        "docId": doc_id,
        "title": input.title,
        "tagIds": tag_ids,
        "parentDocId": input.parent,
        "linkedToParent": linked_to_parent,
        "folderNodeId": folder_node,
        "warnings": warnings,
    }))
}

fn partial(err: &anyhow::Error, doc_id: &str, what: &str) -> anyhow::Error {
    CliError::new(ErrorCode::DocCreatePartial, format!("{what}: {err:#}"))
        .guidance(format!(
            "Document {doc_id} exists. Read it before retrying; do not create it again or you will get a duplicate."
        ))
        .into()
}

/// Append a linked-doc card for `child` at the end of `parent`.
pub async fn link_child(session: &mut Session, parent: &str, child: &str) -> Result<()> {
    session
        .update_page(parent, |doc| {
            let bm = doc.blocks();
            let mut txn = doc.doc.transact_mut();
            if blocks::linked_doc_ids(&txn, &bm)
                .iter()
                .any(|id| id == child)
            {
                return Ok(());
            }
            blocks::insert(
                &mut txn,
                &bm,
                &[BlockSpec::LinkedDoc {
                    doc_id: child.to_owned(),
                }],
                &Placement::default(),
            )?;
            Ok(())
        })
        .await?;
    Ok(())
}

pub fn titles(root: &YDoc) -> HashMap<String, String> {
    meta::list_pages(root)
        .into_iter()
        .map(|p| (p.id, p.title.unwrap_or_default()))
        .collect()
}

fn tag_names(root: &YDoc, ids: &[String]) -> Vec<String> {
    let tags = meta::list_tags(root);
    ids.iter()
        .map(|id| {
            tags.iter()
                .find(|t| &t.id == id)
                .map(|t| t.value.clone())
                .unwrap_or_else(|| id.clone())
        })
        .collect()
}

pub async fn read(session: &mut Session, doc_id: &str) -> Result<Value> {
    let root = session.load_root().await?;
    let page = meta::find_page(&root, doc_id);
    let doc = session.load_required(doc_id).await?;
    let bm = doc.blocks();
    let txn = doc.doc.transact();
    let blocks = blocks::snapshot_all(&txn, &bm);
    drop(txn);
    Ok(json!({
        "docId": doc_id,
        "title": blocks::page_title(&doc),
        "tags": page.as_ref().map(|p| tag_names(&root, &p.tags)).unwrap_or_default(),
        "inTrash": page.as_ref().map(|p| p.in_trash),
        "createDate": page.as_ref().and_then(|p| p.create_date),
        "updatedDate": page.as_ref().and_then(|p| p.updated_date),
        "registered": page.is_some(),
        "blocks": blocks,
    }))
}

pub async fn export(session: &mut Session, doc_id: &str, frontmatter: bool) -> Result<Value> {
    let root = session.load_root().await?;
    let doc = session.load_required(doc_id).await?;
    let titles = titles(&root);
    let bm = doc.blocks();
    let txn = doc.doc.transact();
    let rendered = markdown::render(&txn, &bm, &titles);
    drop(txn);
    let title = blocks::page_title(&doc);
    let tags = meta::find_page(&root, doc_id)
        .map(|p| tag_names(&root, &p.tags))
        .unwrap_or_default();
    let markdown = if frontmatter {
        format!(
            "{}{}",
            markdown::frontmatter(&title, &tags),
            rendered.markdown
        )
    } else {
        rendered.markdown
    };
    Ok(json!({
        "docId": doc_id,
        "title": title,
        "tags": tags,
        "markdown": markdown,
        "lossy": rendered.lossy,
        "warnings": rendered.warnings,
    }))
}

pub async fn fidelity(session: &mut Session, doc_id: &str) -> Result<Value> {
    let doc = session.load_required(doc_id).await?;
    let bm = doc.blocks();
    let txn = doc.doc.transact();
    let mut report = markdown::fidelity(&txn, &bm);
    report["docId"] = json!(doc_id);
    Ok(report)
}

/// Replace the main note's content with Markdown.
pub async fn replace_markdown(
    session: &mut Session,
    doc_id: &str,
    md: &str,
    strict: bool,
    allow_empty: bool,
) -> Result<Value> {
    let parsed = require_parse(md, strict)?;
    if parsed.blocks.is_empty() && !allow_empty {
        return Err(CliError::new(
            ErrorCode::MarkdownEmpty,
            "the Markdown produced no blocks; refusing to clear the document",
        )
        .guidance("Pass --allow-empty to clear it on purpose.")
        .into());
    }
    let ((removed, added), _) = session
        .update_page(doc_id, |doc| {
            let bm = doc.blocks();
            let mut txn = doc.doc.transact_mut();
            let note = blocks::ensure_note(&mut txn, &bm)?;
            let note_b = blocks::require_block(&txn, &bm, &note)?;
            let removed = blocks::delete_children(&mut txn, &bm, &note_b);
            let ids = blocks::insert(
                &mut txn,
                &bm,
                &parsed.blocks,
                &Placement {
                    parent_id: Some(note),
                    ..Default::default()
                },
            )?;
            Ok((removed, ids.len()))
        })
        .await?;
    Ok(json!({
        "status": "replaced", "docId": doc_id, "removedBlocks": removed, "addedBlocks": added,
        "lossy": parsed.lossy, "warnings": parsed.warnings,
    }))
}

/// Insert blocks (from Markdown and/or specs) at a placement.
pub async fn append(
    session: &mut Session,
    doc_id: &str,
    specs: Vec<BlockSpec>,
    placement: Placement,
    warnings: Vec<String>,
) -> Result<Value> {
    if specs.is_empty() {
        fail!(InvalidArguments, "nothing to insert");
    }
    let (ids, _) = session
        .update_page(doc_id, |doc| {
            let bm = doc.blocks();
            let mut txn = doc.doc.transact_mut();
            blocks::insert(&mut txn, &bm, &specs, &placement)
        })
        .await?;
    Ok(json!({ "status": "inserted", "docId": doc_id, "blockIds": ids, "warnings": warnings }))
}

/// Insert content after the section that starts at the heading titled `heading`
/// (i.e. before the next heading of the same or higher level).
pub async fn append_to_section(
    session: &mut Session,
    doc_id: &str,
    heading: &str,
    specs: Vec<BlockSpec>,
    create: bool,
) -> Result<Value> {
    let (ids, _) = session
        .update_page(doc_id, |doc| {
            let bm = doc.blocks();
            let mut txn = doc.doc.transact_mut();
            let note = blocks::ensure_note(&mut txn, &bm)?;
            let note_b = blocks::require_block(&txn, &bm, &note)?;
            let kids = blocks::children(&txn, &note_b);
            let level_of = |txn: &TransactionMut, id: &str| -> Option<u8> {
                let b = blocks::block(txn, &bm, id)?;
                if blocks::flavour(txn, &b) != "affine:paragraph" {
                    return None;
                }
                let t = ydoc::get_str(txn, &b, "prop:type")?;
                t.strip_prefix('h')?.parse().ok()
            };
            let wanted = heading.trim().to_lowercase();
            let start = kids.iter().position(|k| {
                level_of(&txn, k).is_some()
                    && blocks::snapshot(&txn, &bm, k).is_some_and(|s| {
                        s["text"]
                            .as_str()
                            .is_some_and(|t| t.trim().to_lowercase() == wanted)
                    })
            });
            let (index, mut all) = match start {
                Some(i) => {
                    let level = level_of(&txn, &kids[i]).unwrap_or(1);
                    let end = kids[i + 1..]
                        .iter()
                        .position(|k| level_of(&txn, k).is_some_and(|l| l <= level))
                        .map(|p| i + 1 + p)
                        .unwrap_or(kids.len());
                    (end, Vec::new())
                }
                None if create => {
                    let h = blocks::insert(
                        &mut txn,
                        &bm,
                        &[BlockSpec::Heading {
                            level: 2,
                            text: RichText::plain(heading),
                        }],
                        &Placement {
                            parent_id: Some(note.clone()),
                            ..Default::default()
                        },
                    )?;
                    (kids.len() + 1, h)
                }
                None => fail!(SectionNotFound, "no heading titled {heading:?}"),
            };
            all.extend(blocks::insert(
                &mut txn,
                &bm,
                &specs,
                &Placement {
                    parent_id: Some(note),
                    index: Some(index),
                    ..Default::default()
                },
            )?);
            Ok(all)
        })
        .await?;
    Ok(json!({ "status": "inserted", "docId": doc_id, "section": heading, "blockIds": ids }))
}

pub async fn set_title(session: &mut Session, doc_id: &str, title: &str) -> Result<Value> {
    session
        .update_page(doc_id, |doc| blocks::set_page_title(doc, title))
        .await?;
    session
        .update_root(|root| meta::set_page_title(root, doc_id, title))
        .await?;
    Ok(json!({ "status": "renamed", "docId": doc_id, "title": title }))
}

// ── hierarchy ──────────────────────────────────────────────────────────────────

pub struct Graph {
    pub pages: Vec<meta::PageEntry>,
    pub links: BTreeMap<String, Vec<String>>,
    pub unreadable: Vec<String>,
}

/// Load every live page and the docs each one links to.
pub async fn graph(session: &mut Session, include_trash: bool) -> Result<Graph> {
    let root = session.load_root().await?;
    let pages: Vec<_> = meta::list_pages(&root)
        .into_iter()
        .filter(|p| include_trash || !p.in_trash)
        .collect();
    session
        .join(&pages.iter().map(|p| p.id.clone()).collect::<Vec<_>>())
        .await?;
    let mut links = BTreeMap::new();
    let mut unreadable = Vec::new();
    for p in &pages {
        match session.load(&p.id).await {
            Ok(Some(doc)) => {
                let bm = doc.blocks();
                let txn = doc.doc.transact();
                links.insert(p.id.clone(), blocks::linked_doc_ids(&txn, &bm));
            }
            Ok(None) | Err(_) => unreadable.push(p.id.clone()),
        }
    }
    Ok(Graph {
        pages,
        links,
        unreadable,
    })
}

impl Graph {
    fn live(&self) -> HashSet<&str> {
        self.pages.iter().map(|p| p.id.as_str()).collect()
    }

    pub fn children(&self, id: &str) -> Vec<String> {
        let live = self.live();
        self.links
            .get(id)
            .into_iter()
            .flatten()
            .filter(|c| live.contains(c.as_str()) && c.as_str() != id)
            .cloned()
            .collect()
    }

    pub fn parents(&self, id: &str) -> Vec<String> {
        self.links
            .iter()
            .filter(|(p, kids)| p.as_str() != id && kids.iter().any(|k| k == id))
            .map(|(p, _)| p.clone())
            .collect()
    }

    fn title(&self, id: &str) -> Option<String> {
        self.pages
            .iter()
            .find(|p| p.id == id)
            .and_then(|p| p.title.clone())
    }

    /// Pages no other live page links to.
    pub fn roots(&self) -> Vec<String> {
        let linked: HashSet<String> = self
            .pages
            .iter()
            .flat_map(|p| self.children(&p.id))
            .collect();
        self.pages
            .iter()
            .filter(|p| !linked.contains(&p.id))
            .map(|p| p.id.clone())
            .collect()
    }

    pub fn tree(&self, max_depth: usize) -> Value {
        fn node(g: &Graph, id: &str, depth: usize, max: usize, path: &mut Vec<String>) -> Value {
            let mut out = json!({ "docId": id, "title": g.title(id) });
            if path.iter().any(|p| p == id) {
                out["cycle"] = json!(true);
                return out;
            }
            let kids = g.children(id);
            if depth >= max {
                out["childCount"] = json!(kids.len());
                return out;
            }
            path.push(id.to_owned());
            out["children"] = Value::Array(
                kids.iter()
                    .map(|k| node(g, k, depth + 1, max, path))
                    .collect(),
            );
            path.pop();
            out
        }
        let roots = self.roots();
        let mut path = Vec::new();
        json!({
            "roots": roots.iter().map(|r| node(self, r, 0, max_depth, &mut path)).collect::<Vec<_>>(),
            "unreadable": self.unreadable,
        })
    }
}

/// Move a doc under a new parent (or to the root), unlinking it from old parents.
pub async fn move_doc(
    session: &mut Session,
    doc_id: &str,
    new_parent: Option<&str>,
) -> Result<Value> {
    if new_parent == Some(doc_id) {
        fail!(InvalidArguments, "a document cannot be its own parent");
    }
    let g = graph(session, false).await?;
    if !g.pages.iter().any(|p| p.id == doc_id) {
        fail!(
            DocNotFound,
            "document {doc_id} is not a live page in this workspace"
        );
    }
    if let Some(p) = new_parent {
        if !g.pages.iter().any(|x| x.id == p) {
            fail!(
                DocNotFound,
                "parent document {p} is not a live page in this workspace"
            );
        }
        // Refuse cycles: the new parent must not be a descendant of the doc.
        let mut stack = vec![doc_id.to_owned()];
        let mut seen = HashSet::new();
        while let Some(c) = stack.pop() {
            if c == p {
                fail!(
                    InvalidArguments,
                    "{p} is inside {doc_id}'s subtree; moving there would create a cycle"
                );
            }
            if seen.insert(c.clone()) {
                stack.extend(g.children(&c));
            }
        }
    }
    let old = g.parents(doc_id);
    let mut unlinked = Vec::new();
    for parent in &old {
        if Some(parent.as_str()) == new_parent {
            continue;
        }
        let (n, _) = session
            .update_page(parent, |doc| {
                let bm = doc.blocks();
                let mut txn = doc.doc.transact_mut();
                Ok(blocks::unlink_doc(&mut txn, &bm, doc_id))
            })
            .await?;
        if n > 0 {
            unlinked.push(parent.clone());
        }
    }
    if let Some(p) = new_parent {
        link_child(session, p, doc_id).await?;
    }
    Ok(
        json!({ "status": "moved", "docId": doc_id, "previousParents": old, "unlinkedFrom": unlinked, "parentDocId": new_parent }),
    )
}

/// Permanently delete a doc: unlink it from parents, drop its registry entry, ask the server to delete content.
pub async fn delete(session: &mut Session, doc_id: &str) -> Result<Value> {
    session.writable()?;
    if doc_id == session.workspace_id {
        fail!(
            InvalidArguments,
            "the workspace root document cannot be deleted; delete the workspace instead"
        );
    }
    let g = graph(session, true).await?;
    let mut unlinked = Vec::new();
    for parent in g.parents(doc_id) {
        session
            .update_page(&parent, |doc| {
                let bm = doc.blocks();
                let mut txn = doc.doc.transact_mut();
                Ok(blocks::unlink_doc(&mut txn, &bm, doc_id))
            })
            .await?;
        unlinked.push(parent);
    }
    let (registered, _) = session
        .update_root(|root| Ok(meta::remove_page(root, doc_id)))
        .await?;
    let server = session.delete_doc(doc_id).await?;
    Ok(delete_report(doc_id, registered, unlinked, server))
}

fn delete_report(doc_id: &str, registered: bool, unlinked: Vec<String>, server: Value) -> Value {
    let retained = server["verifiedAbsent"] != true;
    let mut out = json!({ "status": "deleted", "docId": doc_id, "metadataRemoved": registered, "unlinkedFrom": unlinked, "contentRetained": retained, "content": server });
    if retained {
        out["warnings"] = json!([
            "the doc is gone from the workspace but the server kept its content: AFFiNE (0.27.x) acknowledges a delete without erasing it, and workspace members with the doc id can still load it"
        ]);
    }
    out
}

// ── templates ──────────────────────────────────────────────────────────────────

fn substitute(s: &str, vars: &HashMap<String, String>) -> String {
    let mut out = s.to_owned();
    for (k, v) in vars {
        out = out.replace(&format!("{{{{{k}}}}}"), v);
    }
    out
}

/// Copy one Yjs value into `parent[key]`, remapping block ids and substituting `{{vars}}`.
fn copy_value(
    src: &impl ReadTxn,
    value: &Out,
    dst: &mut TransactionMut,
    parent: &MapRef,
    key: &str,
    ids: &HashMap<String, String>,
    vars: &HashMap<String, String>,
) {
    match value {
        Out::Any(Any::String(s)) => {
            let s = ids
                .get(s.as_ref())
                .cloned()
                .unwrap_or_else(|| substitute(s, vars));
            ydoc::set_str(dst, parent, key, &s);
        }
        Out::Any(a) => ydoc::set_any(dst, parent, key, a.clone()),
        Out::YText(t) => {
            let deltas: Vec<Delta> = ydoc::text_deltas(src, t)
                .into_iter()
                .map(|mut d| {
                    d.insert = substitute(&d.insert, vars);
                    d
                })
                .collect();
            ydoc::set_text(dst, parent, key, &deltas);
        }
        Out::YMap(m) => {
            let target = parent.insert(dst, key, MapPrelim::default());
            for (k, v) in m.iter(src) {
                // Database cells are keyed by row block id.
                let k = ids.get(k).map(String::as_str).unwrap_or(k);
                copy_value(src, &v, dst, &target, k, ids, vars);
            }
        }
        Out::YArray(a) => {
            let target = parent.insert(dst, key, ArrayPrelim::default());
            for v in a.iter(src) {
                match v {
                    Out::Any(Any::String(s)) => {
                        let s = ids
                            .get(s.as_ref())
                            .cloned()
                            .unwrap_or_else(|| s.to_string());
                        target.push_back(dst, s);
                    }
                    Out::Any(a) => {
                        target.push_back(dst, a);
                    }
                    Out::YMap(m) => {
                        let tm = target.push_back(dst, MapPrelim::default());
                        for (k, v) in m.iter(src) {
                            copy_value(src, &v, dst, &tm, k, ids, vars);
                        }
                    }
                    other => {
                        let json = ydoc::out_to_json(src, &other);
                        target.push_back(dst, ydoc::json_to_any(&json));
                    }
                }
            }
        }
        _ => {}
    }
}

/// `{{variables}}` used in a template doc's text.
pub fn template_variables(doc: &YDoc) -> Vec<String> {
    let bm = doc.blocks();
    let txn = doc.doc.transact();
    let mut vars = Vec::new();
    for id in blocks::ordered_ids(&txn, &bm) {
        let Some(b) = blocks::block(&txn, &bm, &id) else {
            continue;
        };
        for key in ["prop:text", "prop:title"] {
            let text = ydoc::prop_deltas(&txn, &b, key)
                .map(|d| ydoc::deltas_to_string(&d))
                .unwrap_or_default();
            let mut rest = text.as_str();
            while let Some(start) = rest.find("{{") {
                let Some(end) = rest[start..].find("}}") else {
                    break;
                };
                let name = rest[start + 2..start + end].trim().to_owned();
                if !name.is_empty() && !vars.contains(&name) {
                    vars.push(name);
                }
                rest = &rest[start + end + 2..];
            }
        }
    }
    vars
}

pub async fn inspect_template(session: &mut Session, doc_id: &str) -> Result<Value> {
    let doc = session.load_required(doc_id).await?;
    let bm = doc.blocks();
    let txn = doc.doc.transact();
    let mut flavours: BTreeMap<String, usize> = BTreeMap::new();
    for id in blocks::ordered_ids(&txn, &bm) {
        if let Some(b) = blocks::block(&txn, &bm, &id) {
            *flavours.entry(blocks::flavour(&txn, &b)).or_default() += 1;
        }
    }
    drop(txn);
    Ok(
        json!({ "docId": doc_id, "title": blocks::page_title(&doc), "variables": template_variables(&doc), "blockCounts": flavours }),
    )
}

/// Create a new doc as a copy of `template`, filling `{{vars}}`.
pub async fn instantiate(
    client: &AffineClient,
    session: &mut Session,
    template: &str,
    title: Option<&str>,
    vars: HashMap<String, String>,
    parent: Option<&str>,
) -> Result<Value> {
    session.writable()?;
    let src = session.load_required(template).await?;
    let missing: Vec<String> = template_variables(&src)
        .into_iter()
        .filter(|v| !vars.contains_key(v))
        .collect();
    let creator = current_user_id(client).await?;
    let bm_src = src.blocks();
    let new_doc = YDoc::new();
    let title = {
        let src_title = blocks::page_title(&src);
        title
            .map(str::to_owned)
            .unwrap_or_else(|| substitute(&src_title, &vars))
    };
    {
        let src_txn = src.doc.transact();
        let id_map: HashMap<String, String> = bm_src
            .keys(&src_txn)
            .map(|k| (k.to_owned(), ydoc::new_id()))
            .collect();
        let bm = new_doc.blocks();
        let mut txn = new_doc.doc.transact_mut();
        for (old_id, v) in bm_src.iter(&src_txn) {
            copy_value(&src_txn, &v, &mut txn, &bm, &id_map[old_id], &id_map, &vars);
        }
    }
    blocks::set_page_title(&new_doc, &title)?;
    let mut new_doc = YDoc::from_b64(&new_doc.full_b64())?;
    let doc_id = ydoc::new_id();
    session.create(&doc_id, &mut new_doc).await?;
    session
        .update_root(|root| {
            meta::add_page(root, &doc_id, &title);
            Ok(())
        })
        .await
        .map_err(|e| {
            partial(
                &e,
                &doc_id,
                "the content was saved but the page could not be registered",
            )
        })?;
    set_creator(session, &doc_id, &creator).await?;
    let mut warnings = Vec::new();
    if !missing.is_empty() {
        warnings.push(format!(
            "unfilled template variables: {}",
            missing.join(", ")
        ));
    }
    if let Some(p) = parent
        && let Err(e) = link_child(session, p, &doc_id).await
    {
        warnings.push(format!("created, but linking under {p} failed: {e:#}"));
    }
    Ok(
        json!({ "status": "created", "docId": doc_id, "title": title, "templateDocId": template, "warnings": warnings }),
    )
}

/// Starter Markdown for structured page kinds.
pub fn page_kind_markdown(kind: &str) -> Result<&'static str> {
    Ok(match kind {
        "meeting-notes" => "## Attendees\n\n## Agenda\n\n## Notes\n\n## Action Items\n\n- [ ] \n",
        "project-hub" => "## Overview\n\n## Milestones\n\n## Risks\n\n## References\n",
        "spec" => "## Context\n\n## Goals\n\n## Non-Goals\n\n## Proposal\n\n## Open Questions\n",
        "wiki" => "## Summary\n\n## Details\n\n## Related Resources\n",
        other => fail!(
            InvalidArguments,
            "unknown page kind {other}; use meeting-notes, project-hub, spec or wiki"
        ),
    })
}

/// Search block text across live docs (client-side; complements the server's
/// title/content index when it is stale or disabled).
pub async fn grep(session: &mut Session, query: &str, limit: usize) -> Result<Value> {
    let root = session.load_root().await?;
    let pages: Vec<_> = meta::list_pages(&root)
        .into_iter()
        .filter(|p| !p.in_trash)
        .collect();
    session
        .join(&pages.iter().map(|p| p.id.clone()).collect::<Vec<_>>())
        .await?;
    let mut hits = Vec::new();
    'outer: for p in &pages {
        let Ok(Some(doc)) = session.load(&p.id).await else {
            continue;
        };
        let bm = doc.blocks();
        let txn = doc.doc.transact();
        for hit in blocks::find(&txn, &bm, Some(query), None) {
            hits.push(json!({ "docId": p.id, "title": p.title, "blockId": hit["id"], "flavour": hit["flavour"], "text": hit["text"] }));
            if hits.len() >= limit {
                break 'outer;
            }
        }
    }
    Ok(json!({ "query": query, "hits": hits }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_report_flags_retained_content() {
        let kept = delete_report(
            "d",
            true,
            vec![],
            json!({ "acknowledged": true, "verifiedAbsent": false }),
        );
        assert_eq!(kept["contentRetained"], true);
        assert!(
            kept["warnings"][0]
                .as_str()
                .unwrap()
                .contains("kept its content")
        );
        let gone = delete_report(
            "d",
            true,
            vec![],
            json!({ "acknowledged": true, "verifiedAbsent": true }),
        );
        assert_eq!(gone["contentRetained"], false);
        assert!(gone.get("warnings").is_none());
    }

    #[test]
    fn finds_template_variables() {
        let (doc, _) = blocks::new_page_doc("Meeting {{date}}");
        {
            let bm = doc.blocks();
            let mut txn = doc.doc.transact_mut();
            blocks::insert(
                &mut txn,
                &bm,
                &markdown::parse("Hello {{ name }} and {{date}}\n").blocks,
                &Placement::default(),
            )
            .unwrap();
        }
        assert_eq!(template_variables(&doc), vec!["date", "name"]);
    }

    #[test]
    fn substitutes() {
        let vars = HashMap::from([("a".to_owned(), "1".to_owned())]);
        assert_eq!(substitute("x {{a}} {{b}}", &vars), "x 1 {{b}}");
    }

    #[test]
    fn graph_roots_and_cycles() {
        let page = |id: &str| meta::PageEntry {
            id: id.into(),
            title: Some(id.into()),
            create_date: None,
            updated_date: None,
            tags: vec![],
            in_trash: false,
            trash_date: None,
        };
        let g = Graph {
            pages: vec![page("a"), page("b"), page("c"), page("d")],
            links: BTreeMap::from([
                ("a".to_owned(), vec!["b".to_owned(), "gone".to_owned()]),
                ("b".to_owned(), vec!["c".to_owned()]),
                ("c".to_owned(), vec!["b".to_owned()]),
            ]),
            unreadable: vec![],
        };
        assert_eq!(g.roots(), vec!["a", "d"]);
        assert_eq!(g.parents("b"), vec!["a", "c"]);
        let tree = g.tree(10);
        assert_eq!(
            tree["roots"][0]["children"][0]["children"][0]["children"][0]["cycle"],
            true
        );
    }
}
