//! Native Yjs document handling (via `yrs`) for AFFiNE's BlockSuite data model.
//!
//! Every AFFiNE document is a Yjs doc. Page content lives in the root map `blocks`
//! (blockId -> Y.Map with `sys:*` and `prop:*` keys); workspace metadata lives in the
//! root doc (`meta`, `setting`); workspace "database" tables (folders, doc properties,
//! icons...) live in sub-docs whose top-level maps are records.
//!
//! Writes are sent to the server as *deltas*: [`YDoc::delta_b64`] encodes only what
//! changed since the snapshot was loaded, so concurrent edits by other clients merge.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value};
use yrs::GetString;
use yrs::types::text::{Diff, YChange};
use yrs::updates::decoder::Decode;
use yrs::{
    Any, Array, ArrayPrelim, ArrayRef, Doc, Map, MapPrelim, MapRef, Number, OffsetKind, Options,
    Out, ReadTxn, StateVector, Text, TextPrelim, TextRef, Transact, TransactionMut, Update,
};

/// A loaded Yjs document plus the state vector it was loaded at.
pub struct YDoc {
    pub doc: Doc,
    loaded: StateVector,
}

impl YDoc {
    pub fn new() -> Self {
        // AFFiNE's editor is Yjs (JavaScript), which measures text in UTF-16 code units.
        let doc = Doc::with_options(Options {
            offset_kind: OffsetKind::Utf16,
            ..Options::default()
        });
        Self {
            doc,
            loaded: StateVector::default(),
        }
    }

    /// Build a doc from a base64 Yjs v1 update (as returned by `space:load-doc`).
    pub fn from_b64(b64: &str) -> Result<Self> {
        let bytes = B64
            .decode(b64.trim())
            .context("doc snapshot is not valid base64")?;
        Self::from_bytes(&bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut ydoc = Self::new();
        if !bytes.is_empty() {
            let update =
                Update::decode_v1(bytes).context("doc snapshot is not a valid Yjs update")?;
            let mut txn = ydoc.doc.transact_mut();
            txn.apply_update(update)
                .map_err(|e| anyhow!("failed to apply Yjs snapshot: {e}"))?;
        }
        ydoc.loaded = ydoc.doc.transact().state_vector();
        Ok(ydoc)
    }

    /// Everything changed since load, as a base64 update. `None` when nothing changed.
    pub fn delta_b64(&self) -> Option<String> {
        let bytes = self.doc.transact().encode_state_as_update_v1(&self.loaded);
        let unchanged = Update::decode_v1(&bytes)
            .map(|u| u.is_empty())
            .unwrap_or(false);
        (!unchanged).then(|| B64.encode(bytes))
    }

    /// The whole document as a base64 update (used when creating a new doc).
    pub fn full_b64(&self) -> String {
        B64.encode(
            self.doc
                .transact()
                .encode_state_as_update_v1(&StateVector::default()),
        )
    }

    /// Mark the current state as the new baseline (after a successful push).
    pub fn commit(&mut self) {
        self.loaded = self.doc.transact().state_vector();
    }

    pub fn blocks(&self) -> MapRef {
        self.doc.get_or_insert_map("blocks")
    }

    pub fn map(&self, name: &str) -> MapRef {
        self.doc.get_or_insert_map(name)
    }

    /// Names of all top-level shared types (records in AFFiNE's workspace DB sub-docs).
    pub fn root_names(&self) -> Vec<String> {
        let txn = self.doc.transact();
        txn.root_refs().map(|(name, _)| name.to_owned()).collect()
    }
}

// ── ids and ordering ───────────────────────────────────────────────────────────

const ID_ALPHABET: &[u8] = b"123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-_";

/// Random id in the shape AFFiNE uses for blocks and docs (nanoid-style, 21 chars).
pub fn new_id() -> String {
    random_string(21, ID_ALPHABET)
}

/// Random string over `alphabet`. The first character is always alphanumeric so ids
/// never look like command-line flags (`-x…`).
pub fn random_string(len: usize, alphabet: &[u8]) -> String {
    let mut out = String::with_capacity(len);
    while out.len() < len {
        for byte in uuid::Uuid::new_v4().as_bytes() {
            // Rejection sampling keeps the distribution uniform for any alphabet size.
            let limit = 256 - (256 % alphabet.len());
            if (*byte as usize) < limit && out.len() < len {
                let c = alphabet[*byte as usize % alphabet.len()];
                if out.is_empty() && !c.is_ascii_alphanumeric() {
                    continue;
                }
                out.push(c as char);
            }
        }
    }
    out
}

pub fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

/// Fractional-indexing keys (port of rocicorp/fractional-indexing, the scheme
/// BlockSuite uses for `index`/`order` fields).
pub mod order {
    use anyhow::{Result, bail};

