//! Canonical JSON, record identity, and content fingerprints.
//!
//! A stored record is identified by an id minted once, when the record is
//! created, and never derived from its bytes: changing how a record is written
//! never changes its identity or any link to it, so a format change is a plain
//! reshaping of JSON. Hashing survives only as a fingerprint, for the places
//! that compare content (an idempotent retry's intent, a frozen report, a
//! format identity); a fingerprint is never an identity and never a link.

use std::fmt;
use std::str::FromStr;

#[cfg(test)]
use std::cell::Cell;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::storage::StoreError;

/// Serializes a value to RFC 8785 canonical JSON bytes without deriving an id
/// or content fingerprint.
///
/// # Errors
///
/// Returns [`StoreError`] when JSON serialization or canonicalization fails.
pub(crate) fn canonical_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, StoreError> {
    Ok(serde_json_canonicalizer::to_vec(value)?)
}

#[cfg(test)]
thread_local! {
    static CANONICAL_DECODE_COUNT: Cell<usize> = const { Cell::new(0) };
    static CANONICAL_PARSE_COUNT: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_canonical_decode_count() {
    CANONICAL_DECODE_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn canonical_decode_count() -> usize {
    CANONICAL_DECODE_COUNT.with(Cell::get)
}

#[cfg(test)]
pub(crate) fn reset_canonical_parse_count() {
    CANONICAL_PARSE_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn canonical_parse_count() -> usize {
    CANONICAL_PARSE_COUNT.with(Cell::get)
}

/// A record id or a content fingerprint, as lowercase hex.
///
/// A record id is 32 hex digits of a random UUID minted at creation. Records
/// written before ids were minted keep the 64-digit value they were stored
/// under; it is an opaque id like any other and is never recomputed or
/// compared with their bytes. A content fingerprint is the 64-digit SHA-256 of
/// canonical bytes and is used only to compare content.
/// This shared scalar representation does not make those two roles equivalent;
/// the owning field or constructor determines the role. Renaming the record-id
/// API does not change existing serialized ids. Fingerprints of definitions
/// that include Rust type names, such as the graph snapshot schema, can change.
#[derive(Clone, Debug, Eq, Hash, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct ObjectId(String);

impl ObjectId {
    /// Fingerprints bytes that are already canonical. Not an identity.
    #[must_use]
    pub fn from_canonical_bytes(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        Self(format!("{digest:x}"))
    }

    /// Mints the identity of a new record: a random UUID, independent of the
    /// record's bytes. Random rather than time-ordered, so a short prefix of
    /// it is a usable locator.
    #[must_use]
    pub fn mint() -> Self {
        Self(uuid::Uuid::new_v4().simple().to_string())
    }

    /// Returns the persistent key string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn from_stored(value: String) -> Option<Self> {
        if matches!(value.len(), 32 | 64)
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            Some(Self(value))
        } else {
            None
        }
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for ObjectId {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::from_stored(value.to_owned()).ok_or("expected a lowercase hex record id")
    }
}

impl<'de> Deserialize<'de> for ObjectId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::from_stored(value)
            .ok_or_else(|| serde::de::Error::custom("expected a lowercase hex record id"))
    }
}

/// A typed value in canonical JSON bytes, carrying either the id of a stored
/// record or the fingerprint of compared content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CanonicalObject {
    key: ObjectId,
    bytes: Vec<u8>,
}

impl CanonicalObject {
    /// Serializes a new record and mints its identity. The id does not depend
    /// on the bytes: the same value minted twice is two records.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when JSON serialization or canonicalization
    /// fails.
    pub fn mint<T: Serialize>(value: &T) -> Result<Self, StoreError> {
        Ok(Self {
            key: ObjectId::mint(),
            bytes: canonical_bytes(value)?,
        })
    }

    /// Canonicalizes a value under an id the caller already holds, such as a
    /// record read back from a file that names it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when JSON serialization or canonicalization
    /// fails.
    pub fn identified<T: Serialize>(id: &ObjectId, value: &T) -> Result<Self, StoreError> {
        Ok(Self {
            key: id.clone(),
            bytes: canonical_bytes(value)?,
        })
    }

