//! Doc custom properties and journal dates.
//!
//! * Definitions: `db$<workspace>$docCustomPropertyInfo`, one top-level map per property
//!   `{ id, name, type, index, icon?, isDeleted? }`.
//! * Values: `db$<workspace>$docProperties`, one map per doc `{ id, createdBy?, journal?,
//!   "custom:<propertyId>": <string> }`. Values are strings: numbers stringified,
//!   checkboxes "true"/"false", dates "YYYY-MM-DD".

use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};
use yrs::{Any, Map, Out, Transact};

use crate::fail;
use crate::meta;
use crate::sync::Session;
use crate::ydoc::{self, YDoc, order};

const CUSTOM: &str = "custom:";
/// Property types `create` can make. Reads keep the raw string: AFFiNE has more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PropertyType {
    Text,
    Number,
    Checkbox,
    Date,
}

impl PropertyType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Number => "number",
            Self::Checkbox => "checkbox",
            Self::Date => "date",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Definition {
    pub id: String,
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub index: Option<String>,
    pub icon: Option<String>,
}

pub fn definitions(info: &YDoc) -> Vec<Definition> {
    let mut defs = Vec::new();
    for key in info.root_names() {
        let m = info.map(&key);
        let txn = info.doc.transact();
        if m.len(&txn) == 0
            || ydoc::get_bool(&txn, &m, "$$DELETED") == Some(true)
            || ydoc::get_bool(&txn, &m, "isDeleted") == Some(true)
        {
            continue;
        }
        defs.push(Definition {
            id: ydoc::get_str(&txn, &m, "id").unwrap_or_else(|| key.clone()),
            name: ydoc::get_str(&txn, &m, "name"),
            kind: ydoc::get_str(&txn, &m, "type").unwrap_or_else(|| "unknown".into()),
            index: ydoc::get_str(&txn, &m, "index"),
            icon: ydoc::get_str(&txn, &m, "icon"),
        });
    }
    defs.sort_by(|a, b| a.index.cmp(&b.index));
    defs
}

pub fn resolve(defs: &[Definition], key: &str) -> Result<Definition> {
    if let Some(d) = defs.iter().find(|d| d.id == key) {
        return Ok(d.clone());
    }
    let named: Vec<_> = defs
        .iter()
        .filter(|d| {
            d.name
                .as_deref()
                .is_some_and(|n| n.trim().eq_ignore_ascii_case(key.trim()))
        })
        .collect();
    match named.as_slice() {
        [one] => Ok((*one).clone()),
        [] => fail!(PropertyNotFound, "no custom property {key:?}"),
        _ => fail!(
            PropertyAmbiguous,
            "several properties are named {key:?}; use the id"
        ),
    }
}

fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    s.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && crate::database::parse_date_ms(s).is_some_and(|ms| {
            // Reject dates like 2026-02-31 that roll over.
            let days = (ms / 86_400_000.0) as i64;
            let back = days_to_ymd(days);
            back == s
        })
}

