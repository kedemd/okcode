//! A record's `references` (its call sites, binds and supertypes), read as typed borrowed structs instead of
//! `serde_json::Value` maps: the calls pass reads every reference of every file it resolves, by field.
//!
//! Each field reads exactly what `Value` access did (`r.get("name").and_then(Value::as_str)`,
//! `r.get("line").and_then(Value::as_i64)`): a value of another type is absent, a repeated key keeps
//! the last value, anything that is not an object reads as a reference with no fields.
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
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

/// A value stepped over exactly as strictly as a `Value` parse reads it (numbers in range, escapes valid, the
/// same nesting limit: it goes through `deserialize_any` like `Value` does), without building it. serde's
/// `IgnoredAny` checks less (`1e999`, a lone surrogate escape pass), and text a `Value` parse rejects must be
/// rejected here too (`Json::get` then answers nothing).
struct Skip;

impl<'de> de::Deserialize<'de> for Skip {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Skip;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Skip, E> {
                Ok(Skip)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Skip, E> {
                Ok(Skip)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Skip, E> {
                Ok(Skip)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Skip, E> {
                Ok(Skip)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Skip, E> {
                Ok(Skip)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Skip, E> {
                Ok(Skip)
            }
            fn visit_none<E: de::Error>(self) -> Result<Skip, E> {
                Ok(Skip)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Skip, A::Error> {
                while a.next_element::<Skip>()?.is_some() {}
                Ok(Skip)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Skip, A::Error> {
                while a.next_entry::<Skip, Skip>()?.is_some() {}
                Ok(Skip)
            }
        }
        d.deserialize_any(V)
    }
}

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
                while a.next_element::<Skip>()?.is_some() {}
                Ok(Val::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Val<'de>, A::Error> {
                while a.next_entry::<Skip, Skip>()?.is_some() {}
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
    SyntaxErrors,
    /// `__unencodable` / `__logged`
    Odd,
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
                    "syntaxErrors" => Key::SyntaxErrors,
                    // (and a typed record field, which `FileRecord` never keeps in extra: to_json would let it
                    // override the typed one, so the store stages such a record the Value way)
                    "__unencodable" | "__logged" | "path" | "rel" | "size" | "mtime" | "hash" | "lang" | "lines" | "symbols" | "imports"
                    | "exports" | "parsed" | "indexed" | "reason" | "lossless" | "analyzerVersion" | "content" => Key::Odd,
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
                        _ => {
                            a.next_value::<Skip>()?;
                        }
                    }
                }
                Ok(r)
            }
            // anything that is not an object: a reference with no fields
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Ref<'de>, A::Error> {
                while a.next_element::<Skip>()?.is_some() {}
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
                while a.next_entry::<Skip, Skip>()?.is_some() {}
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
                            a.next_value::<Skip>()?;
                        }
                    }
                }
                Ok(got)
            }
            // not an object: `Json::object` reads it as `{}`
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Field<'de>, A::Error> {
                while a.next_element::<Skip>()?.is_some() {}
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

// ── what the store writes of a record's extra fields (store.rs `stage_record`) ────────

/// A field's value as a `Value` would hold it, the common shapes borrowed.
#[derive(Debug, PartialEq)]
pub(crate) enum Any<'a> {
    Str(Cow<'a, str>),
    Int(i64),
    Value(Value),
}

impl<'de> de::Deserialize<'de> for Any<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Any<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_borrowed_str<E: de::Error>(self, s: &'de str) -> Result<Any<'de>, E> {
                Ok(Any::Str(Cow::Borrowed(s)))
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Any<'de>, E> {
                Ok(Any::Str(Cow::Owned(s.to_string())))
            }
            fn visit_string<E: de::Error>(self, s: String) -> Result<Any<'de>, E> {
                Ok(Any::Str(Cow::Owned(s)))
            }
            fn visit_i64<E: de::Error>(self, n: i64) -> Result<Any<'de>, E> {
                Ok(Any::Int(n))
            }
            fn visit_u64<E: de::Error>(self, n: u64) -> Result<Any<'de>, E> {
                Ok(i64::try_from(n).map_or(Any::Value(Value::from(n)), Any::Int))
            }
            // (as serde_json's own Value visitor does)
            fn visit_f64<E: de::Error>(self, f: f64) -> Result<Any<'de>, E> {
                Ok(Any::Value(serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)))
            }
            fn visit_bool<E: de::Error>(self, b: bool) -> Result<Any<'de>, E> {
                Ok(Any::Value(Value::Bool(b)))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Any<'de>, E> {
                Ok(Any::Value(Value::Null))
            }
            fn visit_none<E: de::Error>(self) -> Result<Any<'de>, E> {
                Ok(Any::Value(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, a: A) -> Result<Any<'de>, A::Error> {
                Ok(Any::Value(de::Deserialize::deserialize(de::value::SeqAccessDeserializer::new(a))?))
            }
            fn visit_map<A: MapAccess<'de>>(self, a: A) -> Result<Any<'de>, A::Error> {
                Ok(Any::Value(de::Deserialize::deserialize(de::value::MapAccessDeserializer::new(a))?))
            }
        }
        d.deserialize_any(V)
    }
}

