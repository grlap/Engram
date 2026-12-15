use std::collections::{HashMap, HashSet};

use super::{
    CONTROL_POLICY_OPERATION_FINGERPRINT_SCHEMA_VERSION, CONTROL_POLICY_STATE_SCHEMA_VERSION,
    CanonicalObject, Connection, ControlPolicyRecoveryFinding, ControlPolicyRecoveryReport,
    ControlPolicyUpdateReceipt, IntegrityReport, MAX_CONTROL_POLICY_OPERATION_INTENT_BYTES,
    MAX_CONTROL_POLICY_OPERATION_RESULT_BYTES, MemoryAssertionEvent, MemoryProjectionMode,
    MemoryVersion, ObjectId, ObligationRuleSetUpdateReceipt, OptionalExtension, SCHEMA_VERSION,
    Scope, SqliteStore, StoreError, StoredControlOperation, StoredControlPolicyOperation,
    Transaction, enum_name, params, validate_keyed_project_memory_shape,
};

#[cfg(test)]
mod tests;

/// Minimum maintenance SQLite page cache (256 MiB) applied for the duration of
/// `SqliteStore::verify_all()` and projection repair so multi-gigabyte stores
/// do not thrash SQLite's 2 MiB default cache. `mmap_size` is intentionally
/// left untouched so I/O errors on damaged files or failing storage remain
/// catchable SQLite errors rather than uncatchable SIGBUS /
/// `EXCEPTION_IN_PAGE_ERROR` crashes.
const DOCTOR_VERIFY_CACHE_SIZE_KIB: i64 = -262_144;

/// Upper cap for automatic maintenance SQLite page cache sizing (2 GiB on
/// 64-bit hosts, 256 MiB on 32-bit hosts). SQLite allocates cache pages lazily
/// on demand, so small databases consume only the pages they actually read
/// while multi-gigabyte stores avoid 0%-hit-rate LRU thrashing across repeated
/// index rebuilds and verification lookups.
#[cfg(target_pointer_width = "64")]
const DOCTOR_VERIFY_CACHE_MAX_KIB: i64 = -2_097_152;
#[cfg(not(target_pointer_width = "64"))]
const DOCTOR_VERIFY_CACHE_MAX_KIB: i64 = DOCTOR_VERIFY_CACHE_SIZE_KIB;

/// Shared zero-allocation JSON wire helpers matching SQLite JSON1's
/// first-key-wins selector and 1,000-level nesting depth limit (`JSON_MAX_DEPTH`).
pub(in crate::storage) mod json_wire {
    /// Bundled SQLite JSON1 maximum nesting depth (`JSON_MAX_DEPTH = 1000`).
    pub(crate) const SQLITE_JSON_MAX_DEPTH: usize = 1_000;

    /// Returns `true` if `bytes` contains a raw NUL byte, `\u0000`, a malformed
    /// `\u` escape, or any non-RFC-8259 backslash escape (such as JSON5 `\xHH`
    /// or `\'`). Valid non-NUL RFC 8259 `\uXXXX` escapes (for example `\u001b`
    /// in work titles) return `false` so unrelated string values stay on the
    /// fast path while object keys and SQL-read fields are still guarded by
    /// `first_path_raw_slice` and `has_ambiguous_json_escape_or_nul`.
    pub(crate) fn has_non_rfc_or_nul_escape(bytes: &[u8]) -> bool {
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b == 0 {
                return true;
            }
            if b == b'\\' {
                let Some(&next) = bytes.get(i + 1) else {
                    return true;
                };
                match next {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                        i += 2;
                    }
                    b'u' => {
                        let Some(hex) = bytes.get(i + 2..i + 6) else {
                            return true;
                        };
                        if !hex.iter().all(u8::is_ascii_hexdigit) || hex == b"0000" {
                            return true;
                        }
                        i += 6;
                    }
                    _ => return true,
                }
            } else {
                i += 1;
            }
        }
        false
    }

    /// Returns `true` if `bytes` contains a raw NUL byte or any backslash escape
    /// other than the basic JSON escapes (`\"`, `\\`, `\/`, `\b`, `\f`, `\n`,
    /// `\r`, `\t`). This flags `\uXXXX` (including `\u0000` NUL-truncation
    /// keys), JSON5 `\xHH` / line-continuation escapes, and raw NUL-terminated
    /// BLOBs while keeping ordinary Windows paths (`\\u...`) on the fast path.
    pub(crate) fn has_ambiguous_json_escape_or_nul(bytes: &[u8]) -> bool {
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b == 0 {
                return true;
            }
            if b == b'\\' {
                let Some(&next) = bytes.get(i + 1) else {
                    return true;
                };
                if !matches!(next, b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') {
                    return true;
                }
                i += 2;
            } else {
                i += 1;
            }
        }
        false
    }

    /// Returns `true` if `bytes` has balanced JSON container delimiters whose
    /// nesting depth never exceeds SQLite JSON1's `JSON_MAX_DEPTH` (1,000).
    pub(crate) fn depth_within_sqlite_limit(bytes: &[u8]) -> bool {
        let mut depth = 0_usize;
        let mut in_string = false;
        let mut escaped = false;
        for &b in bytes {
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
            } else {
                match b {
                    b'"' => in_string = true,
                    b'{' | b'[' => {
                        depth += 1;
                        if depth > SQLITE_JSON_MAX_DEPTH {
                            return false;
                        }
                    }
                    b'}' | b']' => {
                        if depth == 0 {
                            return false;
                        }
                        depth -= 1;
                    }
                    _ => {}
                }
            }
        }
        !in_string && depth == 0
    }

    fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        i
    }

    fn scan_string_end(bytes: &[u8], start_quote: usize) -> Option<(usize, bool)> {
        if bytes.get(start_quote) != Some(&b'"') {
            return None;
        }
        let mut i = start_quote + 1;
        let mut has_escape = false;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => {
                    has_escape = true;
                    i += 2;
                }
                b'"' => return Some((i + 1, has_escape)),
                _ => i += 1,
            }
        }
        None
    }

    fn scan_value_end(bytes: &[u8], start: usize) -> Option<usize> {
        let first = *bytes.get(start)?;
        match first {
            b'"' => scan_string_end(bytes, start).map(|(end, _)| end),
            b'{' | b'[' => {
                let mut i = start;
                let mut depth = 0_usize;
                let mut in_string = false;
                let mut escaped = false;
                while i < bytes.len() {
                    let b = bytes[i];
                    if in_string {
                        if escaped {
                            escaped = false;
                        } else if b == b'\\' {
                            escaped = true;
                        } else if b == b'"' {
                            in_string = false;
                        }
                    } else {
                        match b {
                            b'"' => in_string = true,
                            b'{' | b'[' => {
                                depth += 1;
                                if depth > SQLITE_JSON_MAX_DEPTH {
                                    return None;
                                }
                            }
                            b'}' | b']' => {
                                depth -= 1;
                                if depth == 0 {
                                    return Some(i + 1);
                                }
                            }
                            _ => {}
                        }
                    }
                    i += 1;
                }
                None
            }
            _ => {
                let mut i = start;
                while i < bytes.len()
                    && !matches!(bytes[i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
                {
                    i += 1;
                }
                (i > start).then_some(i)
            }
        }
    }

    /// Navigates `bytes` along `path` using first-key-wins semantics matching
    /// SQLite `json_extract`. Returns:
    /// - `Ok(Some(raw))`: exact raw JSON slice of the first matching value
    /// - `Ok(None)`: path cleanly absent or parent is not an object
    /// - `Err(())`: depth exceeds SQLite's limit, an inspected object key
    ///   contains a backslash escape, or syntax is malformed (caller should
    ///   fall back to SQLite).
    pub(crate) fn first_path_raw_slice<'a>(
        bytes: &'a [u8],
        path: &[&str],
    ) -> Result<Option<&'a [u8]>, ()> {
        if !depth_within_sqlite_limit(bytes) {
            return Err(());
        }
        let start = skip_ws(bytes, 0);
        let end = scan_value_end(bytes, start).ok_or(())?;
        if skip_ws(bytes, end) != bytes.len() {
            return Err(());
        }
        let mut cur = &bytes[start..end];
        for &segment in path {
            if cur.first() != Some(&b'{') {
                return Ok(None);
            }
            let mut i = skip_ws(cur, 1);
            if cur.get(i) == Some(&b'}') {
                return Ok(None);
            }
            let mut found = None;
            loop {
                let (key_end, has_escape) = scan_string_end(cur, i).ok_or(())?;
                if has_escape {
                    return Err(());
                }
                let key_bytes = &cur[i + 1..key_end - 1];
                i = skip_ws(cur, key_end);
                if cur.get(i) != Some(&b':') {
                    return Err(());
                }
                i = skip_ws(cur, i + 1);
                let val_end = scan_value_end(cur, i).ok_or(())?;
                if key_bytes == segment.as_bytes() {
                    found = Some(&cur[i..val_end]);
                    break;
                }
                i = skip_ws(cur, val_end);
                match cur.get(i) {
                    Some(&b',') => {
                        i = skip_ws(cur, i + 1);
                    }
                    Some(&b'}') => break,
                    _ => return Err(()),
                }
            }
            match found {
                Some(next) => cur = next,
                None => return Ok(None),
            }
        }
        Ok(Some(cur))
    }

    /// Returns `true` iff `bytes` is within SQLite JSON1's depth limit and the
    /// first-key-wins raw JSON value at `path` is an unescaped JSON string
    /// matching `expected` byte-for-byte.
    pub(crate) fn raw_string_equals(bytes: &[u8], path: &[&str], expected: &str) -> bool {
        let Ok(Some(raw)) = first_path_raw_slice(bytes, path) else {
            return false;
        };
        raw.len() == expected.len() + 2
            && raw.first() == Some(&b'"')
            && raw.last() == Some(&b'"')
            && &raw[1..raw.len() - 1] == expected.as_bytes()
    }

    /// Returns `true` iff `bytes` is within SQLite JSON1's depth limit and the
    /// first-key-wins raw JSON value at `path` equals `expected` byte-for-byte.
    pub(crate) fn raw_slice_equals(bytes: &[u8], path: &[&str], expected: &[u8]) -> bool {
        matches!(first_path_raw_slice(bytes, path), Ok(Some(raw)) if raw == expected)
    }

    /// Returns `true` iff `bytes` is within SQLite JSON1's depth limit and the
    /// first-key-wins raw JSON value at `path` is a canonical base-10 integer
    /// matching `expected`.
    pub(crate) fn raw_i64_equals(bytes: &[u8], path: &[&str], expected: i64) -> bool {
        let mut buf = [0_u8; 24];
        let text = {
            use std::io::Write;
            let mut cursor = std::io::Cursor::new(&mut buf[..]);
            if write!(cursor, "{expected}").is_err() {
                return false;
            }
            let len = usize::try_from(cursor.position()).unwrap_or(0);
            &buf[..len]
        };
        raw_slice_equals(bytes, path, text)
    }

    /// Returns `true` iff `bytes` is within SQLite JSON1's depth limit and the
    /// first-key-wins raw JSON value at `path` is the exact JSON boolean literal
    /// (`true` or `false`) matching `expected`.
    pub(crate) fn raw_bool_equals(bytes: &[u8], path: &[&str], expected: bool) -> bool {
        raw_slice_equals(bytes, path, if expected { b"true" } else { b"false" })
    }

    /// Returns `true` iff `bytes` is within SQLite JSON1's depth limit, the
    /// first-key-wins raw JSON string at `path` contains no ambiguous escapes
    /// or NUL bytes, and it decodes to `expected`. Unlike `raw_string_equals`,
    /// this handles ordinary JSON escapes such as `\\` in Windows paths, and
    /// unrelated `\uXXXX` escapes elsewhere in `bytes` do not force fallback.
    pub(crate) fn raw_decoded_string_equals(bytes: &[u8], path: &[&str], expected: &str) -> bool {
        let Ok(Some(raw)) = first_path_raw_slice(bytes, path) else {
            return false;
        };
        raw.first() == Some(&b'"')
            && !has_ambiguous_json_escape_or_nul(raw)
            && serde_json::from_slice::<String>(raw).ok().as_deref() == Some(expected)
    }
}

