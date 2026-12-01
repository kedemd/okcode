//! One file's record (workspace.js `files` map value), kept COMPACT in memory.
//!
//! JS: `{ ...row, ...extract(path, text), path, rel, hash, lossless, content? }` — the facade row
//! (path, size, mtime, hash?) spread with the extract() envelope.
//!
//! Memory is the point of this file: a workspace holds every record of the repository for as long
//! as it is open, so nothing here is a `serde_json::Value` tree (a generic JSON object costs many
//! times its data). Symbols are a typed `Sym` (strings boxed, numbers u32, presence in bitmasks),
//! shared behind an `Arc` so a record clones in O(1). Imports, exports and every other extract()
//! field (references, diagnostics, coverage, okAnalysis, …) are kept as compact JSON TEXT and parsed
//! only by the verbs that need them. `to_json` still reproduces the JS object.
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

// ── JSON-object access shared by symbols and plain JSON values ───────────────

/// Field access over a JS-shaped object: a `Value` or a compact `Sym` (helpers that read a symbol
/// also read FTS hits and regions, which stay `Value`s).
pub trait JsObj {
    fn field(&self, k: &str) -> Option<Cow<'_, Value>>;
    fn field_str(&self, k: &str) -> Option<&str>;
    fn field_f64(&self, k: &str) -> Option<f64>;
    /// JS truthiness of the field
    fn field_truthy(&self, k: &str) -> bool {
        self.field(k).map_or(false, |v| truthy(&v))
    }
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

impl<T: JsObj + ?Sized> JsObj for &T {
    fn field(&self, k: &str) -> Option<Cow<'_, Value>> {
        (**self).field(k)
    }
    fn field_str(&self, k: &str) -> Option<&str> {
        (**self).field_str(k)
    }
    fn field_f64(&self, k: &str) -> Option<f64> {
        (**self).field_f64(k)
    }
    fn field_truthy(&self, k: &str) -> bool {
        (**self).field_truthy(k)
    }
}

impl JsObj for Value {
    fn field(&self, k: &str) -> Option<Cow<'_, Value>> {
        self.get(k).map(Cow::Borrowed)
    }
    fn field_str(&self, k: &str) -> Option<&str> {
        self.get(k).and_then(Value::as_str)
    }
    fn field_f64(&self, k: &str) -> Option<f64> {
        self.get(k).and_then(Value::as_f64)
    }
}

// ── interned short strings (symbol kinds, languages) ────────────────────────

/// A process-wide interner for the few distinct short strings that repeat on every row (a symbol's
/// `kind`, a file's `lang`). Each distinct value is leaked once; values longer than 32 bytes are
/// never interned (the caller boxes them instead), so the set stays small.
pub fn intern(s: &str) -> Option<&'static str> {
    if s.len() > 32 {
        return None;
    }
    static SET: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut g = SET.get_or_init(|| Mutex::new(HashSet::new())).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&x) = g.get(s) {
        return Some(x);
    }
    if g.len() >= 4096 {
        return None;
    }
    let x: &'static str = Box::leak(s.to_string().into_boxed_str());
    g.insert(x);
    Some(x)
}

/// A short string that is usually one of a few values: interned when it can be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Short {
    Static(&'static str),
    Owned(Box<str>),
}
impl Short {
    pub fn new(s: &str) -> Short {
        match intern(s) {
            Some(x) => Short::Static(x),
            None => Short::Owned(s.into()),
        }
    }
    pub fn as_str(&self) -> &str {
        match self {
            Short::Static(s) => s,
            Short::Owned(s) => s,
        }
    }
}
impl Default for Short {
    fn default() -> Self {
        Short::Static("")
    }
}
impl std::ops::Deref for Short {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}
impl PartialEq<str> for Short {
    fn eq(&self, o: &str) -> bool {
        self.as_str() == o
    }
}
impl PartialEq<&str> for Short {
    fn eq(&self, o: &&str) -> bool {
        self.as_str() == *o
    }
}
impl serde::Serialize for Short {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}
impl std::fmt::Display for Short {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ── one symbol ───────────────────────────────────────────────────────────────

// String slots, in output order.
const S_NAME: usize = 0;
const S_PATH: usize = 1;
const S_PARENT: usize = 2;
const S_SIGNATURE: usize = 3;
const S_DOC: usize = 4;
const STR_KEYS: [&str; 5] = ["name", "path", "parent", "signature", "doc"];
// Number slots.
const NUM_KEYS: [&str; 4] = ["lineStart", "lineEnd", "start", "end"];

// Presence bits: 0..5 strings, 5..9 numbers, 9 kind, 10 exported.
const B_KIND: u16 = 1 << 9;
const B_EXPORTED: u16 = 1 << 10;
const fn b_str(i: usize) -> u16 {
    1 << i
}
const fn b_num(i: usize) -> u16 {
    1 << (5 + i)
}

/// One extracted symbol, compact. Known fields are typed; a known field holding an unexpected type,
/// and any field an analyser added, live in `rest` (rare) so `field()` and `to_json()` stay exact.
/// `has` = present with a typed value, `nul` = present as JSON null.
#[derive(Clone, Debug, Default)]
pub struct Sym {
    strs: [Option<Box<str>>; 5],
    kind: Short,
    nums: [u32; 4],
    exported: bool,
    has: u16,
    nul: u16,
    rest: Option<Box<Map<String, Value>>>,
}

impl Sym {
    /// From a JSON symbol (consumed: nothing is copied that can be moved). `file`, the symbol's
    /// own file as stored, is dropped when it is `rel` (the record knows it).
    pub fn from_value(v: Value, rel: Option<&str>) -> Sym {
        let Value::Object(o) = v else { return Sym::default() };
        Sym::from_map(o, rel)
    }