impl Any<'_> {
    /// As `Value::as_str` reads it.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Any::Str(s) => Some(s),
            Any::Value(v) => v.as_str(),
            Any::Int(_) => None,
        }
    }
    /// The same bytes `wire::encode` writes for this value.
    pub fn put(&self, o: &mut Vec<u8>) {
        use okcode_okdb::wire::put;
        match self {
            Any::Str(s) => put::str(s, o),
            Any::Int(n) => put::int(*n, o),
            Any::Value(v) => put::value(v, o),
        }
    }
    #[cfg(test)]
    fn to_value(&self) -> Value {
        match self {
            Any::Str(s) => Value::String(s.to_string()),
            Any::Int(n) => Value::from(*n),
            Any::Value(v) => v.clone(),
        }
    }
}

/// One reference with every field it has as it is (the store keeps them so).
#[derive(Debug, Default, PartialEq)]
pub(crate) struct StoredRef<'a> {
    pub kind: Option<Any<'a>>,
    pub name: Option<Any<'a>>,
    pub line: Option<Any<'a>>,
    pub recv: Option<Any<'a>>,
    pub of: Option<Any<'a>>,
}

impl<'de> de::Deserialize<'de> for StoredRef<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = StoredRef<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a reference")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<StoredRef<'de>, A::Error> {
                let mut r = StoredRef::default();
                while let Some(k) = a.next_key::<Key>()? {
                    let slot = match k {
                        Key::Name => &mut r.name,
                        Key::Line => &mut r.line,
                        Key::Recv => &mut r.recv,
                        Key::Kind => &mut r.kind,
                        Key::Of => &mut r.of,
                        _ => {
                            a.next_value::<Skip>()?;
                            continue;
                        }
                    };
                    *slot = Some(a.next_value::<Any>()?);
                }
                Ok(r)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<StoredRef<'de>, A::Error> {
                while a.next_element::<Skip>()?.is_some() {}
                Ok(StoredRef::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<StoredRef<'de>, E> {
                Ok(StoredRef::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<StoredRef<'de>, E> {
                Ok(StoredRef::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<StoredRef<'de>, E> {
                Ok(StoredRef::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<StoredRef<'de>, E> {
                Ok(StoredRef::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<StoredRef<'de>, E> {
                Ok(StoredRef::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<StoredRef<'de>, E> {
                Ok(StoredRef::default())
            }
        }
        d.deserialize_any(V)
    }
}

/// The extra fields `Store::stage` reads, from the record's extra text.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct StageExtra<'a> {
    /// None: no `references`; Some(None): there, not a list
    pub refs: Option<Option<Vec<StoredRef<'a>>>>,
    pub syntax_errors: Option<Value>,
}

/// None when the text is no JSON object, or carries a field only the `Value` path handles (`__unencodable`,
/// `__logged`, or a typed record field: unreachable through `FileRecord::from_map`, `file_from_pull` and
/// `extra_update`'s callers, which never put one in extra): the caller stages the record that way instead.
pub(crate) fn stage_extra(text: Option<&str>) -> Option<StageExtra<'_>> {
    let Some(t) = text else { return Some(StageExtra::default()) };
    struct Top;
    impl<'de> Visitor<'de> for Top {
        type Value = Option<StageExtra<'de>>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("an object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Option<StageExtra<'de>>, A::Error> {
            let mut x = StageExtra::default();
            let mut odd = false;
            while let Some(k) = a.next_key::<Key>()? {
                match k {
                    Key::References => x.refs = Some(a.next_value::<RefList>()?.0),
                    Key::SyntaxErrors => x.syntax_errors = Some(a.next_value::<Value>()?),
                    Key::Odd => {
                        odd = true;
                        a.next_value::<Skip>()?;
                    }
                    _ => {
                        a.next_value::<Skip>()?;
                    }
                }
            }
            Ok((!odd).then_some(x))
        }
    }
    /// a list of references, or None for any other value
    struct RefList<'a>(Option<Vec<StoredRef<'a>>>);
    impl<'de> de::Deserialize<'de> for RefList<'de> {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            match Any::deserialize_list(d)? {
                Ok(l) => Ok(RefList(Some(l))),
                Err(()) => Ok(RefList(None)),
            }
        }
    }
    let mut de = serde_json::Deserializer::from_str(t);
    match de.deserialize_map(Top).and_then(|x| de.end().map(|_| x)) {
        Ok(x) => x,
        Err(_) => None,
    }
}

