use std::collections::{BTreeMap, HashSet};
use std::fmt;

use indexmap::IndexMap;
use percent_encoding::percent_decode;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Number, Value};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StrictParseError {
    #[error("invalid json")]
    InvalidJson,
    #[error("duplicate json key")]
    DuplicateKey,
    #[error("max depth exceeded")]
    MaxDepthExceeded,
    #[error("invalid form")]
    InvalidForm,
}

/// Parses UTF-8 JSON bytes while enforcing maximum nesting depth and rejecting duplicate keys
/// in ANY object at any depth (preserving insertion order via `IndexMap` when requested).
pub fn parse_strict_json(bytes: &[u8], max_depth: usize) -> Result<Value, StrictParseError> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let seed = DepthValueSeed {
        depth: 0,
        max_depth,
    };
    let val = seed.deserialize(&mut de).map_err(|err| {
        let msg = err.to_string();
        if msg.contains("duplicate_key_error") {
            StrictParseError::DuplicateKey
        } else if msg.contains("max_depth_error") {
            StrictParseError::MaxDepthExceeded
        } else {
            StrictParseError::InvalidJson
        }
    })?;
    de.end().map_err(|_| StrictParseError::InvalidJson)?;
    Ok(val)
}

/// Parses a root JSON object into an `IndexMap<String, Value>`, rejecting duplicate keys
/// (ordinal) and enforcing `max_depth`.
pub fn parse_strict_json_object(
    bytes: &[u8],
    max_depth: usize,
) -> Result<IndexMap<String, Value>, StrictParseError> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let seed = RootObjectSeed { max_depth };
    let map = seed.deserialize(&mut de).map_err(|err| {
        let msg = err.to_string();
        if msg.contains("duplicate_key_error") {
            StrictParseError::DuplicateKey
        } else if msg.contains("max_depth_error") {
            StrictParseError::MaxDepthExceeded
        } else {
            StrictParseError::InvalidJson
        }
    })?;
    de.end().map_err(|_| StrictParseError::InvalidJson)?;
    Ok(map)
}

struct RootObjectSeed {
    max_depth: usize,
}

impl<'de> DeserializeSeed<'de> for RootObjectSeed {
    type Value = IndexMap<String, Value>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(RootObjectVisitor {
            max_depth: self.max_depth,
        })
    }
}

struct RootObjectVisitor {
    max_depth: usize,
}

impl<'de> Visitor<'de> for RootObjectVisitor {
    type Value = IndexMap<String, Value>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        if self.max_depth == 0 {
            return Err(de::Error::custom("max_depth_error"));
        }
        let mut out = IndexMap::new();
        while let Some(key) = access.next_key::<String>()? {
            if out.contains_key(&key) {
                return Err(de::Error::custom("duplicate_key_error"));
            }
            let val = access.next_value_seed(DepthValueSeed {
                depth: 1,
                max_depth: self.max_depth,
            })?;
            out.insert(key, val);
        }
        Ok(out)
    }
}

struct DepthValueSeed {
    depth: usize,
    max_depth: usize,
}

impl<'de> DeserializeSeed<'de> for DepthValueSeed {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(DepthValueVisitor {
            depth: self.depth,
            max_depth: self.max_depth,
        })
    }
}

struct DepthValueVisitor {
    depth: usize,
    max_depth: usize,
}

impl<'de> Visitor<'de> for DepthValueVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| de::Error::custom("invalid float"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Value::String(v.to_string()))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(Value::String(v))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let next_depth = self.depth + 1;
        if next_depth > self.max_depth {
            return Err(de::Error::custom("max_depth_error"));
        }
        let mut items = Vec::new();
        while let Some(elem) = seq.next_element_seed(DepthValueSeed {
            depth: next_depth,
            max_depth: self.max_depth,
        })? {
            items.push(elem);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        let next_depth = self.depth + 1;
        if next_depth > self.max_depth {
            return Err(de::Error::custom("max_depth_error"));
        }
        let mut seen = HashSet::new();
        let mut map = serde_json::Map::new();
        while let Some(key) = access.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(de::Error::custom("duplicate_key_error"));
            }
            let val = access.next_value_seed(DepthValueSeed {
                depth: next_depth,
                max_depth: self.max_depth,
            })?;
            map.insert(key, val);
        }
        Ok(Value::Object(map))
    }
}

/// Parses an `application/x-www-form-urlencoded` payload with ASP.NET Core `FormReader` bounds:
/// `value_count_limit`, `key_length_limit`, `value_length_limit`.
pub fn parse_bounded_form(
    bytes: &[u8],
    value_count_limit: usize,
    key_length_limit: usize,
    value_length_limit: usize,
) -> Result<BTreeMap<String, Vec<String>>, StrictParseError> {
    let text = std::str::from_utf8(bytes).map_err(|_| StrictParseError::InvalidForm)?;
    let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if text.is_empty() {
        return Ok(fields);
    }

    let mut count = 0usize;
    for pair in text.split('&') {
        count += 1;
        if count > value_count_limit {
            return Err(StrictParseError::InvalidForm);
        }
        let (raw_key, raw_val) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        let key = decode_form_component(raw_key)?;
        if key.encode_utf16().count() > key_length_limit {
            return Err(StrictParseError::InvalidForm);
        }
        let val = decode_form_component(raw_val)?;
        if val.encode_utf16().count() > value_length_limit {
            return Err(StrictParseError::InvalidForm);
        }
        fields.entry(key).or_default().push(val);
    }
    Ok(fields)
}

fn decode_form_component(raw: &str) -> Result<String, StrictParseError> {
    let replaced: Vec<u8> = raw
        .as_bytes()
        .iter()
        .map(|&b| if b == b'+' { b' ' } else { b })
        .collect();
    let decoded = percent_decode(&replaced)
        .decode_utf8()
        .map_err(|_| StrictParseError::InvalidForm)?;
    Ok(decoded.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_duplicate_keys_at_root_and_nested() {
        let root_dup = br#"{"prompt":"a","prompt":"b","html":"x","scope":"address"}"#;
        assert!(matches!(
            parse_strict_json_object(root_dup, 4),
            Err(StrictParseError::DuplicateKey)
        ));

        let nested_dup = br#"{"settings":{"a":1,"a":2}}"#;
        assert!(matches!(
            parse_strict_json_object(nested_dup, 12),
            Err(StrictParseError::DuplicateKey)
        ));
    }

    #[test]
    fn enforces_max_depth() {
        let ok = br#"{"a":{"b":{"c":{"d":1}}}}"#;
        assert!(parse_strict_json_object(ok, 4).is_ok());
        let too_deep = br#"{"a":{"b":{"c":{"d":{"e":1}}}}}"#;
        assert!(matches!(
            parse_strict_json_object(too_deep, 4),
            Err(StrictParseError::MaxDepthExceeded)
        ));
    }

    #[test]
    fn bounded_form_enforces_limits_and_tracks_duplicates() {
        let form = b"html=a%2Bb&filename=test.html";
        let parsed = parse_bounded_form(form, 4, 32, 1024).unwrap();
        assert_eq!(parsed["html"], vec!["a+b".to_string()]);
        assert_eq!(parsed["filename"], vec!["test.html".to_string()]);

        let dup = b"html=1&html=2";
        let parsed_dup = parse_bounded_form(dup, 4, 32, 1024).unwrap();
        assert_eq!(parsed_dup["html"].len(), 2);

        let too_many = b"a=1&b=2&c=3&d=4&e=5";
        assert!(parse_bounded_form(too_many, 4, 32, 1024).is_err());
    }
}
