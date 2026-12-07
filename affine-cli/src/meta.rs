//! Workspace root document: page registry (`meta.pages`) and tags
//! (`meta.properties.tags.options`).
//!
//! ```text
//! meta.pages = Y.Array<Y.Map { id, title, createDate, updatedDate, tags: Y.Array<tagId>,
//!                               trash?, trashDate? }>
//! meta.properties.tags.options = Y.Array<Y.Map { id, value, color, createDate, updateDate }>
//! ```

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use yrs::{Any, Array, ArrayRef, Map, MapPrelim, MapRef, Out, ReadTxn, Transact, TransactionMut};

use crate::error::{CliError, ErrorCode};
use crate::fail;
use crate::ydoc::{self, YDoc};

const TAG_COLORS: &[&str] = &[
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageEntry {
    pub id: String,
    pub title: Option<String>,
    pub create_date: Option<i64>,
    pub updated_date: Option<i64>,
    pub tags: Vec<String>,
    pub in_trash: bool,
    pub trash_date: Option<i64>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TagOption {
    pub id: String,
    pub value: String,
    pub color: String,
    pub create_date: Option<i64>,
    pub update_date: Option<i64>,
}

fn ms(value: Option<f64>) -> Option<i64> {
    value.map(|v| v.round() as i64)
}

fn pages_array<T: ReadTxn>(txn: &T, meta: &MapRef) -> Option<ArrayRef> {
    ydoc::get_array(txn, meta, "pages")
}

fn page_maps<T: ReadTxn>(txn: &T, meta: &MapRef) -> Vec<(u32, MapRef)> {
    let Some(pages) = pages_array(txn, meta) else {
        return Vec::new();
    };
    pages
        .iter(txn)
        .enumerate()
        .filter_map(|(i, v)| match v {
            Out::YMap(m) => Some((i as u32, m)),
            _ => None,
        })
        .collect()
}

fn page_is_trashed<T: ReadTxn>(txn: &T, page: &MapRef) -> bool {
    ydoc::get_bool(txn, page, "inTrash")
        .or_else(|| ydoc::get_bool(txn, page, "trash"))
        .unwrap_or_else(|| ydoc::get_f64(txn, page, "trashDate").is_some_and(|d| d > 0.0))
}

fn read_page<T: ReadTxn>(txn: &T, page: &MapRef) -> Option<PageEntry> {
    let id = ydoc::get_str(txn, page, "id")?;
    Some(PageEntry {
        id,
        title: ydoc::get_str(txn, page, "title"),
        create_date: ms(ydoc::get_f64(txn, page, "createDate")),
        updated_date: ms(ydoc::get_f64(txn, page, "updatedDate")),
        tags: ydoc::get_array(txn, page, "tags")
            .map(|a| ydoc::string_items(txn, &a))
            .unwrap_or_default(),
        in_trash: page_is_trashed(txn, page),
        trash_date: ms(ydoc::get_f64(txn, page, "trashDate").filter(|d| *d > 0.0)),
    })
}

pub fn list_pages(root: &YDoc) -> Vec<PageEntry> {
    let meta = root.map("meta");
    let txn = root.doc.transact();
    page_maps(&txn, &meta)
        .into_iter()
        .filter_map(|(_, m)| read_page(&txn, &m))
        .collect()
}

pub fn find_page(root: &YDoc, doc_id: &str) -> Option<PageEntry> {
    list_pages(root).into_iter().find(|p| p.id == doc_id)
}

pub fn require_page(root: &YDoc, doc_id: &str) -> Result<PageEntry> {
    match find_page(root, doc_id) {
        Some(p) => Ok(p),
        None => fail!(
            DocNotFound,
            "document {doc_id} is not registered in this workspace"
        ),
    }
}

fn page_map<T: ReadTxn>(txn: &T, meta: &MapRef, doc_id: &str) -> Option<(u32, MapRef)> {
    page_maps(txn, meta)
        .into_iter()
        .find(|(_, m)| ydoc::get_str(txn, m, "id").as_deref() == Some(doc_id))
}

/// Register a new page in the workspace.
pub fn add_page(root: &YDoc, doc_id: &str, title: &str) {
    let meta = root.map("meta");
    let mut txn = root.doc.transact_mut();
    let pages = ydoc::ensure_array(&mut txn, &meta, "pages");
    let now = ydoc::now_ms();
    let entry = pages.push_back(&mut txn, MapPrelim::default());
    ydoc::set_str(&mut txn, &entry, "id", doc_id);
    ydoc::set_str(&mut txn, &entry, "title", title);
    ydoc::set_any(&mut txn, &entry, "createDate", Any::from(now));
    ydoc::set_any(&mut txn, &entry, "updatedDate", Any::from(now));
    ydoc::new_array(&mut txn, &entry, "tags");
}

/// Remove a page from the registry. Returns whether it existed.
pub fn remove_page(root: &YDoc, doc_id: &str) -> bool {
    let meta = root.map("meta");
    let mut txn = root.doc.transact_mut();
    let Some((index, _)) = page_map(&txn, &meta, doc_id) else {
        return false;
    };
    if let Some(pages) = pages_array(&txn, &meta) {
        pages.remove(&mut txn, index);
    }
    true
}

/// Advance `updatedDate` to `timestamp`. Returns whether anything changed.
pub fn touch_page(root: &YDoc, doc_id: &str, timestamp: f64) -> bool {
    let meta = root.map("meta");
    let mut txn = root.doc.transact_mut();
    let Some((_, page)) = page_map(&txn, &meta, doc_id) else {
        return false;
    };
    if ydoc::get_f64(&txn, &page, "updatedDate").is_some_and(|d| d >= timestamp) {
        return false;
    }
    ydoc::set_any(&mut txn, &page, "updatedDate", Any::from(timestamp));
    true
}

pub fn set_page_title(root: &YDoc, doc_id: &str, title: &str) -> Result<()> {
    let meta = root.map("meta");
    let mut txn = root.doc.transact_mut();
    let Some((_, page)) = page_map(&txn, &meta, doc_id) else {
        fail!(
            DocNotFound,
            "document {doc_id} is not registered in this workspace"
        );
    };
    ydoc::set_str(&mut txn, &page, "title", title);
    Ok(())
}

/// Move a doc to AFFiNE's recoverable trash. Returns whether anything changed.
pub fn trash(root: &YDoc, doc_id: &str) -> Result<bool> {
    set_trash(root, doc_id, true)
}

/// Take a doc out of the trash. Returns whether anything changed.
pub fn restore(root: &YDoc, doc_id: &str) -> Result<bool> {
    set_trash(root, doc_id, false)
}

fn set_trash(root: &YDoc, doc_id: &str, in_trash: bool) -> Result<bool> {
    let meta = root.map("meta");
    let mut txn = root.doc.transact_mut();
    let Some((_, page)) = page_map(&txn, &meta, doc_id) else {
        fail!(
            DocNotFound,
            "document {doc_id} is not registered in this workspace"
        );
    };
    let has_date = ydoc::get_f64(&txn, &page, "trashDate").is_some_and(|d| d > 0.0);
    let canonical = page.get(&txn, "inTrash").is_none()
        && ydoc::get_bool(&txn, &page, "trash") == Some(in_trash)
        && has_date == in_trash;
    if canonical {
        return Ok(false);
    }
    page.remove(&mut txn, "inTrash");
    ydoc::set_any(&mut txn, &page, "trash", Any::Bool(in_trash));
    if in_trash {
        if !has_date {
            ydoc::set_any(&mut txn, &page, "trashDate", Any::from(ydoc::now_ms()));
        }
    } else {
        page.remove(&mut txn, "trashDate");
    }
    Ok(true)
}

// ── tags ───────────────────────────────────────────────────────────────────────

fn tag_options_array<T: ReadTxn>(txn: &T, meta: &MapRef) -> Option<ArrayRef> {
    let properties = ydoc::get_map(txn, meta, "properties")?;
    let tags = ydoc::get_map(txn, &properties, "tags")?;
    ydoc::get_array(txn, &tags, "options")
}

fn read_tag<T: ReadTxn>(txn: &T, value: &Out) -> Option<TagOption> {
    match value {
        Out::YMap(m) => Some(TagOption {
            id: ydoc::get_str(txn, m, "id")?,
            value: ydoc::get_str(txn, m, "value").unwrap_or_default(),
            color: ydoc::get_str(txn, m, "color").unwrap_or_default(),
            create_date: ms(ydoc::get_f64(txn, m, "createDate")),
            update_date: ms(ydoc::get_f64(txn, m, "updateDate")),
        }),
        Out::Any(Any::Map(m)) => {
            let v = ydoc::any_to_json(&Any::Map(m.clone()));
            Some(TagOption {
                id: v.get("id")?.as_str()?.to_owned(),
                value: v
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                color: v
                    .get("color")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                create_date: ms(v.get("createDate").and_then(Value::as_f64)),
                update_date: ms(v.get("updateDate").and_then(Value::as_f64)),
            })
        }
        _ => None,
    }
}

pub fn list_tags(root: &YDoc) -> Vec<TagOption> {
    let meta = root.map("meta");
    let txn = root.doc.transact();
    let Some(options) = tag_options_array(&txn, &meta) else {
        return Vec::new();
    };
    options
        .iter(&txn)
        .filter_map(|v| read_tag(&txn, &v))
        .collect()
}

/// Resolve a tag by id, then by unique case-insensitive name.
pub fn resolve_tag(root: &YDoc, tag: &str) -> Result<TagOption> {
    let tags = list_tags(root);
    if let Some(t) = tags.iter().find(|t| t.id == tag) {
        return Ok(t.clone());
    }
    let lower = tag.trim().to_lowercase();
    let matches: Vec<_> = tags
        .iter()
        .filter(|t| t.value.trim().to_lowercase() == lower)
        .collect();
    match matches.as_slice() {
        [one] => Ok((*one).clone()),
        [] => fail!(TagNotFound, "no tag with id or name {tag:?}"),
        _ => Err(CliError::new(
            ErrorCode::TagAmbiguous,
            format!("{} tags are named {tag:?}", matches.len()),
        )
        .guidance("Pass the tag id instead of its name.")
        .into()),
    }
}

/// Create a tag (or return the existing one with the same name).
pub fn create_tag(root: &YDoc, name: &str, color: Option<&str>) -> Result<(TagOption, bool)> {
    let name = name.trim();
    if name.is_empty() {
        fail!(InvalidArguments, "tag name must not be empty");
    }
    let existing = list_tags(root);
    if let Some(t) = existing
        .iter()
        .find(|t| t.value.trim().eq_ignore_ascii_case(name))
    {
        return Ok((t.clone(), false));
    }
    let meta = root.map("meta");
    let mut txn = root.doc.transact_mut();
    let properties = ydoc::ensure_map(&mut txn, &meta, "properties");
    let tags = ydoc::ensure_map(&mut txn, &properties, "tags");
    let options = ydoc::ensure_array(&mut txn, &tags, "options");
    let now = ydoc::now_ms();
    let tag = TagOption {
        id: ydoc::new_id(),
        value: name.to_owned(),
        color: color
            .map(str::to_owned)
            .unwrap_or_else(|| TAG_COLORS[existing.len() % TAG_COLORS.len()].to_owned()),
        create_date: ms(Some(now)),
        update_date: ms(Some(now)),
    };
    let entry = options.push_back(&mut txn, MapPrelim::default());
    ydoc::set_str(&mut txn, &entry, "id", &tag.id);
    ydoc::set_str(&mut txn, &entry, "value", &tag.value);
    ydoc::set_str(&mut txn, &entry, "color", &tag.color);
    ydoc::set_any(&mut txn, &entry, "createDate", Any::from(now));
    ydoc::set_any(&mut txn, &entry, "updateDate", Any::from(now));
    Ok((tag, true))
}

fn page_tags(txn: &mut TransactionMut, meta: &MapRef, doc_id: &str) -> Result<ArrayRef> {
    let Some((_, page)) = page_map(txn, meta, doc_id) else {
        fail!(
            DocNotFound,
            "document {doc_id} is not registered in this workspace"
        );
    };
    Ok(ydoc::ensure_array(txn, &page, "tags"))
}

/// Attach a tag to a page. Returns whether it was newly attached.
pub fn assign_tag(root: &YDoc, doc_id: &str, tag_id: &str) -> Result<bool> {
    let meta = root.map("meta");
    let mut txn = root.doc.transact_mut();
    let tags = page_tags(&mut txn, &meta, doc_id)?;
    if ydoc::string_items(&txn, &tags).iter().any(|t| t == tag_id) {
        return Ok(false);
    }
    ydoc::push_str(&mut txn, &tags, tag_id);
    Ok(true)
}

pub fn unassign_tag(root: &YDoc, doc_id: &str, tag_id: &str) -> Result<bool> {
    let meta = root.map("meta");
    let mut txn = root.doc.transact_mut();
    let tags = page_tags(&mut txn, &meta, doc_id)?;
    Ok(ydoc::remove_str(&mut txn, &tags, tag_id) > 0)
}

/// Delete a tag option and detach it from every page. Returns pages it was removed from.
pub fn delete_tag(root: &YDoc, tag_id: &str) -> usize {
    let meta = root.map("meta");
    let mut txn = root.doc.transact_mut();
    if let Some(options) = tag_options_array(&txn, &meta) {
        let ids: Vec<Option<String>> = options
            .iter(&txn)
            .map(|v| read_tag(&txn, &v).map(|t| t.id))
            .collect();
        for (i, id) in ids.iter().enumerate().rev() {
            if id.as_deref() == Some(tag_id) {
                options.remove(&mut txn, i as u32);
            }
        }
    }
    let mut detached = 0;
    for (_, page) in page_maps(&txn, &meta) {
        if let Some(tags) = ydoc::get_array(&txn, &page, "tags")
            && ydoc::remove_str(&mut txn, &tags, tag_id) > 0
        {
            detached += 1;
        }
    }
    detached
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root_with_page() -> YDoc {
        let root = YDoc::new();
        add_page(&root, "doc1", "First");
        YDoc::from_b64(&root.full_b64()).unwrap()
    }

    #[test]
    fn registers_and_lists_pages() {
        let root = root_with_page();
        let pages = list_pages(&root);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].title.as_deref(), Some("First"));
        assert!(!pages[0].in_trash);
    }

    #[test]
    fn tag_lifecycle() {
        let root = root_with_page();
        let (tag, created) = create_tag(&root, "Robots", None).unwrap();
        assert!(created);
        assert!(!create_tag(&root, "robots", None).unwrap().1);
        assert_eq!(resolve_tag(&root, "ROBOTS").unwrap().id, tag.id);
        assert!(assign_tag(&root, "doc1", &tag.id).unwrap());
        assert!(!assign_tag(&root, "doc1", &tag.id).unwrap());
        assert_eq!(find_page(&root, "doc1").unwrap().tags, vec![tag.id.clone()]);
        assert_eq!(delete_tag(&root, &tag.id), 1);
        assert!(list_tags(&root).is_empty());
        assert!(find_page(&root, "doc1").unwrap().tags.is_empty());
    }

    #[test]
    fn trash_round_trip() {
        let root = root_with_page();
        assert!(set_trash(&root, "doc1", true).unwrap());
        assert!(!set_trash(&root, "doc1", true).unwrap());
        let page = find_page(&root, "doc1").unwrap();
        assert!(page.in_trash && page.trash_date.is_some());
        assert!(set_trash(&root, "doc1", false).unwrap());
        assert!(!find_page(&root, "doc1").unwrap().in_trash);
        assert!(root.delta_b64().is_some());
    }

    #[test]
    fn touch_only_moves_forward() {
        let root = root_with_page();
        let before = find_page(&root, "doc1").unwrap().updated_date.unwrap() as f64;
        assert!(!touch_page(&root, "doc1", before - 10.0));
        assert!(touch_page(&root, "doc1", before + 10.0));
    }
}