impl Any<'_> {
    /// A list of references, or Err(()) when the value is something else (consumed either way).
    fn deserialize_list<'de, D: Deserializer<'de>>(d: D) -> Result<Result<Vec<StoredRef<'de>>, ()>, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Result<Vec<StoredRef<'de>>, ()>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(a.size_hint().unwrap_or(0));
                while let Some(r) = a.next_element::<StoredRef>()? {
                    out.push(r);
                }
                Ok(Ok(out))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
                while a.next_entry::<Skip, Skip>()?.is_some() {}
                Ok(Err(()))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(Err(()))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(Err(()))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(Err(()))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(Err(()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(Err(()))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Err(()))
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
        for t in [
            r#"{"references":[{"kind":"call","name":"f","line":3,"recv":"$x"},{"kind":"bind","name":1,"line":2.5,"of":[1,{"a":null}]},{"kind":7},{"kind":"extends","name":"B","line":18446744073709551615,"of":"A","recv":null}],"syntaxErrors":[3,4]}"#,
            r#"{"x":{"references":1},"references":"no","syntaxErrors":{"a":1},"syntaxErrors":[]}"#,
            r#"{"references":[1,[2],{"kind":"call","kind":"bind","of":"=x","name":"n\u00e9"}]}"#,
        ] {
            let x = stage_extra(Some(t)).expect(t);
            let v: Value = serde_json::from_str(t).unwrap();
            assert_eq!(x.syntax_errors.as_ref(), v.get("syntaxErrors"), "{t}");
            match (v.get("references"), &x.refs) {
                (None, None) => {}
                (Some(Value::Array(a)), Some(Some(l))) => {
                    assert_eq!(a.len(), l.len());
                    for (r, s) in a.iter().zip(l) {
                        for (k, f) in [("kind", &s.kind), ("name", &s.name), ("line", &s.line), ("recv", &s.recv), ("of", &s.of)] {
                            assert_eq!(r.get(k), f.as_ref().map(Any::to_value).as_ref(), "{t} {k}");
                            if let Some(f) = f {
                                let mut o = Vec::new();
                                f.put(&mut o);
                                assert_eq!(o, okcode_okdb::wire::encode(&r[k]), "{t} {k}");
                            }
                        }
                    }
                }
                (Some(_), Some(None)) => {}
                (a, b) => panic!("{t}: {a:?} vs {b:?}"),
            }
        }
        assert_eq!(stage_extra(Some(r#"{"references":[],"__logged":true}"#)), None);
        assert_eq!(stage_extra(Some(r#"{"references":[]"#)), None);
        assert_eq!(stage_extra(Some(r#"[1]"#)), None);
        assert_eq!(stage_extra(None), Some(StageExtra::default()));
        let big = json!({ "lang": "x", "references": (0..200).map(|i| json!({ "name": format!("n{i}"), "line": i, "recv": if i % 3 == 0 { json!("r") } else { json!(null) } })).collect::<Vec<_>>() });
        same_as_value(&big.to_string());
    }

    /// The typed reads against the `Value` reads, on seeded random extra texts: valid and broken JSON, numbers out of
    /// range, lone surrogate escapes, nesting around serde_json's limit (128), duplicate keys, references of every shape.
    #[test]
    fn typed_reads_fuzzed_against_values() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
                xs[(self.next() % xs.len() as u64) as usize]
            }
            fn chance(&mut self, n: u64) -> bool {
                self.next() % n == 0
            }
        }
        const ATOMS: &[&str] = &[
            "0", "-0", "1", "-1", "7", "1.5", "2.0", "1e2", "1e999", "-1e999", "18446744073709551615", "18446744073709551616",
            "9223372036854775808", "-9223372036854775809", "true", "false", "null", r#""a""#, r#""""#, r#""é""#,
            r#""\uD800""#, r#""😀""#, r#""x\ny""#, r#""\\""#, r#""=new:C""#, r#""=php:{}""#, r#""$x""#, r#""call""#,
            r#""bind""#, r#""extends""#, r#""call""#,
        ];
        fn value(r: &mut Rng, depth: usize, out: &mut String) {
            if depth > 3 || r.chance(2) {
                out.push_str(r.pick(ATOMS));
                return;
            }
            if r.chance(2) {
                out.push('[');
                for i in 0..r.next() % 4 {
                    if i > 0 {
                        out.push(',');
                    }
                    value(r, depth + 1, out);
                }
                out.push(']');
            } else {
                out.push('{');
                for i in 0..r.next() % 4 {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(r.pick(&[r#""name""#, r#""line""#, r#""recv""#, r#""kind""#, r#""of""#, r#""x""#, r#""name""#]));
                    out.push(':');
                    value(r, depth + 1, out);
                }
                out.push('}');
            }
        }
        fn reference(r: &mut Rng, out: &mut String) {
            if r.chance(8) {
                value(r, 2, out);
                return;
            }
            out.push('{');
            let n = r.next() % 6;
            for i in 0..n {
                if i > 0 {
                    out.push(',');
                }
                let k = r.pick(&["name", "line", "recv", "kind", "of", "zz", "line", "kind"]);
                out.push_str(&format!("\"{k}\":"));
                match k {
                    "kind" if !r.chance(4) => out.push_str(r.pick(&[r#""call""#, r#""bind""#, r#""extends""#, r#""other""#])),
                    "line" if !r.chance(4) => out.push_str(&(r.next() % 5000).to_string()),
                    "name" | "recv" | "of" if !r.chance(4) => out.push_str(&format!("\"n{}\"", r.next() % 50)),
                    _ => value(r, 2, out),
                }
            }
            out.push('}');
        }
        let mut r = Rng(0x2545F4914F6CDD1D);
        let mut tried = 0;
        let mut typed_some = 0;
        for _ in 0..20_000 {
            let mut t = String::from("{");
            let fields = r.next() % 5;
            for i in 0..fields {
                if i > 0 {
                    t.push(',');
                }
                let k = r.pick(&["references", "references", "syntaxErrors", "other", "deep", "__logged", "x"]);
                t.push_str(&format!("\"{k}\":"));
                match k {
                    "references" if !r.chance(5) => {
                        t.push('[');
                        for j in 0..r.next() % 6 {
                            if j > 0 {
                                t.push(',');
                            }
                            reference(&mut r, &mut t);
                        }
                        t.push(']');
                    }
                    "deep" => {
                        let n = 125 + (r.next() % 6) as usize;
                        t.push_str(&"[".repeat(n));
                        t.push_str(&"]".repeat(n));
                    }
                    _ => value(&mut r, 0, &mut t),
                }
            }
            t.push('}');
            if r.chance(20) {
                let mut cut = (r.next() as usize) % t.len();
                while !t.is_char_boundary(cut) {
                    cut -= 1;
                }
                t.truncate(cut);
            }
            if r.chance(30) {
                t.push_str(r.pick(&[" x", ",", " ", "]"]));
            }
            tried += 1;
            // the calls pass's read
            same_as_value(&t);
            // the store's read: Some only where a Value parse of the whole object succeeds, and then the same fields
            let parsed: Option<serde_json::Map<String, Value>> = match serde_json::from_str::<Value>(&t) {
                Ok(Value::Object(o)) => Some(o),
                _ => None,
            };
            if let Some(x) = stage_extra(Some(&t)) {
                typed_some += 1;
                let o = parsed.unwrap_or_else(|| panic!("typed read of what a Value parse rejects: {t}"));
                assert!(!o.contains_key("__logged") && !o.contains_key("__unencodable"), "{t}");
                assert_eq!(x.syntax_errors.as_ref(), o.get("syntaxErrors"), "{t}");
                match (o.get("references"), &x.refs) {
                    (None, None) => {}
                    (Some(Value::Array(a)), Some(Some(l))) => {
                        assert_eq!(a.len(), l.len(), "{t}");
                        for (v, s) in a.iter().zip(l) {
                            for (k, f) in [("kind", &s.kind), ("name", &s.name), ("line", &s.line), ("recv", &s.recv), ("of", &s.of)] {
                                assert_eq!(v.get(k), f.as_ref().map(Any::to_value).as_ref(), "{t} {k}");
                                if let Some(f) = f {
                                    let mut b = Vec::new();
                                    f.put(&mut b);
                                    assert_eq!(b, okcode_okdb::wire::encode(&v[k]), "{t} {k}");
                                }
                            }
                        }
                    }
                    (Some(v), Some(None)) if !v.is_array() => {}
                    (a, b) => panic!("{t}: {a:?} vs {b:?}"),
                }
            }
        }
        assert!(typed_some > tried / 4, "{typed_some} of {tried} read typed: the generator is too broken to test anything");
    }
}