/// Type alias for pre-indexed `(run_id, triggering_observation_id) -> obligation ids`.
pub(super) type OpenedObligationsIndex =
    HashMap<(crate::domain::WorkRunId, ObjectId), Vec<ObjectId>>;

/// Compact work-scoped memory-version anchor extracted during the single-pass
/// `objects` scan so `verify_anchored_memory_feeds` never retains full memory
/// bodies in heap memory.
pub(super) enum AnchoredMemoryRecord {
    Invalid(String),
    Work {
        id: ObjectId,
        project: crate::domain::ProjectId,
        work: crate::domain::WorkId,
    },
}

impl AnchoredMemoryRecord {
    fn id_str(&self) -> &str {
        match self {
            Self::Invalid(id) => id.as_str(),
            Self::Work { id, .. } => id.as_str(),
        }
    }
}

/// Exact classification of `SOURCE_RECORD_SQL AND SOURCE_CHANGED_SQL` captured
/// during the single-pass `objects` scan. Any row that was not unambiguously
/// classified (e.g. invalid JSON or `work_feed_entries.object_kind` mismatching
/// `objects.object_kind`) falls back to SQL evaluation for that single row.
#[derive(Default)]
pub(super) struct SourceChangedIndex {
    execution_obs_seen: HashSet<String>,
    execution_obs_changed: HashSet<String>,
    unadmitted_obs_seen: HashSet<String>,
    unadmitted_obs_changed: HashSet<String>,
}

impl SourceChangedIndex {
    fn record_execution_observation(&mut self, id: &str, bytes: &[u8]) {
        if let Some(changed) = first_top_level_source_changed(bytes) {
            self.execution_obs_seen.insert(id.to_owned());
            if changed {
                self.execution_obs_changed.insert(id.to_owned());
            }
        }
    }

    fn record_unadmitted_observation(&mut self, id: &str, bytes: &[u8]) {
        if let Some(changed) = first_top_level_unadmitted_source_change(bytes) {
            self.unadmitted_obs_seen.insert(id.to_owned());
            if changed {
                self.unadmitted_obs_changed.insert(id.to_owned());
            }
        }
    }

    /// Evaluates `SOURCE_RECORD_SQL AND SOURCE_CHANGED_SQL` for one
    /// `run_execution` feed entry, using the precomputed index when the row's
    /// `objects.object_kind` matched `entry_kind` and was unambiguously parsed,
    /// or falling back to SQL for that single row otherwise.
    pub(super) fn matches_feed_entry(
        &self,
        connection: &Connection,
        entry_kind: &str,
        object_id: &str,
    ) -> Result<bool, StoreError> {
        match entry_kind {
            "execution_observation" if self.execution_obs_seen.contains(object_id) => {
                Ok(self.execution_obs_changed.contains(object_id))
            }
            "unadmitted_execution_observation" if self.unadmitted_obs_seen.contains(object_id) => {
                Ok(self.unadmitted_obs_changed.contains(object_id))
            }
            _ => {
                let mut statement = connection.prepare_cached(&format!(
                    "SELECT EXISTS(
                         SELECT 1
                         FROM (SELECT ?1 AS object_kind) entry
                         JOIN objects object ON object.object_id = ?2
                         WHERE {} AND {}
                     )",
                    super::work::SOURCE_RECORD_SQL,
                    super::work::SOURCE_CHANGED_SQL
                ))?;
                let matched: bool =
                    statement.query_row(params![entry_kind, object_id], |row| row.get(0))?;
                Ok(matched)
            }
        }
    }
}

/// Parses the first top-level `"source_changed"` field from JSON bytes without
/// allocating a DOM tree, matching SQLite's `json_extract(doc, '$.source_changed') = 1`
/// (first key wins on duplicates, boolean `true`, integer `1`, or real `1.0`,
/// and SQLite JSON1's 1,000-level nesting limit).
/// Returns `None` if the bytes are outside SQLite's parser limits or not a valid JSON object.
fn first_top_level_source_changed(bytes: &[u8]) -> Option<bool> {
    use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};

    struct FlagValue(bool);
    impl<'de> serde::Deserialize<'de> for FlagValue {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct FlagVisitor;
            impl<'de> Visitor<'de> for FlagVisitor {
                type Value = FlagValue;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any JSON value")
                }
                fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                    Ok(FlagValue(v))
                }
                fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                    Ok(FlagValue(v == 1))
                }
                fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                    Ok(FlagValue(v == 1))
                }
                fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                    Ok(FlagValue(v.to_bits() == 1.0_f64.to_bits()))
                }
                fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(FlagValue(false))
                }
                fn visit_none<E>(self) -> Result<Self::Value, E> {
                    Ok(FlagValue(false))
                }
                fn visit_unit<E>(self) -> Result<Self::Value, E> {
                    Ok(FlagValue(false))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(FlagValue(false))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(FlagValue(false))
                }
            }
            deserializer.deserialize_any(FlagVisitor)
        }
    }

    struct RootVisitor;
    impl<'de> Visitor<'de> for RootVisitor {
        type Value = Option<bool>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut first: Option<bool> = None;
            while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                if first.is_none() && key == "source_changed" {
                    first = Some(map.next_value::<FlagValue>()?.0);
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(Some(first.unwrap_or(false)))
        }
    }

    if !json_wire::depth_within_sqlite_limit(bytes)
        || json_wire::has_ambiguous_json_escape_or_nul(bytes)
    {
        return None;
    }
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let result = de.deserialize_map(RootVisitor).ok().flatten()?;
    de.end().ok()?;
    Some(result)
}