    const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    const SMALLEST_INTEGER: &str = "A00000000000000000000000000";

    fn digit_index(c: u8) -> usize {
        DIGITS.iter().position(|d| *d == c).unwrap_or(0)
    }

    fn midpoint(a: &str, b: Option<&str>) -> Result<String> {
        if let Some(b) = b
            && a >= b
        {
            bail!("fractional index {a} is not below {b}");
        }
        if a.ends_with('0') || b.is_some_and(|b| b.ends_with('0')) {
            bail!("fractional index has a trailing zero");
        }
        if let Some(b) = b {
            let (ab, bb) = (a.as_bytes(), b.as_bytes());
            let mut n = 0;
            while n < bb.len() && ab.get(n).copied().unwrap_or(b'0') == bb[n] {
                n += 1;
            }
            if n > 0 {
                return Ok(format!(
                    "{}{}",
                    &b[..n],
                    midpoint(&a[n.min(a.len())..], Some(&b[n..]))?
                ));
            }
        }
        let digit_a = a.bytes().next().map(digit_index).unwrap_or(0);
        let digit_b = b
            .and_then(|b| b.bytes().next())
            .map(digit_index)
            .unwrap_or(DIGITS.len());
        if digit_b - digit_a > 1 {
            let mid = (digit_a + digit_b).div_ceil(2);
            Ok((DIGITS[mid] as char).to_string())
        } else if let Some(b) = b.filter(|b| b.len() > 1) {
            Ok(b[..1].to_owned())
        } else {
            let rest = if a.is_empty() { "" } else { &a[1..] };
            Ok(format!(
                "{}{}",
                DIGITS[digit_a] as char,
                midpoint(rest, None)?
            ))
        }
    }

    fn integer_length(head: u8) -> Result<usize> {
        match head {
            b'a'..=b'z' => Ok((head - b'a') as usize + 2),
            b'A'..=b'Z' => Ok((b'Z' - head) as usize + 2),
            _ => bail!("invalid fractional index head {}", head as char),
        }
    }

    fn integer_part(key: &str) -> Result<&str> {
        let len = integer_length(key.as_bytes()[0])?;
        if len > key.len() {
            bail!("invalid fractional index {key}");
        }
        Ok(&key[..len])
    }

    fn increment_integer(x: &str) -> Option<String> {
        let mut bytes = x.as_bytes().to_vec();
        let head = bytes[0];
        let mut carry = true;
        for i in (1..bytes.len()).rev() {
            let d = digit_index(bytes[i]) + 1;
            if d == DIGITS.len() {
                bytes[i] = b'0';
            } else {
                bytes[i] = DIGITS[d];
                carry = false;
                break;
            }
        }
        if !carry {
            return String::from_utf8(bytes).ok();
        }
        match head {
            b'Z' => Some("a0".to_owned()),
            b'z' => None,
            _ => {
                let next = head + 1;
                let mut digits = bytes[1..].to_vec();
                if next > b'a' {
                    digits.push(b'0');
                } else {
                    digits.pop();
                }
                Some(format!(
                    "{}{}",
                    next as char,
                    String::from_utf8(digits).ok()?
                ))
            }
        }
    }

    fn decrement_integer(x: &str) -> Option<String> {
        let mut bytes = x.as_bytes().to_vec();
        let head = bytes[0];
        let last = *DIGITS.last().unwrap();
        let mut borrow = true;
        for i in (1..bytes.len()).rev() {
            let d = digit_index(bytes[i]);
            if d == 0 {
                bytes[i] = last;
            } else {
                bytes[i] = DIGITS[d - 1];
                borrow = false;
                break;
            }
        }
        if !borrow {
            return String::from_utf8(bytes).ok();
        }
        match head {
            b'a' => Some(format!("Z{}", last as char)),
            b'A' => None,
            _ => {
                let prev = head - 1;
                let mut digits = bytes[1..].to_vec();
                if prev < b'Z' {
                    digits.push(last);
                } else {
                    digits.pop();
                }
                Some(format!(
                    "{}{}",
                    prev as char,
                    String::from_utf8(digits).ok()?
                ))
            }
        }
    }

