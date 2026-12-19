//! JSON read so that nothing is lost: an object keeps every member in the order written,
//! a member named twice included. `serde_json::Value` keeps the last of two silently; a kit
//! manifest's entry that names a member twice is malformed and must be seen as such (design
//! §3.5: a malformed value fails closed).
//!
//! Only bytes whose signatures were already verified reach this reader for a kit manifest
//! (design §7.5); the release tool reads its own output with it before signing.

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

/// A JSON value with objects as ordered member lists.
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

/// Parse one JSON document (nothing after it but white space).
pub fn parse(bytes: &[u8]) -> Result<Json, String> {
    serde_json::from_slice(bytes).map_err(|e| e.to_string())
}

impl Json {
    /// The members of an object; `None` for anything else.
    pub fn as_object(&self) -> Option<&[(String, Json)]> {
        match self {
            Json::Object(members) => Some(members),
            _ => None,
        }
    }

    /// The text of a string; `None` for anything else.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }

    /// A whole number from 0 to 2^64 - 1; `None` for anything else (a negative number, a
    /// fraction, an exponent form, a string of digits).
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Json::Number(n) => n.as_u64(),
            _ => None,
        }
    }

    /// A boolean; `None` for anything else.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

/// The first member of `members` named a second time, if any.
pub fn first_duplicate(members: &[(String, Json)]) -> Option<&str> {
    members
        .iter()
        .enumerate()
        .find(|(i, (name, _))| members[..*i].iter().any(|(earlier, _)| earlier == name))
        .map(|(_, (name, _))| name.as_str())
}

/// The value of the member `name` (the only one: callers refuse duplicates first).
pub fn member<'a>(members: &'a [(String, Json)], name: &str) -> Option<&'a Json> {
    members.iter().find(|(n, _)| n == name).map(|(_, v)| v)
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(JsonVisitor)
    }
}

struct JsonVisitor;

impl<'de> Visitor<'de> for JsonVisitor {
    type Value = Json;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Json, E> {
        Ok(Json::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Json, E> {
        Ok(Json::Bool(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Json, E> {
        Ok(Json::Number(v.into()))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Json, E> {
        Ok(Json::Number(v.into()))
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Json, E> {
        serde_json::Number::from_f64(v)
            .map(Json::Number)
            .ok_or_else(|| E::custom("a number that is not finite"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Json, E> {
        Ok(Json::String(v.to_string()))
    }

    fn visit_string<E>(self, v: String) -> Result<Json, E> {
        Ok(Json::String(v))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Json::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
        let mut members = Vec::new();
        while let Some((name, value)) = map.next_entry::<String, Json>()? {
            members.push((name, value));
        }
        Ok(Json::Object(members))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(text: &str) -> Json {
        Json::Number(serde_json::from_str(text).unwrap())
    }

    /// Every kind of value is read as written, objects in order with a repeated member kept.
    #[test]
    fn every_value_is_read_as_written_and_a_repeated_member_is_kept() {
        let v = parse(br#"{"b":null,"a":[true,false,0,-1,1.5,"x"],"b":{"c":"d"}}"#).unwrap();
        assert_eq!(
            v,
            Json::Object(vec![
                ("b".into(), Json::Null),
                (
                    "a".into(),
                    Json::Array(vec![
                        Json::Bool(true),
                        Json::Bool(false),
                        num("0"),
                        num("-1"),
                        num("1.5"),
                        Json::String("x".into()),
                    ])
                ),
                (
                    "b".into(),
                    Json::Object(vec![("c".into(), Json::String("d".into()))])
                ),
            ])
        );
        assert_eq!(first_duplicate(v.as_object().unwrap()), Some("b"));
    }

    /// Strings with escapes (which serde_json hands over as owned text) are read whole.
    #[test]
    fn an_escaped_string_is_read_whole() {
        assert_eq!(
            parse(br#""a\"b\u0041""#).unwrap(),
            Json::String("a\"bA".into())
        );
        assert_eq!(parse(br#""plain""#).unwrap().as_str(), Some("plain"));
    }

    /// A duplicate is the FIRST name seen twice; distinct names have none.
    #[test]
    fn the_first_duplicate_is_the_first_name_seen_twice() {
        let o = |names: &[&str]| -> Vec<(String, Json)> {
            names.iter().map(|n| (n.to_string(), Json::Null)).collect()
        };
        assert_eq!(first_duplicate(&o(&[])), None);
        assert_eq!(first_duplicate(&o(&["a", "b", "c"])), None);
        assert_eq!(first_duplicate(&o(&["a", "b", "a"])), Some("a"));
        assert_eq!(first_duplicate(&o(&["a", "b", "b", "a"])), Some("b"));
        assert_eq!(first_duplicate(&o(&["x", "a", "b", "a", "b"])), Some("a"));
    }

    /// The accessors answer only for their own kind.
    #[test]
    fn the_accessors_answer_only_for_their_own_kind() {
        assert_eq!(num("7").as_u64(), Some(7));
        assert_eq!(num("18446744073709551615").as_u64(), Some(u64::MAX));
        for not_whole in ["-1", "1.0", "1e2", "0.5"] {
            assert_eq!(num(not_whole).as_u64(), None, "{not_whole}");
        }
        assert_eq!(Json::String("7".into()).as_u64(), None);
        assert_eq!(Json::Bool(true).as_bool(), Some(true));
        assert_eq!(Json::Bool(false).as_bool(), Some(false));
        assert_eq!(num("1").as_bool(), None);
        assert_eq!(Json::Null.as_str(), None);
        assert_eq!(Json::Array(vec![]).as_object(), None);
        assert_eq!(Json::Object(vec![]).as_object().map(<[_]>::len), Some(0));
        let o = vec![("k".to_string(), Json::Bool(true))];
        assert_eq!(member(&o, "k"), Some(&Json::Bool(true)));
        assert_eq!(member(&o, "x"), None);
    }

    /// Not JSON, or JSON followed by anything else, is refused.
    #[test]
    fn not_json_is_refused() {
        for bad in [&b""[..], b"{", b"{} {}", b"nul", b"{\"a\":1,}"] {
            assert!(parse(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
    }

    /// What the reader says it expected, should a deserializer ever name it.
    #[test]
    fn the_reader_expects_a_json_value() {
        let expected: &dyn serde::de::Expected = &JsonVisitor;
        assert_eq!(expected.to_string(), "a JSON value");
    }
}