    /// Canonicalizes a value and fingerprints it, for comparing content. The
    /// fingerprint is not a record identity and must not be stored as a link.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when JSON serialization or canonicalization
    /// fails.
    pub fn freeze<T: Serialize>(value: &T) -> Result<Self, StoreError> {
        let bytes = canonical_bytes(value)?;
        let key = ObjectId::from_canonical_bytes(&bytes);
        Ok(Self { key, bytes })
    }

    /// The bytes stored under `id`, as they are. They are checked to be JSON
    /// and nothing more: nothing is derived from the id and nothing is compared
    /// with it, because a record's identity does not depend on how it is
    /// written, and the database owns corruption detection.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the bytes are not valid JSON.
    pub fn stored(id: &ObjectId, bytes: Vec<u8>) -> Result<Self, StoreError> {
        #[cfg(test)]
        CANONICAL_PARSE_COUNT.with(|count| count.set(count.get().saturating_add(1)));
        serde_json::from_slice::<serde::de::IgnoredAny>(&bytes)?;
        Ok(Self {
            key: id.clone(),
            bytes,
        })
    }

    /// Returns the record id, or the fingerprint of compared content.
    #[must_use]
    pub fn key(&self) -> &ObjectId {
        &self.key
    }

    /// Returns the immutable canonical representation.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Deserializes the canonical bytes. Nothing about the id is checked here or
    /// anywhere: the bytes are read as they are stored.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the canonical bytes cannot be deserialized
    /// into `T`.
    pub fn decode<T: DeserializeOwned>(&self) -> Result<T, StoreError> {
        Self::decode_bytes(&self.bytes)
    }

    /// Decodes stored JSON without inventing a record id or a checksum for it.
    pub(crate) fn decode_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, StoreError> {
        #[cfg(test)]
        {
            CANONICAL_DECODE_COUNT.with(|count| count.set(count.get().saturating_add(1)));
            CANONICAL_PARSE_COUNT.with(|count| count.set(count.get().saturating_add(1)));
        }
        Ok(serde_json::from_slice(bytes)?)
    }

    /// Decodes stored JSON in a single pass on valid input, and on failure
    /// checks raw JSON syntax first so malformed/truncated JSON keeps its exact
    /// syntax diagnostic even when typed deserialization stops on an earlier
    /// field error.
    pub(crate) fn decode_bytes_syntax_first<T: DeserializeOwned>(
        id: &ObjectId,
        bytes: &[u8],
    ) -> Result<T, StoreError> {
        match Self::decode_bytes(bytes) {
            Ok(value) => Ok(value),
            Err(error) => {
                Self::stored(id, bytes.to_vec())?;
                Err(error)
            }
        }
    }

    fn decode_unique_value_raw(bytes: &[u8]) -> Result<serde_json::Value, serde_json::Error> {
        #[cfg(test)]
        {
            CANONICAL_DECODE_COUNT.with(|count| count.set(count.get().saturating_add(1)));
            CANONICAL_PARSE_COUNT.with(|count| count.set(count.get().saturating_add(1)));
        }
        serde_json::from_slice::<UniqueKeyValue>(bytes).map(|value| value.0)
    }

    /// Decodes stored JSON into a [`serde_json::Value`] in a single pass while
    /// rejecting duplicate object keys at every nesting level and preserving
    /// raw JSON syntax errors ahead of duplicate-key or range errors.
    pub(crate) fn decode_unique_value(bytes: &[u8]) -> Result<serde_json::Value, StoreError> {
        match Self::decode_unique_value_raw(bytes) {
            Ok(value) => Ok(value),
            Err(error) => {
                serde_json::from_slice::<serde::de::IgnoredAny>(bytes)?;
                Err(error.into())
            }
        }
    }