    /// A key strictly between `a` and `b` (either may be open-ended).
    pub fn key_between(a: Option<&str>, b: Option<&str>) -> Result<String> {
        // Keys come from doc data; the byte indexing below assumes non-empty base62.
        for key in [a, b].into_iter().flatten() {
            if key.is_empty() || !key.bytes().all(|c| c.is_ascii_alphanumeric()) {
                bail!("invalid fractional index {key:?}");
            }
        }
        match (a, b) {
            (None, None) => Ok("a0".to_owned()),
            (None, Some(b)) => {
                let ib = integer_part(b)?;
                let fb = &b[ib.len()..];
                if ib == SMALLEST_INTEGER {
                    return Ok(format!("{ib}{}", midpoint("", Some(fb))?));
                }
                if ib < b {
                    return Ok(ib.to_owned());
                }
                decrement_integer(ib).ok_or_else(|| anyhow::anyhow!("cannot decrement {b}"))
            }
            (Some(a), None) => {
                let ia = integer_part(a)?;
                let fa = &a[ia.len()..];
                match increment_integer(ia) {
                    Some(i) => Ok(i),
                    None => Ok(format!("{ia}{}", midpoint(fa, None)?)),
                }
            }
            (Some(a), Some(b)) => {
                if a >= b {
                    bail!("fractional index {a} is not below {b}");
                }
                let ia = integer_part(a)?;
                let fa = &a[ia.len()..];
                let ib = integer_part(b)?;
                let fb = &b[ib.len()..];
                if ia == ib {
                    return Ok(format!("{ia}{}", midpoint(fa, Some(fb))?));
                }
                let i =
                    increment_integer(ia).ok_or_else(|| anyhow::anyhow!("cannot increment {a}"))?;
                if i.as_str() < b {
                    Ok(i)
                } else {
                    Ok(format!("{ia}{}", midpoint(fa, None)?))
                }
            }
        }
    }

    /// `n` ascending keys after `a`.
    pub fn keys_after(a: Option<&str>, n: usize) -> Result<Vec<String>> {
        let mut out = Vec::with_capacity(n);
        let mut prev = a.map(str::to_owned);
        for _ in 0..n {
            let key = key_between(prev.as_deref(), None)?;
            prev = Some(key.clone());
            out.push(key);
        }
        Ok(out)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn rejects_malformed_keys() {
            for bad in ["", "aé", "a-0"] {
                assert!(key_between(Some(bad), None).is_err(), "{bad:?}");
                assert!(key_between(None, Some(bad)).is_err(), "{bad:?}");
            }
        }

        #[test]
        fn matches_reference_sequence() {
            assert_eq!(key_between(None, None).unwrap(), "a0");
            assert_eq!(key_between(Some("a0"), None).unwrap(), "a1");
            assert_eq!(key_between(None, Some("a0")).unwrap(), "Zz");
            assert_eq!(key_between(Some("a0"), Some("a1")).unwrap(), "a0V");
            assert_eq!(key_between(Some("a0V"), Some("a1")).unwrap(), "a0l");
            assert_eq!(key_between(Some("az"), None).unwrap(), "b00");
            assert_eq!(key_between(Some("Zz"), None).unwrap(), "a0");
            assert_eq!(keys_after(None, 3).unwrap(), vec!["a0", "a1", "a2"]);
        }

        #[test]
        fn keys_stay_ordered() {
            let mut keys = vec![key_between(None, None).unwrap()];
            for _ in 0..200 {
                let last = keys.last().unwrap().clone();
                keys.push(key_between(Some(&last), None).unwrap());
            }
            let first = keys[0].clone();
            for _ in 0..50 {
                let k = key_between(None, Some(&keys[0])).unwrap();
                keys.insert(0, k);
            }
            let mid = key_between(Some(&first), Some(&keys[51])).unwrap();
            assert!(mid > first && mid < keys[51]);
            assert!(keys.windows(2).all(|w| w[0] < w[1]));
        }
    }
}

// ── value conversion ───────────────────────────────────────────────────────────

pub fn any_to_json(any: &Any) -> Value {
    match any {
        Any::Null | Any::Undefined => Value::Null,
        Any::Bool(b) => Value::Bool(*b),
        Any::Number(Number::Int(i)) => Value::from(*i),
        Any::Number(Number::Float(f)) => {
            if f.fract() == 0.0 && f.abs() < 9.0e15 {
                Value::from(*f as i64)
            } else {
                serde_json::Number::from_f64(*f)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            }
        }
        Any::String(s) => Value::String(s.to_string()),
        Any::Buffer(b) => Value::String(B64.encode(b)),
        Any::Array(items) => Value::Array(items.iter().map(any_to_json).collect()),
        Any::Map(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), any_to_json(v)))
                .collect(),
        ),
    }
}