/// Parses the first top-level `"accounting"` object's first `"kind"` field
/// without allocating a DOM tree, matching SQLite's
/// `json_extract(doc, '$.accounting.kind') = 'source_change'`.
fn first_top_level_unadmitted_source_change(bytes: &[u8]) -> Option<bool> {
    use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};

    struct AccountingValue(bool);
    impl<'de> serde::Deserialize<'de> for AccountingValue {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct AccountingVisitor;
            impl<'de> Visitor<'de> for AccountingVisitor {
                type Value = AccountingValue;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any JSON value")
                }
                fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(AccountingValue(false))
                }
                fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(AccountingValue(false))
                }
                fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(AccountingValue(false))
                }
                fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(AccountingValue(false))
                }
                fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(AccountingValue(false))
                }
                fn visit_none<E>(self) -> Result<Self::Value, E> {
                    Ok(AccountingValue(false))
                }
                fn visit_unit<E>(self) -> Result<Self::Value, E> {
                    Ok(AccountingValue(false))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(AccountingValue(false))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut first: Option<bool> = None;
                    while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                        if first.is_none() && key == "kind" {
                            let val: Option<std::borrow::Cow<'de, str>> =
                                map.next_value::<KindStr>()?.0;
                            first = Some(val.as_deref() == Some("source_change"));
                        } else {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                    Ok(AccountingValue(first.unwrap_or(false)))
                }
            }
            deserializer.deserialize_any(AccountingVisitor)
        }
    }

    struct KindStr<'de>(Option<std::borrow::Cow<'de, str>>);
    impl<'de> serde::Deserialize<'de> for KindStr<'de> {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct StrVisitor;
            impl<'de> Visitor<'de> for StrVisitor {
                type Value = KindStr<'de>;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any JSON value")
                }
                fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
                    Ok(KindStr(Some(std::borrow::Cow::Borrowed(v))))
                }
                fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(KindStr(Some(std::borrow::Cow::Owned(v.to_owned()))))
                }
                fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(KindStr(None))
                }
                fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(KindStr(None))
                }
                fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(KindStr(None))
                }
                fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(KindStr(None))
                }
                fn visit_none<E>(self) -> Result<Self::Value, E> {
                    Ok(KindStr(None))
                }
                fn visit_unit<E>(self) -> Result<Self::Value, E> {
                    Ok(KindStr(None))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(KindStr(None))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(KindStr(None))
                }
            }
            deserializer.deserialize_any(StrVisitor)
        }
    }

    struct RootVisitor;
    impl<'de> Visitor<'de> for RootVisitor {
        type Value = Option<bool>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut first: Option<bool> = None;
            while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                if first.is_none() && key == "accounting" {
                    first = Some(map.next_value::<AccountingValue>()?.0);
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(Some(first.unwrap_or(false)))
        }
    }

    if !json_wire::depth_within_sqlite_limit(bytes)
        || json_wire::has_ambiguous_json_escape_or_nul(bytes)
    {
        return None;
    }
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let result = de.deserialize_map(RootVisitor).ok().flatten()?;
    de.end().ok()?;
    Some(result)
}

/// Single-pass `objects` inventory collected during `SqliteStore::verify_all()`
/// so downstream integrity checks reuse the initial sequential scan rather than
/// rescanning `objects` repeatedly without an `object_kind` index. Retains only
/// object IDs and compact extracted facts — never full object bodies.
pub(super) struct DoctorObjectInventory {
    pub(super) work_restored_records: Vec<String>,
    pub(super) work_obligations: Vec<String>,
    pub(super) work_obligation_resolutions: Vec<String>,
    pub(super) work_restored_evidence: Vec<String>,
    pub(super) anchored_memory_versions: Vec<AnchoredMemoryRecord>,
    pub(super) graph_snapshot_saved_ids: Vec<String>,
    pub(super) graph_snapshot_loaded_ids: Vec<String>,
    pub(super) evidence_manifest_count: usize,
    pub(super) feed_required_objects: Vec<(&'static str, String)>,
    pub(super) raw_occurrence_watch_ids: HashSet<String>,
    pub(super) completion_reported_events: Option<Vec<(String, String)>>,
    pub(super) imported_evidence_ids: HashSet<String>,
    pub(super) opened_obligations: Option<OpenedObligationsIndex>,
    pub(super) source_changed: SourceChangedIndex,
    ids_by_kind: HashMap<String, Vec<String>>,
    work_obligation_triggers: HashMap<String, ObjectId>,
    canonical_imported_originals: Option<HashSet<String>>,
}

impl DoctorObjectInventory {
    pub(super) fn new(imported_evidence_ids: HashSet<String>) -> Self {
        Self {
            work_restored_records: Vec::new(),
            work_obligations: Vec::new(),
            work_obligation_resolutions: Vec::new(),
            work_restored_evidence: Vec::new(),
            anchored_memory_versions: Vec::new(),
            graph_snapshot_saved_ids: Vec::new(),
            graph_snapshot_loaded_ids: Vec::new(),
            evidence_manifest_count: 0,
            feed_required_objects: Vec::new(),
            raw_occurrence_watch_ids: HashSet::new(),
            completion_reported_events: Some(Vec::new()),
            imported_evidence_ids,
            opened_obligations: None,
            source_changed: SourceChangedIndex::default(),
            ids_by_kind: HashMap::new(),
            work_obligation_triggers: HashMap::new(),
            canonical_imported_originals: Some(HashSet::new()),
        }
    }

    pub(super) fn ids_by_kind(&self, kind: &str) -> &[String] {
        self.ids_by_kind.get(kind).map_or(&[], Vec::as_slice)
    }

    pub(super) fn canonical_imported_originals(&self) -> Option<&HashSet<String>> {
        self.canonical_imported_originals.as_ref()
    }

    fn note_invalid_object(&mut self, kind: &str) {
        match kind {
            "work_event" => self.completion_reported_events = None,
            "task_sync_evidence_admission" => self.canonical_imported_originals = None,
            _ => {}
        }
    }

