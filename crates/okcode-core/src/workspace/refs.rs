//! A record's `references` (its call sites, binds and supertypes), read as typed borrowed structs instead of
//! `serde_json::Value` maps: the calls pass reads every reference of every file it resolves, by field.
//!
//! Each field reads exactly what `Value` access did (`r.get("name").and_then(Value::as_str)`,
//! `r.get("line").and_then(Value::as_i64)`): a value of another type is absent, a repeated key keeps
//! the last value, anything that is not an object reads as a reference with no fields.
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::borrow::Cow;
use std::fmt;

/// One reference: `{ name, line, recv?, kind?, of? }`, strings borrowed from the text (or the `Value`) it was read from.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Ref<'a> {
    pub name: Option<Cow<'a, str>>,
    pub line: Option<i64>,
    pub recv: Option<Cow<'a, str>>,
    pub kind: Option<Cow<'a, str>>,
    pub of: Option<Cow<'a, str>>,
}

impl<'a> Ref<'a> {
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    pub fn recv(&self) -> Option<&str> {
        self.recv.as_deref()
    }
    pub fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }
    pub fn of(&self) -> Option<&str> {
        self.of.as_deref()
    }
    /// From a reference already parsed (the store's rows).
    pub fn of_value(v: &'a Value) -> Ref<'a> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(Cow::Borrowed);
        Ref { name: s("name"), line: v.get("line").and_then(Value::as_i64), recv: s("recv"), kind: s("kind"), of: s("of") }
    }
}

/// The references of stored rows.
pub(crate) fn of_values(v: &[Value]) -> Vec<Ref<'_>> {
    v.iter().map(Ref::of_value).collect()
}

/// What a record's extra text says under `references`.
#[derive(Debug, PartialEq)]
pub(crate) enum Field<'a> {
    /// not there (or the text is no JSON object)
    Absent,
    /// there, but not a list
    Other,
    List(Vec<Ref<'a>>),
}

impl<'a> Field<'a> {
    pub fn list(self) -> Option<Vec<Ref<'a>>> {
        match self {
            Field::List(l) => Some(l),
            _ => None,
        }
    }
    pub fn as_list(&self) -> Option<&[Ref<'a>]> {
        match self {
            Field::List(l) => Some(l),
            _ => None,
        }
    }
}

/// `FileRecord::extra_get("references")`, typed: the same answer for every text (`Json::get` parses the
/// whole object and fails as a whole on bad JSON; so does this).
pub(crate) fn of_extra(extra: &crate::record::Json) -> Field<'_> {
    of_text(extra.text())
}

pub(crate) fn of_text(text: Option<&str>) -> Field<'_> {
    let Some(t) = text else { return Field::Absent };
    // (Json::get's own pre-check: a key not in the text is not in the object)
    if !t.contains("references") {
        return Field::Absent;
    }
    let mut de = serde_json::Deserializer::from_str(t);
    match TopSeed.deserialize(&mut de).and_then(|f| de.end().map(|_| f)) {
        Ok(f) => f,
        Err(_) => Field::Absent,
    }
}

// ── deserializers ──────────────────────────────────────────────────────────

/// One field's value, as far as `as_str` / `as_i64` would see it.
enum Val<'a> {
    Str(Cow<'a, str>),
    Int(i64),
    Other,
}

impl<'de> de::Deserialize<'de> for Val<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Val<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_borrowed_str<E: de::Error>(self, s: &'de str) -> Result<Val<'de>, E> {
                Ok(Val::Str(Cow::Borrowed(s)))
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Val<'de>, E> {
                Ok(Val::Str(Cow::Owned(s.to_string())))
            }
            fn visit_string<E: de::Error>(self, s: String) -> Result<Val<'de>, E> {
                Ok(Val::Str(Cow::Owned(s)))
            }
            fn visit_i64<E: de::Error>(self, n: i64) -> Result<Val<'de>, E> {
                Ok(Val::Int(n))
            }
            fn visit_u64<E: de::Error>(self, n: u64) -> Result<Val<'de>, E> {
                Ok(i64::try_from(n).map_or(Val::Other, Val::Int))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Val<'de>, E> {
                Ok(Val::Other)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Val<'de>, E> {
                Ok(Val::Other)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Val<'de>, E> {
                Ok(Val::Other)
            }
            fn visit_none<E: de::Error>(self) -> Result<Val<'de>, E> {
                Ok(Val::Other)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Val<'de>, A::Error> {
                while a.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Val::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Val<'de>, A::Error> {
                while a.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Val::Other)
            }
        }
        d.deserialize_any(V)
    }
}

impl<'a> Val<'a> {
    fn str(self) -> Option<Cow<'a, str>> {
        match self {
            Val::Str(s) => Some(s),
            _ => None,
        }
    }
    fn int(self) -> Option<i64> {
        match self {
            Val::Int(n) => Some(n),
            _ => None,
        }
    }
}

/// An object key, compared after unescaping (as a `Value` map key is).
enum Key {
    Name,
    Line,
    Recv,
    Kind,
    Of,
    References,
    Other,
}

impl<'de> de::Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Key;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an object key")
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Key, E> {
                Ok(match s {
                    "name" => Key::Name,
                    "line" => Key::Line,
                    "recv" => Key::Recv,
                    "kind" => Key::Kind,
                    "of" => Key::Of,
                    "references" => Key::References,
                    _ => Key::Other,
                })
            }
        }
        d.deserialize_str(V)
    }
}