fn days_to_ymd(days: i64) -> String {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn encode(kind: &str, value: &str) -> Result<String> {
    let v = value.trim();
    Ok(match kind {
        "checkbox" => match v.to_lowercase().as_str() {
            "true" | "1" | "yes" => "true".into(),
            "false" | "0" | "no" => "false".into(),
            _ => fail!(
                InvalidPropertyValue,
                "checkbox property needs true or false, got {value:?}"
            ),
        },
        "number" => match v.parse::<f64>() {
            Ok(n) if n.is_finite() => {
                if n.fract() == 0.0 && n.abs() < 9.0e15 {
                    format!("{}", n as i64)
                } else {
                    n.to_string()
                }
            }
            _ => fail!(
                InvalidPropertyValue,
                "number property needs a number, got {value:?}"
            ),
        },
        "date" => {
            if !valid_date(v) {
                fail!(
                    InvalidPropertyValue,
                    "date property needs YYYY-MM-DD, got {value:?}"
                );
            }
            v.to_owned()
        }
        _ => value.to_owned(),
    })
}

fn decode(kind: &str, raw: &Value) -> Value {
    match (kind, raw) {
        ("checkbox", Value::String(s)) => json!(s == "true"),
        ("number", Value::String(s)) => s
            .parse::<f64>()
            .ok()
            .map(|n| json!(n))
            .unwrap_or_else(|| raw.clone()),
        _ => raw.clone(),
    }
}

pub async fn list_definitions(session: &mut Session) -> Result<Vec<Definition>> {
    Ok(definitions(
        &session.load_table("docCustomPropertyInfo").await?,
    ))
}

pub async fn create_definition(
    session: &mut Session,
    name: &str,
    kind: PropertyType,
    icon: Option<&str>,
) -> Result<Definition> {
    let kind = kind.as_str();
    if name.trim().is_empty() {
        fail!(InvalidArguments, "property name must not be empty");
    }
    let (def, _) = session
        .update_table("docCustomPropertyInfo", |info| {
            let defs = definitions(info);
            if defs.iter().any(|d| {
                d.name
                    .as_deref()
                    .is_some_and(|n| n.trim().eq_ignore_ascii_case(name.trim()))
            }) {
                fail!(PropertyExists, "a property named {name:?} already exists");
            }
            let last = defs.iter().filter_map(|d| d.index.clone()).max();
            let def = Definition {
                id: ydoc::random_string(
                    21,
                    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_",
                ),
                name: Some(name.trim().to_owned()),
                kind: kind.to_owned(),
                index: Some(order::key_between(last.as_deref(), None)?),
                icon: icon.map(str::to_owned),
            };
            let m = info.map(&def.id);
            let mut txn = info.doc.transact_mut();
            ydoc::set_str(&mut txn, &m, "id", &def.id);
            ydoc::set_str(
                &mut txn,
                &m,
                "name",
                def.name.as_deref().unwrap_or_default(),
            );
            ydoc::set_str(&mut txn, &m, "type", kind);
            ydoc::set_str(&mut txn, &m, "index", def.index.as_deref().unwrap_or("a0"));
            if let Some(i) = icon {
                ydoc::set_str(&mut txn, &m, "icon", i);
            }
            Ok(def)
        })
        .await?;
    Ok(def)
}

pub async fn delete_definition(session: &mut Session, key: &str) -> Result<Definition> {
    let (def, _) = session
        .update_table("docCustomPropertyInfo", |info| {
            let def = resolve(&definitions(info), key)?;
            let m = info.map(&def.id);
            let mut txn = info.doc.transact_mut();
            ydoc::set_any(&mut txn, &m, "isDeleted", Any::Bool(true));
            Ok(def)
        })
        .await?;
    Ok(def)
}

pub async fn list_values(session: &mut Session, doc_id: &str) -> Result<Value> {
    let defs = list_definitions(session).await?;
    let props = session.load_table("docProperties").await?;
    let record = if props.root_names().iter().any(|n| n == doc_id) {
        let m = props.map(doc_id);
        let txn = props.doc.transact();
        ydoc::out_to_json(&txn, &Out::YMap(m))
    } else {
        json!({})
    };
    let properties: Vec<Value> = defs
        .iter()
        .map(|d| {
            let raw = &record[format!("{CUSTOM}{}", d.id)];
            json!({ "propertyId": d.id, "name": d.name, "type": d.kind, "value": decode(&d.kind, raw), "set": !raw.is_null() })
        })
        .collect();
    let orphans: Vec<Value> = record
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| k.strip_prefix(CUSTOM).map(|id| (id, v)))
        .filter(|(id, _)| !defs.iter().any(|d| d.id == *id))
        .map(|(id, v)| json!({ "propertyId": id, "value": v }))
        .collect();
    Ok(json!({
        "docId": doc_id,
        "journal": record.get("journal"),
        "createdBy": record.get("createdBy"),
        "properties": properties,
        "orphanValues": orphans,
    }))
}