pub fn json_to_any(value: &Value) -> Any {
    match value {
        Value::Null => Any::Null,
        Value::Bool(b) => Any::Bool(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Any::Number(Number::Int(i))
            } else {
                Any::Number(Number::Float(n.as_f64().unwrap_or(0.0)))
            }
        }
        Value::String(s) => Any::String(Arc::from(s.as_str())),
        Value::Array(items) => Any::Array(items.iter().map(json_to_any).collect()),
        Value::Object(map) => Any::Map(Arc::new(
            map.iter()
                .map(|(k, v)| (k.clone(), json_to_any(v)))
                .collect::<HashMap<_, _>>(),
        )),
    }
}

/// Recursively convert any Yjs value (shared types included) to JSON.
pub fn out_to_json<T: ReadTxn>(txn: &T, out: &Out) -> Value {
    match out {
        Out::Any(any) => any_to_json(any),
        Out::YText(text) => Value::String(text.get_string(txn)),
        Out::YMap(map) => Value::Object(
            map.iter(txn)
                .map(|(k, v)| (k.to_owned(), out_to_json(txn, &v)))
                .collect(),
        ),
        Out::YArray(array) => Value::Array(array.iter(txn).map(|v| out_to_json(txn, &v)).collect()),
        _ => Value::Null,
    }
}

pub fn get_str<T: ReadTxn>(txn: &T, map: &MapRef, key: &str) -> Option<String> {
    match map.get(txn, key)? {
        Out::Any(Any::String(s)) => Some(s.to_string()),
        Out::YText(text) => Some(text.get_string(txn)),
        _ => None,
    }
}

pub fn get_f64<T: ReadTxn>(txn: &T, map: &MapRef, key: &str) -> Option<f64> {
    match map.get(txn, key)? {
        Out::Any(Any::Number(Number::Int(i))) => Some(i as f64),
        Out::Any(Any::Number(Number::Float(f))) => Some(f),
        _ => None,
    }
}

pub fn get_bool<T: ReadTxn>(txn: &T, map: &MapRef, key: &str) -> Option<bool> {
    match map.get(txn, key)? {
        Out::Any(Any::Bool(b)) => Some(b),
        _ => None,
    }
}

pub fn get_map<T: ReadTxn>(txn: &T, map: &MapRef, key: &str) -> Option<MapRef> {
    match map.get(txn, key)? {
        Out::YMap(m) => Some(m),
        _ => None,
    }
}

pub fn get_array<T: ReadTxn>(txn: &T, map: &MapRef, key: &str) -> Option<ArrayRef> {
    match map.get(txn, key)? {
        Out::YArray(a) => Some(a),
        _ => None,
    }
}

pub fn get_text<T: ReadTxn>(txn: &T, map: &MapRef, key: &str) -> Option<TextRef> {
    match map.get(txn, key)? {
        Out::YText(t) => Some(t),
        _ => None,
    }
}

pub fn get_json<T: ReadTxn>(txn: &T, map: &MapRef, key: &str) -> Value {
    map.get(txn, key)
        .map(|v| out_to_json(txn, &v))
        .unwrap_or(Value::Null)
}

/// String entries of a Y.Array (children lists, tag id lists...).
pub fn string_items<T: ReadTxn>(txn: &T, array: &ArrayRef) -> Vec<String> {
    array
        .iter(txn)
        .filter_map(|v| match v {
            Out::Any(Any::String(s)) => Some(s.to_string()),
            _ => None,
        })
        .collect()
}

pub fn set_str(txn: &mut TransactionMut, map: &MapRef, key: &str, value: &str) {
    map.insert(txn, key, value);
}

pub fn set_any(txn: &mut TransactionMut, map: &MapRef, key: &str, value: Any) {
    map.insert(txn, key, value);
}

pub fn set_json(txn: &mut TransactionMut, map: &MapRef, key: &str, value: &Value) {
    map.insert(txn, key, json_to_any(value));
}

pub fn new_map(txn: &mut TransactionMut, parent: &MapRef, key: &str) -> MapRef {
    parent.insert(txn, key, MapPrelim::default())
}