    pub fn from_map(o: Map<String, Value>, rel: Option<&str>) -> Sym {
        let mut s = Sym::default();
        let mut rest: Option<Map<String, Value>> = None;
        for (k, v) in o {
            if k == "file" && rel.is_some() && v.as_str() == rel {
                continue; // the record's own rel: implied
            }
            s.put(&mut rest, k, v);
        }
        s.finish(rest);
        s
    }

    /// Set one field (known fields typed, anything else into `rest`). `finish` once at the end.
    pub fn put(&mut self, rest: &mut Option<Map<String, Value>>, k: String, v: Value) {
        let mut spill = |k: String, v: Value| {
            rest.get_or_insert_with(Map::new).insert(k, v);
        };
        if let Some(i) = STR_KEYS.iter().position(|x| *x == k) {
            match v {
                Value::String(t) => {
                    self.strs[i] = Some(t.into_boxed_str());
                    self.has |= b_str(i);
                }
                Value::Null => self.nul |= b_str(i),
                other => spill(k, other),
            }
        } else if let Some(i) = NUM_KEYS.iter().position(|x| *x == k) {
            match &v {
                Value::Number(n) if n.as_u64().map_or(false, |u| u <= u32::MAX as u64) => {
                    self.nums[i] = n.as_u64().unwrap_or(0) as u32;
                    self.has |= b_num(i);
                }
                Value::Null => self.nul |= b_num(i),
                _ => spill(k, v),
            }
        } else if k == "kind" {
            match v {
                Value::String(t) => {
                    self.kind = Short::new(&t);
                    self.has |= B_KIND;
                }
                Value::Null => self.nul |= B_KIND,
                other => spill(k, other),
            }
        } else if k == "exported" {
            match v {
                Value::Bool(b) => {
                    self.exported = b;
                    self.has |= B_EXPORTED;
                }
                Value::Null => self.nul |= B_EXPORTED,
                other => spill(k, other),
            }
        } else {
            spill(k, v);
        }
    }

    pub fn finish(&mut self, rest: Option<Map<String, Value>>) {
        self.rest = rest.map(Box::new);
    }

    pub fn name(&self) -> Option<&str> {
        self.strs[S_NAME].as_deref()
    }
    pub fn path(&self) -> Option<&str> {
        self.strs[S_PATH].as_deref()
    }
    pub fn parent(&self) -> Option<&str> {
        self.strs[S_PARENT].as_deref()
    }
    pub fn signature(&self) -> Option<&str> {
        self.strs[S_SIGNATURE].as_deref()
    }
    pub fn doc(&self) -> Option<&str> {
        self.strs[S_DOC].as_deref()
    }
    pub fn kind(&self) -> Option<&str> {
        if self.has & B_KIND != 0 {
            Some(self.kind.as_str())
        } else {
            self.rest.as_ref().and_then(|r| r.get("kind")).and_then(Value::as_str)
        }
    }
    fn num(&self, i: usize) -> Option<f64> {
        if self.has & b_num(i) != 0 {
            Some(self.nums[i] as f64)
        } else {
            self.rest.as_ref().and_then(|r| r.get(NUM_KEYS[i])).and_then(Value::as_f64)
        }
    }
    pub fn line_start(&self) -> Option<f64> {
        self.num(0)
    }
    pub fn line_end(&self) -> Option<f64> {
        self.num(1)
    }