    /// Deserializes `T` from a [`serde_json::Value`] already decoded via
    /// [`Self::decode_unique_value`], falling back to positioned slice decoding
    /// only on failure so [`StoreError::Json`] keeps the exact source line and
    /// column.
    pub(crate) fn decode_from_unique_value<T: DeserializeOwned>(
        value: serde_json::Value,
        bytes: &[u8],
    ) -> Result<T, StoreError> {
        match serde_json::from_value(value) {
            Ok(typed) => Ok(typed),
            Err(_) => Self::decode_bytes(bytes),
        }
    }

    /// Decodes stored JSON into both its raw [`serde_json::Value`] and typed
    /// `T` in a single byte parse on valid input, rejecting duplicate object
    /// keys and preserving exact syntax-first and typed error diagnostics on
    /// failure with at most one syntax scan.
    pub(crate) fn decode_unique_value_and_typed<T: DeserializeOwned>(
        bytes: &[u8],
    ) -> Result<(serde_json::Value, T), StoreError> {
        let value = match Self::decode_unique_value_raw(bytes) {
            Ok(value) => value,
            Err(unique_error) => {
                serde_json::from_slice::<serde::de::IgnoredAny>(bytes)?;
                return match Self::decode_bytes::<T>(bytes) {
                    Ok(_) => Err(unique_error.into()),
                    Err(typed_error) => Err(typed_error),
                };
            }
        };
        let typed = Self::decode_from_unique_value(value.clone(), bytes)?;
        Ok((value, typed))
    }
}

struct UniqueKeyValue(serde_json::Value);

impl<'de> Deserialize<'de> for UniqueKeyValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = serde_json::Value;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any valid JSON value without duplicate object keys")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(value.into())
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(value.into())
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
                Ok(serde_json::Number::from_f64(value)
                    .map_or(serde_json::Value::Null, serde_json::Value::Number))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(serde_json::Value::String(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(serde_json::Value::String(value))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Null)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Null)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut vec = Vec::new();
                while let Some(elem) = seq.next_element::<UniqueKeyValue>()? {
                    vec.push(elem.0);
                }
                Ok(serde_json::Value::Array(vec))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut values = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if values.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    let value = map.next_value::<UniqueKeyValue>()?;
                    values.insert(key, value.0);
                }
                Ok(serde_json::Value::Object(values))
            }
        }

        deserializer.deserialize_any(Visitor).map(Self)
    }
}

#[cfg(test)]
mod tests {
    use serde::Serialize;

    use super::*;