async fn require_live_doc(session: &mut Session, doc_id: &str) -> Result<()> {
    let root = session.load_root().await?;
    let page = meta::require_page(&root, doc_id)?;
    if page.in_trash {
        fail!(
            DocInTrash,
            "document {doc_id} is in the trash; restore it first"
        );
    }
    Ok(())
}

/// Set (`Some`) or clear (`None`) a custom property value.
pub async fn set_value(
    session: &mut Session,
    doc_id: &str,
    property: &str,
    value: Option<&str>,
) -> Result<Value> {
    require_live_doc(session, doc_id).await?;
    let def = resolve(&list_definitions(session).await?, property)?;
    let encoded = value.map(|v| encode(&def.kind, v)).transpose()?;
    let (_, changed) = session
        .update_table("docProperties", |props| {
            let m = props.map(doc_id);
            let mut txn = props.doc.transact_mut();
            ydoc::set_str(&mut txn, &m, "id", doc_id);
            let key = format!("{CUSTOM}{}", def.id);
            match &encoded {
                Some(v) => ydoc::set_str(&mut txn, &m, &key, v),
                None => {
                    m.remove(&mut txn, &key);
                }
            }
            Ok(())
        })
        .await?;
    Ok(
        json!({ "docId": doc_id, "propertyId": def.id, "name": def.name, "value": encoded.map(|e| decode(&def.kind, &json!(e))), "changed": changed }),
    )
}

/// Set or clear AFFiNE's native journal date.
pub async fn set_journal(session: &mut Session, doc_id: &str, date: Option<&str>) -> Result<Value> {
    require_live_doc(session, doc_id).await?;
    if let Some(d) = date {
        encode("date", d)?;
    }
    let (_, changed) = session
        .update_table("docProperties", |props| {
            let exists = props.root_names().iter().any(|n| n == doc_id);
            if date.is_none() && !exists {
                return Ok(());
            }
            let m = props.map(doc_id);
            let mut txn = props.doc.transact_mut();
            match date {
                Some(d) => {
                    ydoc::set_str(&mut txn, &m, "id", doc_id);
                    ydoc::set_str(&mut txn, &m, "journal", d.trim());
                }
                None => {
                    m.remove(&mut txn, "journal");
                }
            }
            Ok(())
        })
        .await?;
    Ok(json!({ "docId": doc_id, "journal": date, "changed": changed }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_values() {
        assert_eq!(encode("checkbox", "Yes").unwrap(), "true");
        assert_eq!(encode("number", "3.0").unwrap(), "3");
        assert_eq!(encode("number", "2.5").unwrap(), "2.5");
        assert_eq!(encode("date", "2026-12-06").unwrap(), "2026-12-06");
        assert!(encode("date", "2026-02-31").is_err());
        assert!(encode("date", "6/12/2026").is_err());
        assert!(encode("number", "x").is_err());
    }

    #[test]
    fn reads_definitions_skipping_deleted() {
        let info = YDoc::new();
        for (id, deleted) in [("p1", false), ("p2", true)] {
            let m = info.map(id);
            let mut txn = info.doc.transact_mut();
            ydoc::set_str(&mut txn, &m, "id", id);
            ydoc::set_str(&mut txn, &m, "name", "Status");
            ydoc::set_str(&mut txn, &m, "type", "text");
            ydoc::set_str(&mut txn, &m, "index", "a0");
            if deleted {
                ydoc::set_any(&mut txn, &m, "isDeleted", Any::Bool(true));
            }
        }
        let defs = definitions(&YDoc::from_b64(&info.full_b64()).unwrap());
        assert_eq!(defs.len(), 1);
        assert_eq!(resolve(&defs, "status").unwrap().id, "p1");
    }
}