    /// The fields the store writes of a symbol (`Store::stage_record`), read in place: None when one of them is
    /// not typed here (a value of another type lives in `rest`) or the name is not a string.
    pub fn parts(&self) -> Option<SymParts<'_>> {
        if self.rest.is_some() || self.has & b_str(S_NAME) == 0 {
            return None;
        }
        let s = |i: usize| (self.has & b_str(i) != 0).then(|| self.strs[i].as_deref().unwrap_or(""));
        let n = |i: usize| if self.has & b_num(i) != 0 { Some(Some(self.nums[i])) } else if self.nul & b_num(i) != 0 { Some(None) } else { None };
        Some(SymParts {
            name: s(S_NAME).unwrap_or(""),
            kind: if self.has & B_KIND != 0 { Some(Some(self.kind.as_str())) } else if self.nul & B_KIND != 0 { Some(None) } else { None },
            line_start: n(0),
            line_end: n(1),
            start: n(2).flatten(),
            end: n(3).flatten(),
            path: s(S_PATH),
            parent: s(S_PARENT),
            signature: s(S_SIGNATURE),
            doc: s(S_DOC),
            exported: self.has & B_EXPORTED != 0 && self.exported,
        })
    }

    /// The JS object.
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        let put_str = |m: &mut Map<String, Value>, i: usize| {
            if self.has & b_str(i) != 0 {
                m.insert(STR_KEYS[i].into(), Value::String(self.strs[i].as_deref().unwrap_or("").to_string()));
            } else if self.nul & b_str(i) != 0 {
                m.insert(STR_KEYS[i].into(), Value::Null);
            }
        };
        put_str(&mut m, S_NAME);
        if self.has & B_KIND != 0 {
            m.insert("kind".into(), json!(self.kind.as_str()));
        } else if self.nul & B_KIND != 0 {
            m.insert("kind".into(), Value::Null);
        }
        for i in 0..4 {
            if self.has & b_num(i) != 0 {
                m.insert(NUM_KEYS[i].into(), json!(self.nums[i]));
            } else if self.nul & b_num(i) != 0 {
                m.insert(NUM_KEYS[i].into(), Value::Null);
            }
        }
        for i in [S_PATH, S_PARENT, S_SIGNATURE, S_DOC] {
            put_str(&mut m, i);
        }
        if self.has & B_EXPORTED != 0 {
            m.insert("exported".into(), json!(self.exported));
        } else if self.nul & B_EXPORTED != 0 {
            m.insert("exported".into(), Value::Null);
        }
        if let Some(r) = &self.rest {
            for (k, v) in r.iter() {
                m.insert(k.clone(), v.clone());
            }
        }
        Value::Object(m)
    }
}

/// [`Sym::parts`]: a field that is there as null is `Some(None)`.
pub struct SymParts<'a> {
    pub name: &'a str,
    pub kind: Option<Option<&'a str>>,
    pub line_start: Option<Option<u32>>,
    pub line_end: Option<Option<u32>>,
    /// (absent and null alike)
    pub start: Option<u32>,
    pub end: Option<u32>,
    pub path: Option<&'a str>,
    pub parent: Option<&'a str>,
    pub signature: Option<&'a str>,
    pub doc: Option<&'a str>,
    /// there and true
    pub exported: bool,
}

impl serde::Serialize for Sym {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        self.to_json().serialize(s)
    }
}