pub fn new_array(txn: &mut TransactionMut, parent: &MapRef, key: &str) -> ArrayRef {
    parent.insert(txn, key, ArrayPrelim::default())
}

pub fn ensure_map(txn: &mut TransactionMut, parent: &MapRef, key: &str) -> MapRef {
    match get_map(txn, parent, key) {
        Some(m) => m,
        None => new_map(txn, parent, key),
    }
}

pub fn ensure_array(txn: &mut TransactionMut, parent: &MapRef, key: &str) -> ArrayRef {
    match get_array(txn, parent, key) {
        Some(a) => a,
        None => new_array(txn, parent, key),
    }
}

pub fn push_str(txn: &mut TransactionMut, array: &ArrayRef, value: &str) {
    array.push_back(txn, value);
}

/// Remove every occurrence of `value` from a string array. Returns how many were removed.
pub fn remove_str(txn: &mut TransactionMut, array: &ArrayRef, value: &str) -> usize {
    let items = string_items(txn, array);
    let mut removed = 0;
    for (i, item) in items.iter().enumerate().rev() {
        if item == value {
            array.remove(txn, i as u32);
            removed += 1;
        }
    }
    removed
}

// ── rich text ──────────────────────────────────────────────────────────────────

/// One run of rich text: `insert` with optional formatting (`bold`, `italic`,
/// `strike`, `underline`, `code`, `link`, `latex`, `reference`...).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delta {
    pub insert: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes: Option<JsonMap<String, Value>>,
}

impl Delta {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            insert: text.into(),
            attributes: None,
        }
    }

    pub fn attr(&self, key: &str) -> Option<&Value> {
        self.attributes.as_ref()?.get(key)
    }

    pub fn flag(&self, key: &str) -> bool {
        self.attr(key).and_then(Value::as_bool).unwrap_or(false)
    }
}

/// AFFiNE stores an inline linked-doc reference as one space carrying the reference.
pub const LINKED_PAGE_NODE: &str = " ";

pub fn linked_page_delta(page_id: &str) -> Delta {
    let mut attrs = JsonMap::new();
    attrs.insert(
        "reference".to_owned(),
        serde_json::json!({ "type": "LinkedPage", "pageId": page_id }),
    );
    Delta {
        insert: LINKED_PAGE_NODE.to_owned(),
        attributes: Some(attrs),
    }
}

pub fn text_deltas<T: ReadTxn>(txn: &T, text: &TextRef) -> Vec<Delta> {
    let diffs: Vec<Diff<YChange>> = text.diff(txn, YChange::identity);
    diffs
        .into_iter()
        .filter_map(|d| {
            let insert = match d.insert {
                Out::Any(Any::String(s)) => s.to_string(),
                _ => return None,
            };
            let attributes = d.attributes.map(|attrs| {
                attrs
                    .iter()
                    .map(|(k, v)| (k.to_string(), any_to_json(v)))
                    .collect::<JsonMap<_, _>>()
            });
            Some(Delta {
                insert,
                attributes: attributes.filter(|a| !a.is_empty()),
            })
        })
        .collect()
}

/// Rich text of a block property (Y.Text, or a legacy plain string).
pub fn prop_deltas<T: ReadTxn>(txn: &T, map: &MapRef, key: &str) -> Option<Vec<Delta>> {
    match map.get(txn, key)? {
        Out::YText(text) => Some(text_deltas(txn, &text)),
        Out::Any(Any::String(s)) => Some(vec![Delta::plain(s.to_string())]),
        _ => None,
    }
}

pub fn deltas_to_string(deltas: &[Delta]) -> String {
    deltas.iter().map(|d| d.insert.as_str()).collect()
}

/// Append deltas to the end of a text.
///
/// Yjs extends the formatting of the preceding character to plain inserts, so every
/// run carries explicit `null`s for attributes that must not continue.
pub fn append_deltas(txn: &mut TransactionMut, text: &TextRef, deltas: &[Delta]) {
    let mut previous: Vec<String> = text
        .diff(txn, YChange::identity)
        .last()
        .and_then(|d| {
            d.attributes
                .as_ref()
                .map(|a| a.keys().map(|k| k.to_string()).collect())
        })
        .unwrap_or_default();
    for delta in deltas {
        if delta.insert.is_empty() {
            continue;
        }
        let mut attrs: HashMap<Arc<str>, Any> = delta
            .attributes
            .iter()
            .flatten()
            .map(|(k, v)| (Arc::<str>::from(k.as_str()), json_to_any(v)))
            .collect();
        for key in &previous {
            attrs.entry(Arc::from(key.as_str())).or_insert(Any::Null);
        }
        let at = text.len(txn);
        if attrs.is_empty() {
            text.insert(txn, at, &delta.insert);
        } else {
            text.insert_with_attributes(txn, at, &delta.insert, attrs);
        }
        previous = delta
            .attributes
            .iter()
            .flatten()
            .map(|(k, _)| k.clone())
            .collect();
    }
}