    #[derive(Serialize)]
    struct OutOfOrder<'a> {
        z: u8,
        a: &'a str,
    }

    #[test]
    fn canonical_content_is_independent_of_struct_field_order() {
        let object = CanonicalObject::freeze(&OutOfOrder { z: 2, a: "first" }).unwrap();

        assert_eq!(object.bytes(), br#"{"a":"first","z":2}"#);
        assert_eq!(object.key().as_str().len(), 64);
    }

    // Identity is minted, not derived: the same value is two records with two
    // ids, and a record loads under its id however its bytes are written.
    #[test]
    fn a_record_identity_is_minted_and_never_derived_from_its_bytes() {
        let value = OutOfOrder { z: 2, a: "first" };
        let first = CanonicalObject::mint(&value).unwrap();
        let second = CanonicalObject::mint(&value).unwrap();
        assert_eq!(first.bytes(), second.bytes());
        assert_ne!(first.key(), second.key());
        assert_eq!(first.key().as_str().len(), 32);

        let reshaped = br#"{"z":2,"a":"first","added":true}"#.to_vec();
        let loaded = CanonicalObject::stored(first.key(), reshaped.clone()).unwrap();
        assert_eq!(loaded.key(), first.key());
        assert_eq!(loaded.bytes(), reshaped.as_slice());
        assert!(CanonicalObject::stored(first.key(), b"not json".to_vec()).is_err());
    }

    // A fingerprint compares content and is stable; it is not an identity.
    #[test]
    fn a_fingerprint_is_stable_for_equal_content() {
        let left = CanonicalObject::freeze(&OutOfOrder { z: 2, a: "first" }).unwrap();
        let right = CanonicalObject::freeze(&OutOfOrder { z: 2, a: "first" }).unwrap();
        assert_eq!(left.key(), right.key());
        assert_eq!(left.key().as_str().len(), 64);
    }

    #[test]
    fn id_deserialization_accepts_minted_and_earlier_ids_and_rejects_other_text() {
        assert!(serde_json::from_str::<ObjectId>(r#""bogus""#).is_err());
        assert!(serde_json::from_str::<ObjectId>(&format!(r#""{}""#, "A".repeat(64))).is_err());
        assert!(serde_json::from_str::<ObjectId>(&format!(r#""{}""#, "a".repeat(64))).is_ok());
        let minted = ObjectId::mint();
        assert_eq!(
            serde_json::from_str::<ObjectId>(&format!(r#""{minted}""#)).unwrap(),
            minted
        );
    }

    #[test]
    fn decode_bytes_syntax_first_parses_once_and_preserves_syntax_errors() {
        #[derive(Debug, Deserialize, Eq, PartialEq)]
        struct Sample {
            schema_version: u32,
        }

        let id = ObjectId::mint();
        reset_canonical_parse_count();
        let ok: Sample =
            CanonicalObject::decode_bytes_syntax_first(&id, br#"{"schema_version":1}"#).unwrap();
        assert_eq!(ok, Sample { schema_version: 1 });
        assert_eq!(canonical_parse_count(), 1);

        // Truncated JSON with an earlier field type error still reports EOF/syntax.
        let err = CanonicalObject::decode_bytes_syntax_first::<Sample>(
            &id,
            br#"{"schema_version":"bad","#,
        )
        .unwrap_err();
        match err {
            StoreError::Json(json_err) => assert!(json_err.is_eof(), "{json_err}"),
            other => panic!("expected StoreError::Json, got {other:?}"),
        }

        // Valid JSON with wrong field type reports data error.
        let err = CanonicalObject::decode_bytes_syntax_first::<Sample>(
            &id,
            br#"{"schema_version":"bad"}"#,
        )
        .unwrap_err();
        match err {
            StoreError::Json(json_err) => assert!(json_err.is_data(), "{json_err}"),
            other => panic!("expected StoreError::Json, got {other:?}"),
        }
    }

    #[test]
    fn decode_unique_value_and_typed_rejects_duplicate_keys_and_preserves_error_positions() {
        #[derive(Debug, Deserialize, Eq, PartialEq)]
        struct Inner {
            revision: u32,
        }
        #[derive(Debug, Deserialize, Eq, PartialEq)]
        struct Outer {
            schema_version: u32,
            work: Inner,
        }
        #[derive(Debug, Deserialize)]
        struct WithMap {
            #[allow(dead_code)]
            extra: std::collections::BTreeMap<String, u32>,
        }

        reset_canonical_parse_count();
        let (value, typed): (serde_json::Value, Outer) =
            CanonicalObject::decode_unique_value_and_typed(
                br#"{"schema_version":1,"work":{"revision":2}}"#,
            )
            .unwrap();
        assert_eq!(canonical_parse_count(), 1);
        assert_eq!(value["work"]["revision"], 2);
        assert_eq!(
            typed,
            Outer {
                schema_version: 1,
                work: Inner { revision: 2 },
            }
        );

        // Duplicate top-level and nested object keys are rejected.
        let top_dup = CanonicalObject::decode_unique_value_and_typed::<Outer>(
            br#"{"schema_version":1,"schema_version":2,"work":{"revision":2}}"#,
        )
        .unwrap_err();
        match top_dup {
            StoreError::Json(err) => {
                assert!(err.is_data(), "{err}");
                assert!(err.line() > 0 && err.column() > 0, "{err}");
            }
            other => panic!("expected StoreError::Json, got {other:?}"),
        }
        let nested_dup = CanonicalObject::decode_unique_value_and_typed::<Outer>(
            br#"{"schema_version":1,"work":{"revision":1,"revision":2}}"#,
        )
        .unwrap_err();
        match nested_dup {
            StoreError::Json(err) => {
                assert!(err.is_data(), "{err}");
                assert!(err.line() > 0 && err.column() > 0, "{err}");
            }
            other => panic!("expected StoreError::Json, got {other:?}"),
        }

        // Duplicate key followed by truncated JSON preserves the EOF syntax error.
        let dup_eof = CanonicalObject::decode_unique_value_and_typed::<Outer>(
            br#"{"schema_version":1,"schema_version":2,"#,
        )
        .unwrap_err();
        match dup_eof {
            StoreError::Json(err) => assert!(err.is_eof(), "{err}"),
            other => panic!("expected StoreError::Json, got {other:?}"),
        }

        // Valid JSON with a typed field mismatch preserves exact non-zero line/column.
        let bad_type = CanonicalObject::decode_unique_value_and_typed::<Outer>(
            b"{\n  \"schema_version\": 1,\n  \"work\": {\"revision\": \"bad\"}\n}",
        )
        .unwrap_err();
        match bad_type {
            StoreError::Json(err) => {
                assert!(err.is_data(), "{err}");
                assert_eq!(err.line(), 3, "{err}");
                assert!(err.column() > 0, "{err}");
            }
            other => panic!("expected StoreError::Json, got {other:?}"),
        }

        // Truncated JSON with an earlier field type error still reports EOF.
        let truncated =
            CanonicalObject::decode_unique_value_and_typed::<Outer>(br#"{"schema_version":"bad","#)
                .unwrap_err();
        match truncated {
            StoreError::Json(err) => assert!(err.is_eof(), "{err}"),
            other => panic!("expected StoreError::Json, got {other:?}"),
        }

        // Multiline duplicate key reports the key's line/column (matching direct typed decode).
        let multiline_dup = b"{\n  \"schema_version\": 1,\n  \"work\": {\n    \"revision\": 1,\n    \"revision\":\n      2\n  }\n}";
        let direct_err = serde_json::from_slice::<Outer>(multiline_dup).unwrap_err();
        let unique_err =
            CanonicalObject::decode_unique_value_and_typed::<Outer>(multiline_dup).unwrap_err();
        match unique_err {
            StoreError::Json(err) => {
                assert_eq!(err.line(), direct_err.line(), "{err} vs {direct_err}");
                assert_eq!(err.column(), direct_err.column(), "{err} vs {direct_err}");
            }
            other => panic!("expected StoreError::Json, got {other:?}"),
        }

        // Earlier typed error ahead of a later duplicate key preserves the earlier typed error.
        let earlier_type_then_dup =
            br#"{"schema_version":"bad","work":{"revision":1,"revision":2}}"#;
        let direct_type_err = serde_json::from_slice::<Outer>(earlier_type_then_dup).unwrap_err();
        let unique_type_err =
            CanonicalObject::decode_unique_value_and_typed::<Outer>(earlier_type_then_dup)
                .unwrap_err();
        match unique_type_err {
            StoreError::Json(err) => {
                assert_eq!(err.line(), direct_type_err.line(), "{err}");
                assert_eq!(err.column(), direct_type_err.column(), "{err}");
                assert_eq!(err.to_string(), direct_type_err.to_string());
            }
            other => panic!("expected StoreError::Json, got {other:?}"),
        }

        // Out-of-range number followed by truncated JSON preserves the EOF syntax error.
        let overflow_eof = CanonicalObject::decode_unique_value_and_typed::<Outer>(
            br#"{"schema_version":"bad","work":{"revision":1e400,"#,
        )
        .unwrap_err();
        match overflow_eof {
            StoreError::Json(err) => assert!(err.is_eof(), "{err}"),
            other => panic!("expected StoreError::Json, got {other:?}"),
        }

        // Duplicate key inside a map that typed serde would accept is still refused at the key.
        let map_dup = b"{\n  \"extra\": {\n    \"k\": 1,\n    \"k\":\n      2\n  }\n}";
        let map_dup_err =
            CanonicalObject::decode_unique_value_and_typed::<WithMap>(map_dup).unwrap_err();
        match map_dup_err {
            StoreError::Json(err) => {
                assert!(err.is_data(), "{err}");
                assert_eq!(err.line(), 4, "{err}");
            }
            other => panic!("expected StoreError::Json, got {other:?}"),
        }
    }
}