impl JsObj for Sym {
    fn field(&self, k: &str) -> Option<Cow<'_, Value>> {
        if let Some(i) = STR_KEYS.iter().position(|x| *x == k) {
            if self.has & b_str(i) != 0 {
                return Some(Cow::Owned(Value::String(self.strs[i].as_deref().unwrap_or("").to_string())));
            }
            if self.nul & b_str(i) != 0 {
                return Some(Cow::Owned(Value::Null));
            }
        } else if let Some(i) = NUM_KEYS.iter().position(|x| *x == k) {
            if self.has & b_num(i) != 0 {
                return Some(Cow::Owned(json!(self.nums[i])));
            }
            if self.nul & b_num(i) != 0 {
                return Some(Cow::Owned(Value::Null));
            }
        } else if k == "kind" {
            if self.has & B_KIND != 0 {
                return Some(Cow::Owned(json!(self.kind.as_str())));
            }
            if self.nul & B_KIND != 0 {
                return Some(Cow::Owned(Value::Null));
            }
        } else if k == "exported" {
            if self.has & B_EXPORTED != 0 {
                return Some(Cow::Owned(Value::Bool(self.exported)));
            }
            if self.nul & B_EXPORTED != 0 {
                return Some(Cow::Owned(Value::Null));
            }
        }
        self.rest.as_ref().and_then(|r| r.get(k)).map(Cow::Borrowed)
    }
    fn field_str(&self, k: &str) -> Option<&str> {
        if let Some(i) = STR_KEYS.iter().position(|x| *x == k) {
            if self.has & b_str(i) != 0 {
                return self.strs[i].as_deref();
            }
        } else if k == "kind" && self.has & B_KIND != 0 {
            return Some(self.kind.as_str());
        }
        self.rest.as_ref().and_then(|r| r.get(k)).and_then(Value::as_str)
    }
    fn field_f64(&self, k: &str) -> Option<f64> {
        if let Some(i) = NUM_KEYS.iter().position(|x| *x == k) {
            return self.num(i);
        }
        self.rest.as_ref().and_then(|r| r.get(k)).and_then(Value::as_f64)
    }
    fn field_truthy(&self, k: &str) -> bool {
        if let Some(i) = STR_KEYS.iter().position(|x| *x == k) {
            if self.has & b_str(i) != 0 {
                return self.strs[i].as_deref().map_or(false, |s| !s.is_empty());
            }
        } else if k == "exported" && self.has & B_EXPORTED != 0 {
            return self.exported;
        }
        self.field(k).map_or(false, |v| truthy(&v))
    }
}

// ── compact JSON text ────────────────────────────────────────────────────────

/// A JSON value kept as its serialized text (shared, immutable), parsed on demand. `None` = the
/// empty default (`[]` for a list, `{}` for an object), which costs nothing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Json(Option<Arc<str>>);

impl Json {
    pub fn from_value(v: &Value) -> Json {
        match v {
            Value::Array(a) if a.is_empty() => Json(None),
            Value::Object(o) if o.is_empty() => Json(None),
            Value::Null => Json(None),
            other => Json(serde_json::to_string(other).ok().map(Arc::from)),
        }
    }
    /// From JSON text already written (an empty list or object, or `null`, is the empty default).
    pub fn from_text(t: String) -> Json {
        match t.as_str() {
            "[]" | "{}" | "null" | "" => Json(None),
            _ => Json(Some(Arc::from(t))),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }
    fn parse(&self) -> Option<Value> {
        self.0.as_deref().and_then(|t| serde_json::from_str(t).ok())
    }
    /// As a list (`[]` when empty or not a list).
    pub fn list(&self) -> Vec<Value> {
        match self.parse() {
            Some(Value::Array(a)) => a,
            _ => Vec::new(),
        }
    }
    /// As an object (`{}` when empty or not an object).
    pub fn object(&self) -> Map<String, Value> {
        match self.parse() {
            Some(Value::Object(o)) => o,
            _ => Map::new(),
        }
    }
    pub fn list_value(&self) -> Value {
        Value::Array(self.list())
    }
    /// One member of an object.
    pub fn get(&self, k: &str) -> Option<Value> {
        // cheap pre-check: a key that is not in the text is not in the object
        let t = self.0.as_deref()?;
        if !t.contains(k) {
            return None;
        }
        self.object().remove(k)
    }
    /// The text itself (None: the empty default).
    pub fn text(&self) -> Option<&str> {
        self.0.as_deref()
    }
    pub fn bytes(&self) -> usize {
        self.0.as_deref().map_or(0, str::len)
    }
    /// The very same text (a clone of this one, not merely equal), so what was read from one holds for the other.
    pub fn same(&self, other: &Json) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

// ── the record ───────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct FileRecord {
    /// workspace-relative, `/`-separated (`path` and `rel` in JS are the same string)
    pub rel: String,
    pub size: u64,
    /// `null` in JS when the bytes were observed without a stat (ensureTexts) — re-verify next time.
    pub mtime: Option<f64>,
    /// uppercase hex SHA-1 of the bytes that were parsed
    pub hash: Option<String>,
    pub lang: String,
    pub lines: u64,
    pub symbols: Arc<[Sym]>,
    pub imports: Json,
    pub exports: Json,
    pub parsed: bool,
    /// false = opaque (binary, oversized, secret): hashed, never read
    pub indexed: bool,
    pub reason: Option<String>,
    pub lossless: bool,
    pub analyzer_version: Option<String>,
    /// every other extract() field, as one JSON object (in order)
    pub extra: Json,
    /// the bounded text cache (state::Index::cache_content) — never persisted
    pub content: Option<Arc<str>>,
    /// loaded from the store without its symbols yet (`Workspace::ensure_symbols` fills them in);
    /// a freshly ingested record is never pending
    pub syms_pending: bool,
    /// loaded without its imports/exports (they live in the store's `filedeps`; `Workspace::ensure_file_deps`
    /// fills them in where resolution needs them). A freshly ingested record is never pending.
    pub deps_pending: bool,
}

const TYPED: &[&str] = &[
    "path", "rel", "size", "mtime", "hash", "lang", "lines", "symbols", "imports", "exports", "parsed", "indexed", "reason",
    "lossless", "analyzerVersion", "content",
];

fn take_str(o: &mut Map<String, Value>, k: &str) -> Option<String> {
    match o.remove(k) {
        Some(Value::String(s)) => Some(s),
        _ => None,
    }
}

impl FileRecord {
    /// `{ ...row, ...parsed, path, rel, hash, lossless }` (workspace.js#ingestOne).
    pub fn from_extract(rel: &str, size: u64, mtime: Option<f64>, hash: Option<String>, parsed: Value, lossless: bool) -> FileRecord {
        let mut r = FileRecord::from_value(rel, parsed);
        r.size = size;
        r.mtime = mtime;
        r.hash = hash;
        r.lossless = lossless;
        r
    }