    pub(super) fn record(&mut self, id: &str, kind: &str, bytes: &[u8]) {
        if let Some(static_kind) = work_feed_required_object_kind(kind) {
            self.feed_required_objects
                .push((static_kind, id.to_owned()));
        }
        if matches!(
            kind,
            "memory_version"
                | "memory_assertion_event"
                | crate::domain::REMOTE_VERIFICATION_ASSOCIATION_KIND
        ) {
            self.raw_occurrence_watch_ids.insert(id.to_owned());
        }
        if kind == "task_sync_evidence_pack_manifest" {
            self.evidence_manifest_count += 1;
        } else if kind.starts_with("task_sync_")
            || matches!(
                kind,
                "remote_terminal_origin"
                    | "remote_verification_association"
                    | "imported_evidence_consumption"
                    | "work_observation"
            )
        {
            self.ids_by_kind
                .entry(kind.to_owned())
                .or_default()
                .push(id.to_owned());
        }
        match kind {
            "work_restored_record" => self.work_restored_records.push(id.to_owned()),
            "work_obligation" => {
                self.work_obligations.push(id.to_owned());
                if !json_wire::has_ambiguous_json_escape_or_nul(bytes)
                    && serde_json::from_slice::<serde::de::IgnoredAny>(bytes).is_ok()
                    && let Ok(Some(raw_trigger)) =
                        json_wire::first_path_raw_slice(bytes, &["triggering_observation"])
                    && let Ok(trigger_str) = serde_json::from_slice::<String>(raw_trigger)
                    && let Some(trigger) = ObjectId::from_stored(trigger_str)
                {
                    self.work_obligation_triggers.insert(id.to_owned(), trigger);
                }
            }
            "work_obligation_resolution" => self.work_obligation_resolutions.push(id.to_owned()),
            "work_restored_evidence" => self.work_restored_evidence.push(id.to_owned()),
            "memory_version" => {
                if !self.imported_evidence_ids.contains(id) {
                    let Some(hash) = ObjectId::from_stored(id.to_owned()) else {
                        self.anchored_memory_versions
                            .push(AnchoredMemoryRecord::Invalid(id.to_owned()));
                        return;
                    };
                    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
                        self.anchored_memory_versions
                            .push(AnchoredMemoryRecord::Invalid(id.to_owned()));
                        return;
                    };
                    if value
                        .get("schema_version")
                        .and_then(serde_json::Value::as_u64)
                        != Some(u64::from(SCHEMA_VERSION))
                    {
                        return;
                    }
                    if let Ok(MemoryVersion {
                        scope: Scope::Work { project, work },
                        ..
                    }) = serde_json::from_slice::<MemoryVersion>(bytes)
                    {
                        self.anchored_memory_versions
                            .push(AnchoredMemoryRecord::Work {
                                id: hash,
                                project,
                                work,
                            });
                    }
                }
            }
            "work_graph_snapshot_saved" => self.graph_snapshot_saved_ids.push(id.to_owned()),
            "work_graph_snapshot_loaded" => self.graph_snapshot_loaded_ids.push(id.to_owned()),
            "execution_observation" => {
                self.source_changed.record_execution_observation(id, bytes);
            }
            "unadmitted_execution_observation" => {
                self.source_changed.record_unadmitted_observation(id, bytes);
            }
            "work_event" => {
                if self.completion_reported_events.is_none() {
                    return;
                }
                if !json_wire::depth_within_sqlite_limit(bytes)
                    || json_wire::has_ambiguous_json_escape_or_nul(bytes)
                {
                    self.completion_reported_events = None;
                    return;
                }
                if bytes
                    .windows(b"completion_reported".len())
                    .any(|window| window == b"completion_reported")
                {
                    if serde_json::from_slice::<serde::de::IgnoredAny>(bytes).is_err() {
                        self.completion_reported_events = None;
                        return;
                    }
                    match json_wire::first_path_raw_slice(bytes, &["transition", "kind"]) {
                        Ok(Some(kind_raw)) => {
                            if serde_json::from_slice::<String>(kind_raw).ok().as_deref()
                                == Some("completion_reported")
                            {
                                match json_wire::first_path_raw_slice(
                                    bytes,
                                    &["transition", "record"],
                                ) {
                                    Ok(Some(rec_raw)) => {
                                        if let Ok(record) =
                                            serde_json::from_slice::<String>(rec_raw)
                                        {
                                            if let Some(events) =
                                                &mut self.completion_reported_events
                                            {
                                                events.push((id.to_owned(), record));
                                            }
                                        } else {
                                            // Non-string record value diverges from SQL row.get::<String>;
                                            // fall back to SQL for seed_restored_projection_expectations.
                                            self.completion_reported_events = None;
                                        }
                                    }
                                    _ => {
                                        self.completion_reported_events = None;
                                    }
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(()) => {
                            self.completion_reported_events = None;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn finish(&mut self, connection: &Connection) -> Result<(), StoreError> {
        self.work_restored_records.sort();
        self.work_obligations.sort();
        self.work_obligation_resolutions.sort();
        self.work_restored_evidence.sort();
        self.anchored_memory_versions
            .sort_by(|a, b| a.id_str().cmp(b.id_str()));
        self.graph_snapshot_saved_ids.sort();
        self.graph_snapshot_loaded_ids.sort();
        self.feed_required_objects
            .sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));
        for ids in self.ids_by_kind.values_mut() {
            ids.sort();
        }
        let admission_ids = self
            .ids_by_kind
            .get("task_sync_evidence_admission")
            .map_or(&[][..], Vec::as_slice);
        if !admission_ids.is_empty()
            && let Some(imported_set) = &mut self.canonical_imported_originals
        {
            let mut lookup =
                connection.prepare("SELECT canonical_json FROM objects WHERE object_id = ?1")?;
            let mut faithful = true;
            for id in admission_ids {
                let bytes: Vec<u8> = lookup.query_row([id.as_str()], |row| row.get(0))?;
                if json_wire::has_ambiguous_json_escape_or_nul(&bytes)
                    || serde_json::from_slice::<serde::de::IgnoredAny>(&bytes).is_err()
                {
                    faithful = false;
                    break;
                }
                match json_wire::first_path_raw_slice(&bytes, &["imported_objects"]) {
                    Ok(Some(raw_array)) => {
                        if let Ok(items) =
                            serde_json::from_slice::<Vec<serde_json::Value>>(raw_array)
                        {
                            for item in items {
                                if let Some(imported_id) = item.as_str() {
                                    imported_set.insert(imported_id.to_owned());
                                }
                            }
                        } else {
                            faithful = false;
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(()) => {
                        faithful = false;
                        break;
                    }
                }
            }
            if !faithful {
                self.canonical_imported_originals = None;
            }
        }
        let mut statement = connection.prepare(
            "SELECT feed_id, object_id
             FROM work_feed_entries
             WHERE feed_kind = 'run_execution'
               AND object_kind = 'work_obligation'
             ORDER BY feed_id, position",
        )?;
        let mut rows = statement.query([])?;
        let mut index: OpenedObligationsIndex = HashMap::new();
        let mut faithful = true;
        while let Some(row) = rows.next()? {
            let (
                rusqlite::types::ValueRef::Text(run_bytes),
                rusqlite::types::ValueRef::Text(ob_bytes),
            ) = (row.get_ref(0)?, row.get_ref(1)?)
            else {
                faithful = false;
                break;
            };
            let (Ok(stored_run_id), Ok(stored_obligation_id)) = (
                std::str::from_utf8(run_bytes),
                std::str::from_utf8(ob_bytes),
            ) else {
                faithful = false;
                break;
            };
            let Some(trigger) = self.work_obligation_triggers.get(stored_obligation_id) else {
                faithful = false;
                break;
            };
            let Ok(parsed_uuid) = uuid::Uuid::parse_str(stored_run_id) else {
                faithful = false;
                break;
            };
            if parsed_uuid.to_string() != stored_run_id {
                faithful = false;
                break;
            }
            let Some(obligation_id) = ObjectId::from_stored(stored_obligation_id.to_owned()) else {
                faithful = false;
                break;
            };
            index
                .entry((crate::domain::WorkRunId(parsed_uuid), trigger.clone()))
                .or_default()
                .push(obligation_id);
        }
        self.opened_obligations = faithful.then_some(index);
        self.work_obligation_triggers.clear();
        self.work_obligation_triggers.shrink_to_fit();
        Ok(())
    }
}

pub(super) fn work_feed_required_object_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "work_event" => Some("work_event"),
        "work_checkpoint" => Some("work_checkpoint"),
        "work_evidence" => Some("work_evidence"),
        "work_restored_evidence" => Some("work_restored_evidence"),
        "work_observation" => Some("work_observation"),
        "work_source_proposal" => Some("work_source_proposal"),
        "verification_evidence" => Some("verification_evidence"),
        "environment_evidence" => Some("environment_evidence"),
        "imported_evidence_consumption" => Some("imported_evidence_consumption"),
        "named_root_binding" => Some("named_root_binding"),
        "registered_host_run" => Some("registered_host_run"),
        "remote_terminal_origin" => Some("remote_terminal_origin"),
        "remote_verification_association" => Some("remote_verification_association"),
        "work_obligation" => Some("work_obligation"),
        "work_obligation_resolution" => Some("work_obligation_resolution"),
        "unadmitted_execution_observation" => Some("unadmitted_execution_observation"),
        "task_sync_import_planning" => Some("task_sync_import_planning"),
        "task_sync_shared_disposal_admission" => Some("task_sync_shared_disposal_admission"),
        "task_sync_producing_origin" => Some("task_sync_producing_origin"),
        "task_sync_origin_recovery" => Some("task_sync_origin_recovery"),
        "task_sync_reconciliation_hold" => Some("task_sync_reconciliation_hold"),
        "task_sync_shared_import_version" => Some("task_sync_shared_import_version"),
        _ => None,
    }
}

pub(in crate::storage) fn maintenance_cache_size_kib_for_db_bytes(db_bytes: i64) -> i64 {
    let db_kib = db_bytes.max(0).saturating_add(1023) / 1024;
    let min_kib = DOCTOR_VERIFY_CACHE_SIZE_KIB.saturating_neg();
    let max_kib = DOCTOR_VERIFY_CACHE_MAX_KIB.saturating_neg();
    -db_kib.clamp(min_kib, max_kib)
}

/// Computes the replacement `PRAGMA main.cache_size` value when the current
/// setting is below the maintenance target for a database of `page_count` pages
/// of `page_size` bytes.
///
/// Negative values (SQLite KiB units) are compared and raised in negative KiB
/// units, where SQLite divides by `page_size + per-page metadata`. Positive
/// values (explicit SQLite page counts) are compared and raised in positive
/// page counts (`target_bytes / page_size`), guaranteeing that a caller's
/// positive page-count limit is never lowered by SQLite's per-page overhead.
fn maintenance_cache_target(current: i64, page_size: i64, page_count: i64) -> Option<i64> {
    let safe_page_size = page_size.max(0);
    let db_bytes = page_count.max(0).saturating_mul(safe_page_size);
    let target_kib = maintenance_cache_size_kib_for_db_bytes(db_bytes);
    if current > 0 && safe_page_size > 0 {
        let target_bytes = target_kib.saturating_neg().saturating_mul(1024);
        let target_pages = (target_bytes / safe_page_size).max(1);
        (current < target_pages).then_some(target_pages)
    } else if current <= 0 {
        // Both `current` and `target_kib` are non-positive (0 means 0 pages,
        // negative means KiB); more negative strictly increases capacity.
        (current > target_kib).then_some(target_kib)
    } else {
        None
    }
}

pub(in crate::storage) fn apply_maintenance_cache_size(
    connection: &Connection,
) -> Result<Option<i64>, StoreError> {
    let main = Some("main");
    let current: i64 = connection.pragma_query_value(main, "cache_size", |row| row.get(0))?;
    let page_size: i64 = connection.pragma_query_value(main, "page_size", |row| row.get(0))?;
    let page_count: i64 = connection.pragma_query_value(main, "page_count", |row| row.get(0))?;
    if let Some(target) = maintenance_cache_target(current, page_size, page_count) {
        connection.pragma_update(main, "cache_size", target)?;
        Ok(Some(current))
    } else {
        Ok(None)
    }
}

struct MaintenanceCacheGuard<'a> {
    connection: &'a Connection,
    previous_cache_size: Option<i64>,
}

impl<'a> MaintenanceCacheGuard<'a> {
    fn enter(connection: &'a Connection) -> Result<Self, StoreError> {
        let previous_cache_size = apply_maintenance_cache_size(connection)?;
        Ok(Self {
            connection,
            previous_cache_size,
        })
    }
}

impl Drop for MaintenanceCacheGuard<'_> {
    fn drop(&mut self) {
        if let Some(previous) = self.previous_cache_size {
            let _ = self
                .connection
                .pragma_update(Some("main"), "cache_size", previous);
        }
    }
}

fn load_imported_evidence_ids_on(connection: &Connection) -> Result<HashSet<String>, StoreError> {
    let mut statement =
        connection.prepare("SELECT object_id FROM work_task_sync_evidence_imported")?;
    let mut rows = statement.query([])?;
    let mut ids = HashSet::new();
    while let Some(row) = rows.next()? {
        if let rusqlite::types::ValueRef::Text(bytes) = row.get_ref(0)?
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            ids.insert(text.to_owned());
        }
    }
    Ok(ids)
}

fn verification_evidence_shape_failure(bytes: &[u8]) -> Option<String> {
    serde_json::from_slice::<crate::domain::VerificationEvidence>(bytes)
        .err()
        .map(|error| super::undecodable_json_reason(&error))
}

pub(super) fn collect_verification_evidence_census_on(
    connection: &Connection,
) -> Result<(usize, Vec<String>), StoreError> {
    let mut statement = connection.prepare(
        "SELECT object_id, canonical_json FROM objects WHERE object_kind = 'verification_evidence' ORDER BY object_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    let mut checked = 0;
    let mut invalid = Vec::new();
    for row in rows {
        let (id, bytes) = row?;
        checked += 1;
        if let Some(reason) = verification_evidence_shape_failure(&bytes) {
            invalid.push(format!("verification_evidence:{id}:{reason}"));
        }
    }
    Ok((checked, invalid))
}

pub(super) fn census_verification_evidence_on(
    connection: &Connection,
) -> Result<usize, StoreError> {
    let (checked, invalid) = collect_verification_evidence_census_on(connection)?;
    if !invalid.is_empty() {
        return Err(StoreError::InvalidControlProjection(invalid.join("; ")));
    }
    Ok(checked)
}

impl SqliteStore {
    /// Verifies stored records, audit bindings and mutable projections in one
    /// read transaction. Each record must carry a well-formed id and decode as
    /// JSON; nothing re-derives an id from bytes, and no check enforces
    /// store-wide that a stored body is in canonical form. Reuses an existing caller-owned transaction/savepoint.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when SQLite cannot scan the object table.
    #[allow(
        clippy::too_many_lines,
        reason = "the integrity scanner enumerates every canonical and operational control tier"
    )]
    pub fn verify_all(&self) -> Result<IntegrityReport, StoreError> {
        // Keep canonical scans and mutable projections on the same read cut.
        // An embedding caller's transaction or savepoint remains caller-owned.
        if self.connection.is_autocommit() {
            let snapshot = self.connection.unchecked_transaction()?;
            let report = self.verify_all()?;
            snapshot.commit()?;
            return Ok(report);
        }
        let _cache_guard = MaintenanceCacheGuard::enter(&self.connection)?;
        let _origin_scope = super::work::task_sync::enter_origin_scope(&self.connection)?;
        let imported_evidence_ids = load_imported_evidence_ids_on(&self.connection)?;
        let mut inventory = DoctorObjectInventory::new(imported_evidence_ids);
        // Scan `objects` in physical rowid order (sequential B-tree scan)
        // instead of `ORDER BY object_id`, which walks `sqlite_autoindex_objects_1`
        // in random SHA-256 order and performs O(N) random rowid lookups across
        // multi-GB stores. Collected findings and inventory lists are sorted
        // afterward so report order remains deterministic.
        let mut statement = self
            .connection
            .prepare("SELECT object_id, canonical_json, object_kind FROM objects")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;

        let mut report = IntegrityReport::default();
        for row in rows {
            let (stored_hash, bytes, kind) = row?;
            inventory.record(&stored_hash, &kind, &bytes);
            if kind == "verification_evidence"
                && let Some(reason) = verification_evidence_shape_failure(&bytes)
            {
                report
                    .invalid_control_records
                    .push(format!("verification_evidence:{stored_hash}:{reason}"));
            }
            report.checked_objects += 1;
            let valid = ObjectId::from_stored(stored_hash.clone())
                .is_some_and(|expected| CanonicalObject::stored(&expected, bytes).is_ok());
            if !valid {
                inventory.note_invalid_object(&kind);
                report.invalid_objects.push(stored_hash);
            }
        }
        drop(statement);
        report.invalid_objects.sort();
        report.invalid_control_records.sort();
        inventory.finish(&self.connection)?;
        report.snapshot =
            Self::read_integrity_snapshot_on(&self.connection, Some(report.checked_objects))?;
        Self::verify_memory_head_projections_on(
            &self.connection,
            &mut report.checked_objects,
            &mut report.invalid_objects,
        )?;
        Self::verify_object_fts_on(
            &self.connection,
            &mut report.checked_objects,
            &mut report.invalid_objects,
        )?;
        Self::verify_project_memory_heads_on(
            &self.connection,
            &mut report.checked_objects,
            &mut report.invalid_objects,
        )?;
        Self::verify_project_memory_state_on(
            &self.connection,
            &mut report.checked_objects,
            &mut report.invalid_objects,
        )?;
        Self::verify_project_memory_retiring_targets_on(
            &self.connection,
            &mut report.checked_objects,
            &mut report.invalid_objects,
        )?;

        Self::verify_control_policy_records_on(&self.connection, &mut report)?;

        let mut operation_statement = self.connection.prepare(
            "SELECT sequence, session_id, operation, idempotency_key,
                    intent_hash, intent_json, result_json
             FROM control_operation_results ORDER BY sequence",
        )?;
        let operation_rows = operation_statement.query_map([], |row| {
            Ok(StoredControlOperation {
                sequence: row.get(0)?,
                session_id: row.get(1)?,
                operation: row.get(2)?,
                idempotency_key: row.get(3)?,
                intent_hash: row.get(4)?,
                intent_json: row.get(5)?,
                result_json: row.get(6)?,
            })
        })?;
        for row in operation_rows {
            let stored = row?;
            report.checked_control_records += 1;
            if Self::verify_control_operation_with_obligations(
                &self.connection,
                &stored,
                inventory.opened_obligations.as_ref(),
            )
            .is_err()
            {
                report
                    .invalid_control_records
                    .push(format!("control_operation:{}", stored.sequence));
            }
        }
        let mut policy_operation_statement = self.connection.prepare(
            "SELECT sequence, operation, idempotency_key, intent_hash, intent_json,
                    result_json
             FROM control_policy_operation_results ORDER BY sequence",
        )?;
        let policy_operation_rows = policy_operation_statement.query_map([], |row| {
            Ok(StoredControlPolicyOperation {
                sequence: row.get(0)?,
                operation: row.get(1)?,
                idempotency_key: row.get(2)?,
                intent_hash: row.get(3)?,
                intent_json: row.get(4)?,
                result_json: row.get(5)?,
            })
        })?;
        for row in policy_operation_rows {
            let stored = row?;
            report.checked_control_records += 1;
            if Self::verify_control_policy_operation(&stored).is_err() {
                report
                    .invalid_control_records
                    .push(format!("control_policy_operation:{}", stored.sequence));
            }
        }
        let (checked_work_records, invalid_work_records) =
            self.verify_work_projections_with_inventory(&inventory)?;
        report.checked_work_records = checked_work_records;
        report.invalid_work_records = invalid_work_records;
        let (checked_graph_snapshot_audits, invalid_graph_snapshot_audits) =
            super::graph_snapshot::verify_work_graph_snapshot_saved_events_with_inventory_on(
                &self.connection,
                Some(&inventory),
            )?;
        report.checked_graph_snapshot_audits = checked_graph_snapshot_audits;
        report.invalid_graph_snapshot_audits = invalid_graph_snapshot_audits;
        Ok(report)
    }

    /// Reads the store-wide immutable object count and project feed heads on
    /// the active connection snapshot. When `object_count` is supplied (as in
    /// `verify_all`), reuses that exact count instead of counting `objects`
    /// again.
    pub(super) fn read_integrity_snapshot_on(
        connection: &Connection,
        object_count: Option<usize>,
    ) -> Result<super::IntegritySnapshot, StoreError> {
        let object_count = if let Some(count) = object_count {
            count
        } else {
            let raw: i64 =
                connection.query_row("SELECT COUNT(*) FROM objects", [], |row| row.get(0))?;
            usize::try_from(raw).map_err(|error| {
                StoreError::InvalidWorkProjection(format!(
                    "immutable object count {raw} is out of range: {error}"
                ))
            })?
        };
        let project_feed_heads = connection
            .prepare(
                "SELECT feed_id, position FROM work_feed_heads WHERE feed_kind = 'project' ORDER BY feed_id",
            )?
            .query_map([], |row| {
                Ok(crate::domain::FeedPosition {
                    feed: crate::domain::FeedId::Project(crate::domain::ProjectId(row.get(0)?)),
                    position: row.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(super::IntegritySnapshot {
            object_count,
            project_feed_heads,
        })
    }

    fn verify_control_policy_records_on(
        connection: &Connection,
        report: &mut IntegrityReport,
    ) -> Result<(), StoreError> {
        report.checked_control_records += 1;
        let mut rule_sets = std::collections::HashMap::new();
        match Self::verify_control_policy_history(connection) {
            Ok(policy) => {
                let active_rules_are_valid = policy.state_schema_version
                    == CONTROL_POLICY_STATE_SCHEMA_VERSION
                    && Self::verify_selected_rule_set_on(
                        connection,
                        &policy.obligation_rule_set,
                        report,
                        &mut rule_sets,
                    )
                    .unwrap_or(false);
                if !active_rules_are_valid {
                    report
                        .invalid_control_records
                        .push("control_policy_state:active".into());
                }
            }
            Err(error @ StoreError::Sqlite(_)) => return Err(error),
            Err(_) => report
                .invalid_control_records
                .push("control_policy_state:active".into()),
        }
        let active_policy_epoch = connection
            .query_row(
                "SELECT policy_epoch FROM control_policy_state WHERE singleton = 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        let policy_rows = {
            let mut statement = connection.prepare(
                "SELECT policy_id, policy_epoch
                 FROM control_policy_versions ORDER BY policy_epoch",
            )?;
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        for (stored_hash, projected_epoch) in policy_rows {
            report.checked_control_records += 1;
            let valid = ObjectId::from_stored(stored_hash.clone())
                .ok_or_else(|| StoreError::InvalidStoredKey(stored_hash.clone()))
                .and_then(|hash| Self::load_control_policy_version(connection, &hash));
            let is_orphaned_successor =
                active_policy_epoch.is_none_or(|active_epoch| projected_epoch > active_epoch);
            let is_invalid = match valid {
                Ok((policy, _)) => !Self::verify_selected_rule_set_on(
                    connection,
                    &policy.obligation_rule_set,
                    report,
                    &mut rule_sets,
                )?,
                Err(error @ StoreError::Sqlite(_)) => return Err(error),
                Err(_) => true,
            };
            if is_orphaned_successor || is_invalid {
                report
                    .invalid_control_records
                    .push(format!("control_policy_version:{stored_hash}"));
            }
        }
        Ok(())
    }

    /// Whether the obligation rule set a policy record selects can be read.
    /// Each distinct rule set is checked, and counted as a checked control
    /// record, once. One that cannot be read is reported as its own record
    /// beside the policy records that select it, with the decoding reason
    /// when that is why, such as a member the current format has no place for.
    fn verify_selected_rule_set_on(
        connection: &Connection,
        hash: &ObjectId,
        report: &mut IntegrityReport,
        checked: &mut std::collections::HashMap<ObjectId, bool>,
    ) -> Result<bool, StoreError> {
        if let Some(valid) = checked.get(hash) {
            return Ok(*valid);
        }
        report.checked_control_records += 1;
        let valid = match Self::load_obligation_rule_set_on(connection, hash) {
            Ok(_) => true,
            Err(error @ StoreError::Sqlite(_)) => return Err(error),
            Err(error) => {
                report
                    .invalid_control_records
                    .push(super::decode_failure_label(
                        format!("obligation_rule_set:{hash}"),
                        &error,
                    ));
                false
            }
        };
        checked.insert(hash.clone(), valid);
        Ok(valid)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the recovery scanner keeps active-head and per-version diagnostics in one visibly read-only pass"
    )]
    pub(super) fn diagnose_control_policy_records_on(
        connection: &Connection,
    ) -> Result<ControlPolicyRecoveryReport, StoreError> {
        const GUIDANCE: &str = "ordinary Engram open remains fail-closed on active-head corruption, and readiness, doctor, projection maintenance, and policy activation refuse any corrupt policy chain; restore a verified backup or inspect the named immutable bindings before an explicit operator-directed repair; this command did not select, rewrite, or activate a policy";
        if connection.is_autocommit() {
            let snapshot = connection.unchecked_transaction()?;
            let report = Self::diagnose_control_policy_records_on(&snapshot)?;
            snapshot.commit()?;
            return Ok(report);
        }
        let mut report = ControlPolicyRecoveryReport {
            checked_control_records: 1,
            invalid_control_records: Vec::new(),
            guidance: GUIDANCE.into(),
        };
        let has_state = Self::sqlite_table_exists(connection, "control_policy_state")?;
        let has_versions = Self::sqlite_table_exists(connection, "control_policy_versions")?;
        let has_objects = Self::sqlite_table_exists(connection, "objects")?;

        let state_shape = if has_state {
            Self::diagnose_control_policy_table_shape(
                connection,
                "control_policy_state",
                &[
                    ("singleton", "INTEGER"),
                    ("schema_version", "INTEGER"),
                    ("policy_epoch", "INTEGER"),
                    ("policy_id", "TEXT"),
                ],
                &mut report,
            )?
        } else {
            false
        };
        let versions_shape = if has_versions {
            Self::diagnose_control_policy_table_shape(
                connection,
                "control_policy_versions",
                &[
                    ("policy_id", "TEXT"),
                    ("policy_epoch", "INTEGER"),
                    ("authority_id", "TEXT"),
                    ("policy_json", "BLOB"),
                ],
                &mut report,
            )?
        } else {
            false
        };
        let objects_shape = if has_objects {
            Self::diagnose_control_policy_table_shape(
                connection,
                "objects",
                &[
                    ("object_id", "TEXT"),
                    ("object_kind", "TEXT"),
                    ("canonical_json", "BLOB"),
                ],
                &mut report,
            )?
        } else {
            false
        };

        if !has_state {
            report
                .invalid_control_records
                .push(ControlPolicyRecoveryFinding {
                    record: "control_policy_state:active".into(),
                    detail: "control_policy_state table is missing".into(),
                });
        } else if !has_versions || !has_objects {
            let missing = [
                (!has_versions).then_some("control_policy_versions"),
                (!has_objects).then_some("objects"),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ");
            report
                .invalid_control_records
                .push(ControlPolicyRecoveryFinding {
                    record: "control_policy_state:active".into(),
                    detail: format!("active control policy cannot be verified; missing {missing}"),
                });
        } else if state_shape
            && versions_shape
            && objects_shape
            && let Err(error) = Self::verify_control_policy_history(connection).and_then(|policy| {
                Self::load_obligation_rule_set_on(connection, &policy.obligation_rule_set)
                    .map(|_| ())
            })
        {
            report
                .invalid_control_records
                .push(ControlPolicyRecoveryFinding {
                    record: "control_policy_state:active".into(),
                    detail: recovery_detail(&error),
                });
        }

        let active_policy_epoch = if state_shape {
            match connection
                .query_row(
                    "SELECT policy_epoch FROM control_policy_state WHERE singleton = 1",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
            {
                Ok(epoch) => epoch,
                Err(error) => {
                    report
                        .invalid_control_records
                        .push(ControlPolicyRecoveryFinding {
                            record: "control_policy_state:active".into(),
                            detail: format!("active selector cannot be decoded: {error}"),
                        });
                    None
                }
            }
        } else {
            None
        };
        if versions_shape && objects_shape {
            let policy_rows = (|| -> Result<Vec<(String, i64)>, rusqlite::Error> {
                let mut statement = connection.prepare(
                    "SELECT policy_id, policy_epoch
                     FROM control_policy_versions ORDER BY policy_epoch, policy_id",
                )?;
                statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()
            })();
            let policy_rows = match policy_rows {
                Ok(rows) => rows,
                Err(error) => {
                    report
                        .invalid_control_records
                        .push(ControlPolicyRecoveryFinding {
                            record: "control_policy_versions:schema".into(),
                            detail: format!("version rows cannot be decoded: {error}"),
                        });
                    Vec::new()
                }
            };
            for (stored_hash, projected_epoch) in policy_rows {
                report.checked_control_records += 1;
                let valid = ObjectId::from_stored(stored_hash.clone())
                    .ok_or_else(|| StoreError::InvalidStoredKey(stored_hash.clone()))
                    .and_then(|hash| Self::load_control_policy_version(connection, &hash))
                    .and_then(|(policy, authority)| {
                        Self::load_obligation_rule_set_on(
                            connection,
                            &policy.obligation_rule_set,
                        )?;
                        match policy.previous_policy.as_ref() {
                            Some(previous_hash) => {
                                let (previous, _) =
                                    Self::load_control_policy_version(connection, previous_hash)?;
                                if previous.policy_epoch.0.checked_add(1)
                                    != Some(policy.policy_epoch.0)
                                {
                                    return Err(StoreError::InvalidControlProjection(format!(
                                        "control policy {stored_hash} is not bound to a contiguous predecessor epoch"
                                    )));
                                }
                                Self::validate_control_policy_transition(
                                    Some(&previous),
                                    &policy,
                                    &authority,
                                )?;
                            }
                            None => Self::validate_control_policy_transition(
                                None,
                                &policy,
                                &authority,
                            )?,
                        }
                        Ok(())
                    });
                let invalid_detail = match valid {
                    Err(error) => Some(recovery_detail(&error)),
                    Ok(()) if active_policy_epoch.is_some_and(|epoch| projected_epoch > epoch) => {
                        Some(format!(
                            "policy epoch {projected_epoch} is an orphaned successor of the active selector"
                        ))
                    }
                    Ok(()) => None,
                };
                if let Some(detail) = invalid_detail {
                    report
                        .invalid_control_records
                        .push(ControlPolicyRecoveryFinding {
                            record: format!("control_policy_version:{stored_hash}"),
                            detail,
                        });
                }
            }
        }
        report.invalid_control_records.sort_by(|left, right| {
            left.record
                .cmp(&right.record)
                .then_with(|| left.detail.cmp(&right.detail))
        });
        report.invalid_control_records.dedup();
        Ok(report)
    }

    /// Whether a stored named-root receipt names the binding event it
    /// recorded: that event sits at the receipt's run-feed position with the
    /// receipt's workspace, generation and kind, the row's session reported
    /// it, and the row's immutable intent is the one that event answers.
    fn named_root_receipt_matches(
        connection: &Connection,
        stored: &StoredControlOperation,
        result: serde_json::Value,
    ) -> Result<bool, StoreError> {
        let Ok(receipt) = serde_json::from_value::<crate::domain::NamedRootBindingReceipt>(result)
        else {
            return Ok(false);
        };
        let bytes: Option<Vec<u8>> = connection
            .query_row(
                "SELECT canonical_json FROM objects
                 WHERE object_id = ?1 AND object_kind = 'named_root_binding'",
                [receipt.event.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(event) = bytes.and_then(|bytes| {
            CanonicalObject::decode_bytes::<crate::domain::NamedRootBindingEvent>(&bytes).ok()
        }) else {
            return Ok(false);
        };
        let position: Option<i64> = connection
            .query_row(
                "SELECT position FROM work_feed_entries
                 WHERE feed_kind = 'run_execution' AND feed_id = ?1 AND object_id = ?2",
                params![event.run_id.0.to_string(), receipt.event.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        let intent = CanonicalObject::freeze(&super::NamedRootBindingFingerprint {
            control_schema_version: crate::CONTROL_SCHEMA_VERSION,
            session_id: &event.session_id,
            claim_id: &event.claim_id,
            claim_fence: event.claim_fence,
            workspace_id: &event.workspace_id,
            generation: event.generation,
            named_at: event.named_at,
            kind: event.kind,
            end_reason: event.end_reason,
            idempotency_key: &stored.idempotency_key,
        })?;
        Ok(
            receipt.position.feed == crate::domain::FeedId::RunExecution(event.run_id)
                && position == Some(receipt.position.position)
                && receipt.workspace_id == event.workspace_id
                && receipt.generation == event.generation
                && receipt.kind == event.kind
                && event.session_id.0 == stored.session_id
                && intent.key().as_str() == stored.intent_hash
                && intent.bytes() == stored.intent_json.as_slice(),
        )
    }

    pub(super) fn verify_control_operation_with_obligations(
        connection: &Connection,
        stored: &StoredControlOperation,
        opened_obligations: Option<&OpenedObligationsIndex>,
    ) -> Result<(), StoreError> {
        let intent = Self::decode_canonical_value(&stored.intent_hash, &stored.intent_json)?;
        let result: serde_json::Value = Self::decode_json_projection(&stored.result_json)?;
        let row_matches = intent.get("session_id").and_then(serde_json::Value::as_str)
            == Some(stored.session_id.as_str())
            && intent
                .get("idempotency_key")
                .and_then(serde_json::Value::as_str)
                == Some(stored.idempotency_key.as_str())
            // Lease and host-waiver operation names below are historical receipts
            // only. Import retains them; no current host operation produces them.
            && match stored.operation.as_str() {
                "verification_record" => super::registered_verification::row_matches(
                    connection, &stored.session_id, intent.clone(), result,
                )?,
                super::remote_verification::REMOTE_VERIFICATION_OPERATION => {
                    super::remote_verification::row_matches(
                        connection, &stored.session_id, intent.clone(), result,
                    )?
                }
                "turn_begin" | "turn_checkpoint" | "lease_acquire" | "obligation_waive" => result
                    .get("decision")
                    .and_then(serde_json::Value::as_str)
                    .is_some(),
                "lease_release" => result
                    .get("lease_id")
                    .and_then(serde_json::Value::as_str)
                    .is_some(),
                "named_root_bind" => Self::named_root_receipt_matches(connection, stored, result)?,
                super::verification_bind::VERIFICATION_BIND_OPERATION => {
                    super::verification_bind::verification_bind_row_matches(
                        connection,
                        &stored.session_id,
                        intent.clone(),
                        result,
                    )?
                }
                super::unadmitted_observation::EXECUTION_OBSERVE_OPERATION => {
                    super::unadmitted_observation::execution_observe_row_matches_with_obligations(
                        connection,
                        &stored.session_id,
                        &stored.idempotency_key,
                        &stored.intent_hash,
                        &stored.intent_json,
                        result,
                        opened_obligations,
                    )?
                }
                _ => false,
            };
        if !row_matches {
            return Err(StoreError::InvalidControlProjection(format!(
                "control operation {} is not bound to its row",
                stored.sequence
            )));
        }
        Ok(())
    }

    fn verify_control_policy_operation(
        stored: &StoredControlPolicyOperation,
    ) -> Result<(), StoreError> {
        if stored.intent_json.len() > MAX_CONTROL_POLICY_OPERATION_INTENT_BYTES
            || stored.result_json.len() > MAX_CONTROL_POLICY_OPERATION_RESULT_BYTES
        {
            return Err(StoreError::InvalidControlProjection(format!(
                "control policy operation {} exceeds its canonical byte limits",
                stored.sequence
            )));
        }
        let intent = Self::decode_canonical_value(&stored.intent_hash, &stored.intent_json)?;
        let row_matches = intent
            .get("fingerprint_schema_version")
            .and_then(serde_json::Value::as_u64)
            == Some(u64::from(
                CONTROL_POLICY_OPERATION_FINGERPRINT_SCHEMA_VERSION,
            ))
            && intent.get("operation").and_then(serde_json::Value::as_str)
                == Some(stored.operation.as_str())
            && intent
                .get("idempotency_key")
                .and_then(serde_json::Value::as_str)
                == Some(stored.idempotency_key.as_str());
        if !row_matches {
            return Err(StoreError::InvalidControlProjection(format!(
                "control policy operation {} is not bound to its row",
                stored.sequence
            )));
        }
        match stored.operation.as_str() {
            "set_required_assurance" => {
                Self::decode_json_projection::<ControlPolicyUpdateReceipt>(&stored.result_json)?;
            }
            "set_obligation_rule_set" => {
                Self::decode_json_projection::<ObligationRuleSetUpdateReceipt>(
                    &stored.result_json,
                )?;
            }
            "set_acceptance_evaluation" => {
                Self::decode_json_projection::<
                    crate::storage::AcceptanceEvaluationPolicyUpdateReceipt,
                >(&stored.result_json)?;
            }
            _ => {
                return Err(StoreError::InvalidControlProjection(format!(
                    "control policy operation {} has unknown operation {:?}",
                    stored.sequence, stored.operation
                )));
            }
        }
        Ok(())
    }

    fn decode_canonical_value(
        stored_hash: &str,
        bytes: &[u8],
    ) -> Result<serde_json::Value, StoreError> {
        Self::decode_canonical_projection(stored_hash, bytes)
    }

    /// Applies one canonical memory assertion to disposable heads and FTS.
    ///
    /// Canonical rebuilds preserve a previously replayed terminal head when an
    /// older non-terminal assertion sorts later. Live writes instead refuse a
    /// suppressed projection so callers never mistake a no-op for success.
    pub(super) fn apply_memory_projection(
        transaction: &Transaction<'_>,
        version_id: &ObjectId,
        assertion_id: &ObjectId,
        version: &MemoryVersion,
        assertion: &MemoryAssertionEvent,
        mode: MemoryProjectionMode,
    ) -> Result<(), StoreError> {
        if version.schema_version != SCHEMA_VERSION
            || assertion.schema_version != SCHEMA_VERSION
            || version.memory_id != assertion.memory_id
            || &assertion.version != version_id
        {
            return Err(StoreError::InvalidMemoryProjection(
                "version and assertion identities do not agree".into(),
            ));
        }
        validate_keyed_project_memory_shape(version, assertion)?;

        #[cfg(test)]
        let is_replay = matches!(mode, MemoryProjectionMode::Replay);
        #[cfg(not(test))]
        let is_replay = false;
        let project_head_meta = if let (Some(key), Scope::Project { project }) =
            (&version.project_key, &version.scope)
        {
            match mode {
                MemoryProjectionMode::LiveValidated(meta) => Some((project, key.as_str(), meta)),
                MemoryProjectionMode::Live => {
                    let history = super::project_memory::project_memory_history_on(
                        transaction,
                        project,
                        key,
                    )?;
                    if history
                        .last()
                        .is_none_or(|entry| &entry.version_id != version_id)
                    {
                        return Err(StoreError::InvalidMemoryProjection(
                            "a live assertion cannot replace a newer project-memory revision"
                                .into(),
                        ));
                    }
                    let meta = super::ProjectMemoryHeadMeta {
                        revision: super::project_memory::history_revision(&history)?,
                        retiring_target_dropped: super::project_memory::retiring_target_dropped(
                            &history,
                            history.len() - 1,
                        ),
                    };
                    Some((project, key.as_str(), meta))
                }
                #[cfg(test)]
                MemoryProjectionMode::Replay => {
                    let history = super::project_memory::project_memory_history_on(
                        transaction,
                        project,
                        key,
                    )?;
                    if history
                        .last()
                        .is_none_or(|entry| &entry.version_id != version_id)
                    {
                        return Ok(());
                    }
                    let meta = super::ProjectMemoryHeadMeta {
                        revision: super::project_memory::history_revision(&history)?,
                        retiring_target_dropped: super::project_memory::retiring_target_dropped(
                            &history,
                            history.len() - 1,
                        ),
                    };
                    Some((project, key.as_str(), meta))
                }
            }
        } else {
            None
        };

        let (scope_kind, project_id, task_id, work_id, agent_id) = match &version.scope {
            Scope::Project { project } => ("project", &project.0, None, None, None),
            Scope::Task { project, task } => {
                ("task", &project.0, Some(task.0.to_string()), None, None)
            }
            Scope::Work { project, work } => {
                ("work", &project.0, None, Some(work.0.to_string()), None)
            }
            Scope::Agent {
                project,
                task,
                work,
                agent,
            } => (
                "agent",
                &project.0,
                task.map(|value| value.0.to_string()),
                work.map(|value| value.0.to_string()),
                Some(agent.as_str()),
            ),
        };
        let changed = transaction.execute(
            "INSERT INTO memory_heads (
                 memory_id, version_id, assertion_id, schema_version,
                 status, scope_kind, project_id, task_id, work_id, agent_id,
                 memory_kind, authority, delivery, sensitivity, title, body,
                 created_at_ms
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                 ?14, ?15, ?16, ?17
             )
             ON CONFLICT(memory_id) DO UPDATE SET
                 version_id = excluded.version_id,
                 assertion_id = excluded.assertion_id,
                 schema_version = excluded.schema_version,
                 status = excluded.status,
                 scope_kind = excluded.scope_kind,
                 project_id = excluded.project_id,
                 task_id = excluded.task_id,
                 work_id = excluded.work_id,
                 agent_id = excluded.agent_id,
                 memory_kind = excluded.memory_kind,
                 authority = excluded.authority,
                 delivery = excluded.delivery,
                 sensitivity = excluded.sensitivity,
                 title = excluded.title,
                 body = excluded.body,
                 created_at_ms = excluded.created_at_ms
             WHERE memory_heads.status NOT IN ('retracted', 'expired', 'tombstoned')
                OR excluded.status IN ('retracted', 'expired', 'tombstoned')",
            params![
                version.memory_id.0.to_string(),
                version_id.as_str(),
                assertion_id.as_str(),
                i64::from(version.schema_version),
                enum_name(assertion.status)?,
                scope_kind,
                project_id,
                task_id,
                work_id,
                agent_id,
                enum_name(version.kind)?,
                enum_name(version.authority)?,
                enum_name(version.delivery)?,
                enum_name(version.sensitivity)?,
                version.title,
                version.body,
                version.created_at.timestamp_millis(),
            ],
        )?;
        if changed == 0 {
            if is_replay {
                // Rebuild order is not a lifecycle clock, so an older live
                // assertion must never replace a terminal head merely because
                // its object id sorts later.
                return Ok(());
            }
            return Err(StoreError::InvalidMemoryProjection(format!(
                "live assertion {assertion_id} cannot replace terminal memory head {}",
                version.memory_id.0
            )));
        }
        transaction.execute(
            "DELETE FROM object_fts WHERE object_id IN (?1, ?2)",
            params![
                version_id.as_str(),
                version
                    .project_key
                    .as_ref()
                    .and_then(|_| version.parents.first())
                    .map(ObjectId::as_str)
            ],
        )?;
        transaction.execute(
            "INSERT INTO object_fts (object_id, title, body) VALUES (?1, ?2, ?3)",
            params![version_id.as_str(), version.title, version.body],
        )?;
        if let Some((project, key, meta)) = project_head_meta {
            super::upsert_project_memory_head_on(
                transaction,
                project,
                key,
                version_id,
                assertion_id,
                version,
                assertion,
                &meta,
            )?;
        }
        Ok(())
    }
}

/// A recovery finding's detail. A record that does not decode is described by
/// the shape of the problem (an unknown or missing member by name, otherwise
/// the category and position), never by a value the record holds, and a
/// stored record id that is not an id is named without repeating it; other
/// failures keep their own words.
fn recovery_detail(error: &StoreError) -> String {
    match error {
        StoreError::InvalidStoredKey(_) => {
            return "a stored record id is not a valid record id".into();
        }
        // The stored kind is a value the record holds; only the kind that
        // was asked for, a constant of this build, is named.
        StoreError::ObjectKindMismatch {
            hash, requested, ..
        } => {
            return format!(
                "object {hash} is stored under another kind than the {requested:?} requested"
            );
        }
        _ => {}
    }
    match super::undecodable_record_reason(error) {
        Some(reason) => format!("a record does not decode: {reason}"),
        None => error.to_string(),
    }
}