impl<'de> de::Deserialize<'de> for Ref<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Ref<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a reference")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Ref<'de>, A::Error> {
                let mut r = Ref::default();
                while let Some(k) = a.next_key::<Key>()? {
                    match k {
                        Key::Name => r.name = a.next_value::<Val>()?.str(),
                        Key::Line => r.line = a.next_value::<Val>()?.int(),
                        Key::Recv => r.recv = a.next_value::<Val>()?.str(),
                        Key::Kind => r.kind = a.next_value::<Val>()?.str(),
                        Key::Of => r.of = a.next_value::<Val>()?.str(),
                        Key::References | Key::Other => {
                            a.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(r)
            }
            // anything that is not an object: a reference with no fields
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Ref<'de>, A::Error> {
                while a.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Ref::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Ref<'de>, E> {
                Ok(Ref::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Ref<'de>, E> {
                Ok(Ref::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Ref<'de>, E> {
                Ok(Ref::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Ref<'de>, E> {
                Ok(Ref::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Ref<'de>, E> {
                Ok(Ref::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Ref<'de>, E> {
                Ok(Ref::default())
            }
        }
        d.deserialize_any(V)
    }
}

/// The `references` member's value.
struct FieldSeed;
impl<'de> DeserializeSeed<'de> for FieldSeed {
    type Value = Field<'de>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Field<'de>, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Field<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Field<'de>, A::Error> {
                let mut out = Vec::with_capacity(a.size_hint().unwrap_or(0));
                while let Some(r) = a.next_element::<Ref>()? {
                    out.push(r);
                }
                Ok(Field::List(out))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Field<'de>, A::Error> {
                while a.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Field::Other)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Field<'de>, E> {
                Ok(Field::Other)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Field<'de>, E> {
                Ok(Field::Other)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Field<'de>, E> {
                Ok(Field::Other)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Field<'de>, E> {
                Ok(Field::Other)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Field<'de>, E> {
                Ok(Field::Other)
            }
            // `"references": null` is a Value::Null member: there, not a list
            fn visit_unit<E: de::Error>(self) -> Result<Field<'de>, E> {
                Ok(Field::Other)
            }
        }
        d.deserialize_any(V)
    }
}

/// The whole extra object, keeping only `references` (the last one, as a map insert would).
struct TopSeed;
impl<'de> DeserializeSeed<'de> for TopSeed {
    type Value = Field<'de>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Field<'de>, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Field<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Field<'de>, A::Error> {
                let mut got = Field::Absent;
                while let Some(k) = a.next_key::<Key>()? {
                    match k {
                        Key::References => got = a.next_value_seed(FieldSeed)?,
                        _ => {
                            a.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(got)
            }
            // not an object: `Json::object` reads it as `{}`
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Field<'de>, A::Error> {
                while a.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Field::Absent)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Field<'de>, E> {
                Ok(Field::Absent)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Field<'de>, E> {
                Ok(Field::Absent)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Field<'de>, E> {
                Ok(Field::Absent)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Field<'de>, E> {
                Ok(Field::Absent)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Field<'de>, E> {
                Ok(Field::Absent)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Field<'de>, E> {
                Ok(Field::Absent)
            }
        }
        d.deserialize_any(V)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The typed read against the Value read it replaces, field by field.
    fn same_as_value(text: &str) {
        let j = crate::record::Json::from_text(text.to_string());
        let want = j.get("references");
        let got = of_extra(&j);
        match (&want, &got) {
            (None, Field::Absent) => {}
            (Some(Value::Array(a)), Field::List(l)) => {
                assert_eq!(a.len(), l.len(), "{text}");
                for (v, r) in a.iter().zip(l) {
                    assert_eq!(&Ref::of_value(v), r, "{text}");
                }
            }
            (Some(v), Field::Other) if !v.is_array() => {}
            _ => panic!("{text}: value {want:?} vs typed {got:?}"),
        }
    }

    #[test]
    fn typed_references_read_as_values_do() {
        for t in [
            r#"{"references":[{"name":"f","line":3},{"name":"g","line":4,"recv":"$x"},{"kind":"bind","name":"x","line":5,"of":"=new:C"}]}"#,
            r#"{"a":1,"references":[{"name":"N\\S\\f","line":1,"of":"=php:{\"ns\":\"\"}"}],"b":[1,{"c":2}]}"#,
            r#"{"references":[{"name":1,"line":"2"},{"line":2.0},{"line":-0},{"line":18446744073709551615},{"line":-9223372036854775808},{"recv":null,"kind":true,"of":[1],"name":{}}]}"#,
            r#"{"references":[1,"x",null,[{"name":"a"}],{"name":"a","name":"b","line":1,"line":2.5}]}"#,
            r#"{"references":[{"name":"esc","line":7,"recv":"é😀"}]}"#,
            r#"{"references":{"name":"x"}}"#,
            r#"{"references":null}"#,
            r#"{"references":[{"name":"a","line":1}],"references":[{"name":"b","line":2}]}"#,
            r#"{"references":[{"name":"a","line":1}],"references":3}"#,
            r#"{"references":[{"name":"a","line":1}]}"#,
            r#"{"x":"references"}"#,
            r#"["references"]"#,
            r#"{"references":[{"name":"a","line":1}]"#,
            r#"{"references":[{"name":"a","line":1}]} x"#,
            r#"{"references":[{"name":"a","line":1}],"bad":[1,]}"#,
            r#"{"references":[]}"#,
            "",
        ] {
            same_as_value(t);
        }
        let big = json!({ "lang": "x", "references": (0..200).map(|i| json!({ "name": format!("n{i}"), "line": i, "recv": if i % 3 == 0 { json!("r") } else { json!(null) } })).collect::<Vec<_>>() });
        same_as_value(&big.to_string());
    }
}