    /// From a stored row / any JS-shaped record object (consumed).
    pub fn from_value(rel: &str, v: Value) -> FileRecord {
        let o = match v {
            Value::Object(o) => o,
            _ => Map::new(),
        };
        FileRecord::from_map(rel, o, Vec::new())
    }

    /// From a record object plus symbols that arrived separately (store load: symbol rows).
    pub fn from_map(rel: &str, mut o: Map<String, Value>, more_symbols: Vec<Sym>) -> FileRecord {
        let num = |o: &Map<String, Value>, k: &str| o.get(k).and_then(Value::as_f64);
        let size = num(&o, "size").unwrap_or(0.0) as u64;
        let mtime = num(&o, "mtime");
        let lines = num(&o, "lines").unwrap_or(0.0) as u64;
        let flag = |o: &Map<String, Value>, k: &str, d: bool| o.get(k).and_then(Value::as_bool).unwrap_or(d);
        let parsed = flag(&o, "parsed", false);
        let indexed = flag(&o, "indexed", true);
        let lossless = flag(&o, "lossless", true);
        let hash = take_str(&mut o, "hash");
        let lang = take_str(&mut o, "lang").unwrap_or_else(|| "other".into());
        let reason = take_str(&mut o, "reason");
        let analyzer_version = take_str(&mut o, "analyzerVersion");
        let mut symbols: Vec<Sym> = match o.remove("symbols") {
            Some(Value::Array(a)) => a.into_iter().map(|s| Sym::from_value(s, Some(rel))).collect(),
            _ => Vec::new(),
        };
        if symbols.is_empty() {
            symbols = more_symbols;
        } else {
            symbols.extend(more_symbols);
        }
        let list = |v: Option<Value>| match v {
            Some(v @ Value::Array(_)) => Json::from_value(&v),
            _ => Json::default(),
        };
        let imports = list(o.remove("imports"));
        let exports = list(o.remove("exports"));
        o.retain(|k, _| !TYPED.contains(&k.as_str()));
        FileRecord {
            rel: rel.to_string(),
            size,
            mtime,
            hash,
            lang,
            lines,
            symbols: symbols.into(),
            imports,
            exports,
            parsed,
            indexed,
            reason,
            lossless,
            analyzer_version,
            extra: Json::from_value(&Value::Object(o)),
            content: None,
            syms_pending: false,
            deps_pending: false,
        }
    }

    pub fn hash_str(&self) -> Option<&str> {
        self.hash.as_deref()
    }

    /// One extract() field outside the typed ones (references, diagnostics, okAnalysis, …).
    pub fn extra_get(&self, k: &str) -> Option<Value> {
        self.extra.get(k)
    }

    /// Set (Some) or remove (None) extract() fields outside the typed ones.
    pub fn extra_update(&mut self, changes: &[(&str, Option<Value>)]) {
        let mut o = self.extra.object();
        for (k, v) in changes {
            match v {
                Some(v) => {
                    o.insert((*k).to_string(), v.clone());
                }
                None => {
                    o.shift_remove(*k);
                }
            }
        }
        self.extra = Json::from_value(&Value::Object(o));
    }

