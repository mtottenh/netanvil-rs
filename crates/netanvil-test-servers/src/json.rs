//! Answers in JSON, read more strictly than programs do.

use std::collections::HashSet;
use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

/// Read the answer of a service, or a part of it.
///
/// # Panics
///
/// If an object has a key twice. Some programs refuse that, others take one of the values,
/// and a [`Value`] does not say that there was another one. It happens when two parts of an
/// answer that are written as one have a field of the same name.
pub fn read(text: impl AsRef<[u8]>) -> serde_json::Result<Value> {
    let text = text.as_ref();
    if let Err(e) = serde_json::from_slice::<NoKeyTwice>(text) {
        let is_wrong = e.is_data();
        assert!(!is_wrong, "{e}: {}", String::from_utf8_lossy(text));
        return Err(e);
    }
    serde_json::from_slice(text)
}

struct NoKeyTwice;

impl<'de> Deserialize<'de> for NoKeyTwice {
    fn deserialize<D: Deserializer<'de>>(json: D) -> Result<Self, D::Error> {
        json.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for NoKeyTwice {
    type Value = Self;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let mut keys = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if keys.contains(&key) {
                let error = format_args!("the key '{key}' is there twice");
                return Err(serde::de::Error::custom(error));
            }
            map.next_value::<Self>()?;
            keys.insert(key);
        }
        Ok(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Self, A::Error> {
        while items.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_key_can_be_in_other_objects() {
        let text = r#"{"a": [1, -1, 1.5, null, true, "a"], "b": {"a": {"a": 1}}}"#;
        assert_eq!(read(text).unwrap()["b"]["a"]["a"], 1);
        assert!(read("").is_err() && read("{\"a\"").is_err());
    }

    #[test]
    #[should_panic(expected = "the key 'notes' is there twice")]
    fn a_key_is_not_there_twice() {
        let _ = read(r#"[{"ok": true, "of": {"notes": [], "b": 1, "notes": []}}]"#);
    }
}