/// Replace the whole content of a text with `deltas`.
pub fn replace_text(txn: &mut TransactionMut, text: &TextRef, deltas: &[Delta]) {
    let len = text.len(txn);
    if len > 0 {
        text.remove_range(txn, 0, len);
    }
    append_deltas(txn, text, deltas);
}

/// Insert a new Y.Text property holding `deltas`.
pub fn set_text(txn: &mut TransactionMut, map: &MapRef, key: &str, deltas: &[Delta]) -> TextRef {
    let text = map.insert(txn, key, TextPrelim::new(""));
    append_deltas(txn, &text, deltas);
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn delta_round_trip_with_attributes() {
        let ydoc = YDoc::new();
        let root = ydoc.map("root");
        let mut txn = ydoc.doc.transact_mut();
        let mut bold = JsonMap::new();
        bold.insert("bold".into(), json!(true));
        let deltas = vec![
            Delta::plain("héllo 👋 "),
            Delta {
                insert: "world".into(),
                attributes: Some(bold),
            },
            linked_page_delta("doc1"),
        ];
        let text = set_text(&mut txn, &root, "t", &deltas);
        let back = text_deltas(&txn, &text);
        assert_eq!(back, deltas);
        assert_eq!(deltas_to_string(&back), "héllo 👋 world ");
    }

    #[test]
    fn delta_only_contains_changes() {
        let ydoc = YDoc::new();
        {
            let m = ydoc.map("meta");
            let mut txn = ydoc.doc.transact_mut();
            set_str(&mut txn, &m, "a", "1");
        }
        let snapshot = ydoc.full_b64();
        let loaded = YDoc::from_b64(&snapshot).unwrap();
        assert!(loaded.delta_b64().is_none());
        {
            let m = loaded.map("meta");
            let mut txn = loaded.doc.transact_mut();
            set_str(&mut txn, &m, "b", "2");
        }
        let delta = loaded.delta_b64().expect("changed");
        // Applying the delta to the original yields the merged state.
        let target = YDoc::from_b64(&snapshot).unwrap();
        let update = Update::decode_v1(&B64.decode(delta).unwrap()).unwrap();
        target.doc.transact_mut().apply_update(update).unwrap();
        let m = target.map("meta");
        let txn = target.doc.transact();
        assert_eq!(get_str(&txn, &m, "b").as_deref(), Some("2"));
        assert_eq!(get_str(&txn, &m, "a").as_deref(), Some("1"));
    }

    #[test]
    fn deletions_count_as_changes() {
        let ydoc = YDoc::new();
        {
            let m = ydoc.map("meta");
            let mut txn = ydoc.doc.transact_mut();
            set_str(&mut txn, &m, "a", "1");
        }
        let loaded = YDoc::from_b64(&ydoc.full_b64()).unwrap();
        {
            let m = loaded.map("meta");
            let mut txn = loaded.doc.transact_mut();
            m.remove(&mut txn, "a");
        }
        assert!(loaded.delta_b64().is_some());
    }

    #[test]
    fn root_names_lists_records() {
        let ydoc = YDoc::new();
        for name in ["x", "y"] {
            let m = ydoc.map(name);
            let mut txn = ydoc.doc.transact_mut();
            set_str(&mut txn, &m, "id", name);
        }
        let loaded = YDoc::from_b64(&ydoc.full_b64()).unwrap();
        let mut names = loaded.root_names();
        names.sort();
        assert_eq!(names, vec!["x", "y"]);
        let x = loaded.map("x");
        let txn = loaded.doc.transact();
        assert_eq!(get_str(&txn, &x, "id").as_deref(), Some("x"));
    }

    #[test]
    fn ids_have_expected_shape() {
        for _ in 0..500 {
            let id = new_id();
            assert_eq!(id.len(), 21);
            assert!(id.bytes().all(|b| ID_ALPHABET.contains(&b)));
            assert!(id.as_bytes()[0].is_ascii_alphanumeric());
        }
    }
}