    /// The JS object (without `content` unless asked).
    pub fn to_json(&self, with_content: bool) -> Value {
        let mut m = Map::new();
        m.insert("path".into(), json!(self.rel));
        m.insert("size".into(), json!(self.size));
        m.insert("mtime".into(), json!(self.mtime));
        if let Some(h) = &self.hash {
            m.insert("hash".into(), json!(h));
        }
        m.insert("lang".into(), json!(self.lang));
        m.insert("lines".into(), json!(self.lines));
        m.insert("symbols".into(), Value::Array(self.symbols.iter().map(Sym::to_json).collect()));
        // A record whose imports were never loaded must not be saved as having none.
        if !self.deps_pending {
            m.insert("imports".into(), self.imports.list_value());
            m.insert("exports".into(), self.exports.list_value());
        }
        m.insert("parsed".into(), json!(self.parsed));
        m.insert("indexed".into(), json!(self.indexed));
        if let Some(r) = &self.reason {
            m.insert("reason".into(), json!(r));
        }
        if let Some(a) = &self.analyzer_version {
            m.insert("analyzerVersion".into(), json!(a));
        }
        for (k, v) in self.extra.object() {
            m.insert(k, v);
        }
        m.insert("rel".into(), json!(self.rel));
        m.insert("lossless".into(), json!(self.lossless));
        if with_content {
            if let Some(c) = &self.content {
                m.insert("content".into(), json!(&**c));
            }
        }
        Value::Object(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sym_round_trip_is_exact() {
        let v = json!({"file": "a.ts", "name": "f", "kind": "function", "lineStart": 3, "lineEnd": 9, "start": 10, "end": 90,
            "path": "C.f", "parent": null, "signature": "f()", "doc": "", "exported": true, "async": true, "lineX": 1.5});
        let s = Sym::from_value(v.clone(), Some("a.ts"));
        let mut want = v.as_object().unwrap().clone();
        want.remove("file");
        let got = s.to_json();
        assert_eq!(got.as_object().unwrap().len(), want.len());
        for (k, x) in &want {
            assert_eq!(got.get(k), Some(x), "{k}");
            assert_eq!(s.field(k).as_deref(), Some(x), "{k}");
        }
        assert_eq!(s.field_str("name"), Some("f"));
        assert_eq!(s.field_f64("lineEnd"), Some(9.0));
        assert!(!s.field_truthy("parent"));
        assert!(s.field_truthy("exported"));
        assert!(s.field("missing").is_none());
        // another file's symbol keeps its file
        let o = Sym::from_value(json!({"file": "b.ts", "name": 3, "lineStart": -1}), Some("a.ts"));
        assert_eq!(o.field("file").as_deref(), Some(&json!("b.ts")));
        assert_eq!(o.field("name").as_deref(), Some(&json!(3)));
        assert_eq!(o.field_f64("lineStart"), Some(-1.0));
    }

    /// The in-memory index's size is these structs times the repository: keep them small.
    #[test]
    fn compact_layout_guard() {
        assert!(std::mem::size_of::<Sym>() <= 136, "Sym grew to {} bytes", std::mem::size_of::<Sym>());
        assert!(std::mem::size_of::<Json>() <= 16);
        // a record clone shares its symbols and JSON text
        let r = FileRecord::from_value("a.ts", json!({"symbols": [{"name": "x"}], "imports": [{"from": "./b"}]}));
        let c = r.clone();
        assert!(Arc::ptr_eq(&r.symbols, &c.symbols));
    }

    #[test]
    fn record_round_trip() {
        let v = json!({"size": 5, "mtime": 1.5, "hash": "AB", "lang": "ts", "lines": 2, "symbols": [{"name": "x"}],
            "imports": [{"from": "./b"}], "exports": [], "parsed": true, "indexed": true, "references": [{"name": "y", "line": 1}],
            "lossless": true});
        let r = FileRecord::from_value("a.ts", v);
        assert_eq!(r.imports.list(), vec![json!({"from": "./b"})]);
        assert!(r.exports.is_empty());
        assert_eq!(r.extra_get("references"), Some(json!([{"name": "y", "line": 1}])));
        let j = r.to_json(false);
        assert_eq!(j["symbols"], json!([{"name": "x"}]));
        assert_eq!(j["references"], json!([{"name": "y", "line": 1}]));
        assert_eq!(j["rel"], json!("a.ts"));
    }
}
