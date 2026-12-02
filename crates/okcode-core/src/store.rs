//! Persistence for ONE workspace's code graph, in okdb (lib/store.js).
//!
//! One okdb ENVIRONMENT per workspace (`env_name_for(id)`); types `files` (metadata only, NO content),
//! `symbols` (key `rel::symPath::line`, indexed on `file` and `name`), `packages`. FTS `text` over
//! symbols (name/path/doc/signature) and, with `fts: full`, over `files.content` — a RESOLVED field
//! served by a batch resolver that asks the workspace's text cache first (`set_text_source`) and
//! reads the rest through the access facade. Embedding profiles index `files.prepared`.
//!
//! All okdb work runs on the db's owner thread through `DbHost::call`; `Store` itself is `Send + Sync`.
//! Requests use okdb's JS call shapes (see `Store::emb`).
use crate::db::DbHost;
use crate::error::{Error, Result};
use crate::fts_build::Builder;
use crate::record::FileRecord;
use indexmap::IndexMap;
use okcode_analysis::access::Access;
use okcode_analysis::chunk as chunkmod;
use okcode_analysis::embed::identity::{self, Parts};
use crate::db::{fn_marker, register_callback, BatchCall};
use okcode_okdb::wire::Pull;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

pub const FILES: &str = "files";
pub const SYMBOLS: &str = "symbols";
pub const PACKAGES: &str = "packages";
/// The link graph: one row per typed edge (`kind`: `call` today; implements/mentions later) — source
/// file, line, caller, name, target, status, via — indexed on target, file and name (workspace/calls.rs).
/// The link table before packs (STORE_FORMAT 3): dropped on the first open (the call graph is relinked).
pub const CALLS: &str = "links";
/// The link table: per file a pack of its link rows (key `p:<id36>`) and the reverse postings (term keys `tf:` /
/// `ts:` / `n:`), in ONE type (a type more would cost one of the env's types: the free tier allows 10).
pub const LINKPACK: &str = "linkpack";
/// Rows per chunk of a pack (see `packs_get`).
const PACK_ROWS: usize = 16;
/// The postings live in the pack type (distinct key prefixes).
const LINKREV: &str = LINKPACK;
/// Per file: the hash and symbol signature its `links` rows were resolved from.
pub const CALLFILES: &str = "linkfiles";
/// rel → `{ imports, exports }`: what import resolution reads, apart from the small file row every open reads.
pub const FILEDEPS: &str = "filedeps";
/// rel → `{ references }`: a file's raw call sites, read per file by the link build and `refs`.
pub const FILEREFS: &str = "filerefs";
/// The store layout this okcode writes (META `format`); any other existing store is rebuilt once.
const STORE_FORMAT: u64 = 4;
/// path → `{ id }`: the short integer id symbol and link rows carry instead of the path.
pub const FILEIDS: &str = "fileids";
/// small store-wide state (the file-id counter).
pub const META: &str = "okmeta";
const ID_COUNTER: &str = "fileids.next";
/// ids a process reserves at once (one guarded counter write per block)
const ID_BLOCK: u64 = 1024;
pub const FTS_NAME: &str = "text";
/// Above this many candidates fts.contains answers null and narrow() falls back to the target / a scan.
const CONTAINS_LIMIT: u64 = 9_007_199_254_740_991;
pub const CONTENT: &str = "content";
pub const PREPARED: &str = "prepared";

#[rustfmt::skip]
pub const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "can", "do", "does",
    "for", "from", "get", "how", "i", "if", "in", "into", "is", "it", "its",
    "of", "on", "or", "that", "the", "their", "then", "there", "these", "this",
    "to", "was", "we", "what", "when", "where", "which", "why", "will", "with",
    "you", "your",
];

const SLUG_MAX: usize = 40;

/// Rows per range read when a whole type is loaded (bounds the JSON alive at once).
const LOAD_PAGE: usize = 256;
/// The same for reads decoded in place (only bytes are alive per page, so a page can be larger).
const LOAD_PAGE_RAW: usize = 1024;
/// Rows per range of a parallel scan at least (`scan_rows_raw_par`).
const PAR_SCAN_MIN: usize = 1024;

/// store.js `fts` option.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FtsMode {
    #[default]
    Full,
    Symbols,
}

impl FtsMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            FtsMode::Full => "full",
            FtsMode::Symbols => "symbols",
        }
    }
}

/// The workspace's text cache, asked first by the content/prepared resolvers: (rel, hash) → text.
/// LOCKING: it runs on the db owner thread (inside `fts.flush`/`ready`/drains) and on the caller's thread
/// in `prefetch`. Callers must NEVER hold the workspace `ix` lock across `save_files`/`search`/`settle`,
/// or a source that takes `ix.read()` deadlocks (same thread, or owner thread vs. the blocked caller).
pub type TextSource = Arc<dyn Fn(&str, &str) -> Cached + Send + Sync>;

/// What the text cache answers. `Busy`: its lock was taken, so it may well hold the text.
pub enum Cached {
    Text(Arc<str>),
    Miss,
    Busy,
}

pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// `trigram` option: 'auto' | true | false.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TriMode {
    #[default]
    Auto,
    On,
    Off,
}

impl<'de> serde::Deserialize<'de> for TriMode {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Ok(TriMode::of(&Value::deserialize(d)?))
    }
}

impl TriMode {
    pub fn of(v: &Value) -> TriMode {
        match v {
            Value::Bool(true) => TriMode::On,
            Value::Bool(false) => TriMode::Off,
            Value::String(s) if s == "on" || s == "true" => TriMode::On,
            Value::String(s) if s == "off" || s == "false" => TriMode::Off,
            _ => TriMode::Auto,
        }
    }
}

/// 'auto': a local store builds grep's trigram index from this many indexed files...
pub const TRI_MIN_FILES: u64 = 10_000;
/// ... or this many bytes of indexed text. Below both, grep narrows with the word index (literals: as fast as the
/// trigram index at any size) or scans (regexes; ~0.2 s on django's 4.3k indexed files, 27 MB).
pub const TRI_MIN_BYTES: u64 = 100_000_000;

/// When grep's trigram index is built (see `TRI_MIN_FILES`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TriPolicy {
    pub mode: TriMode,
    pub min_files: u64,
    pub min_bytes: u64,
}

impl Default for TriPolicy {
    fn default() -> Self {
        TriPolicy { mode: TriMode::Auto, min_files: TRI_MIN_FILES, min_bytes: TRI_MIN_BYTES }
    }
}

impl TriPolicy {
    /// Wanted at this size: at or past either threshold; dropped only below 80% of both (no flapping around them).
    pub fn wants(&self, files: u64, bytes: u64, exists: bool) -> bool {
        match self.mode {
            TriMode::On => true,
            TriMode::Off => false,
            TriMode::Auto => {
                files >= self.min_files || bytes >= self.min_bytes || (exists && (files * 5 >= self.min_files * 4 || bytes * 5 >= self.min_bytes * 4))
            }
        }
    }

    /// From workspace options: `trigram`, `trigramMinFiles`, `trigramMinBytes`.
    pub fn from_options(o: &Value) -> TriPolicy {
        let d = TriPolicy::default();
        TriPolicy {
            mode: o.get("trigram").map(TriMode::of).unwrap_or(TriMode::Auto),
            min_files: o.get("trigramMinFiles").and_then(Value::as_u64).unwrap_or(d.min_files),
            min_bytes: o.get("trigramMinBytes").and_then(Value::as_u64).unwrap_or(d.min_bytes),
        }
    }
}

#[derive(Clone, Default)]
pub struct StoreOptions {
    pub id: String,
    /// embedding profiles as given (JSON; a custom embedder's JS function is registered on the db by lib/embedders.js)
    pub profiles: Vec<Value>,
    pub fts: FtsMode,
    pub log: Option<LogFn>,
    /// The opener scans the workspace and calls [`Store::scan_done`] after its initial scan: a fresh store over the
    /// native local filesystem then registers its content indexes only after that scan (see `fts_build.rs`).
    pub defer_content: bool,
    /// grep's trigram index: when it is built
    pub trigram: TriPolicy,
}

/// store.load() → `{ files, packages }` (insertion order = okdb key order).
#[derive(Clone, Debug, Default)]
pub struct Loaded {
    pub files: IndexMap<String, FileRecord>,
    pub packages: Vec<Value>,
}

/// store.saveFiles() → `{ written, failed: [{ rel, error }] }`.
#[derive(Clone, Debug, Default)]
pub struct SaveOutcome {
    pub written: usize,
    pub failed: Vec<(String, String)>,
}

/// asQuery(): a string, or `{ text?, vector?, identity? }`.
#[derive(Clone, Debug, Default)]
pub struct Query {
    pub text: Option<String>,
    pub vector: Option<Vec<f32>>,
    pub identity: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AskOptions {
    pub profile: Option<String>,
    pub limit: usize,
    pub text: bool,
}
impl Default for AskOptions {
    fn default() -> Self {
        AskOptions { profile: None, limit: 8, text: false }
    }
}

/// One quoted line (quoteLines): `{ line, n, text }`.
#[derive(Clone, Debug, PartialEq)]
pub struct Quote {
    pub line: usize,
    pub n: usize,
    pub text: String,
}

// ── small JS-semantics helpers ─────────────────────────────────────────────


/// An object of owned values, in order (`json!({ ... })` would serialize a copy of each).
fn obj<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Object(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().map_or(true, |f| f != 0.0 && !f.is_nan()),
        _ => true,
    }
}

/// JS `String(number)` for the values that occur (integers print without a fraction).
fn js_number(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 { "Infinity".into() } else { "-Infinity".into() }
    } else if f.fract() == 0.0 && f.abs() < 1e21 {
        format!("{}", f as i128)
    } else {
        format!("{f}")
    }
}

/// JS `String(v)`.
fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => js_number(n.as_f64().unwrap_or(f64::NAN)),
        // Array.prototype.toString: elements joined by ',', null as ''
        Some(Value::Array(a)) => a.iter().map(|x| if x.is_null() { String::new() } else { js_string(Some(x)) }).collect::<Vec<_>>().join(","),
        Some(Value::Object(o)) if o.contains_key("$re") => {
            format!("/{}/{}", js_string(o.get("$re")), o.get("flags").and_then(Value::as_str).unwrap_or(""))
        }
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

/// JS `Number(v)` for the JSON shapes that occur.
fn js_to_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => *b as u8 as f64,
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => {
            let t = s.trim_matches(is_js_space);
            if t.is_empty() { 0.0 } else { t.parse::<f64>().unwrap_or(f64::NAN) }
        }
        _ => f64::NAN,
    }
}

/// A non-negative count from a JS number: NaN -> 0, +Infinity/huge -> capped (never overflows `limit * 3`).
fn clamp_count(f: f64) -> usize {
    if f.is_nan() || f <= 0.0 { 0 } else { f.min(9_007_199_254_740_991.0) as usize }
}

fn is_js_space(c: char) -> bool {
    c != '\u{85}' && (c.is_whitespace() || c == '\u{FEFF}')
}

/// `s.slice(0, n)` in UTF-16 code units (a split surrogate pair is dropped, never emitted).
fn slice_utf16(s: &str, n: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in s.chars() {
        let w = c.len_utf16();
        if units + w > n {
            break;
        }
        units += w;
        out.push(c);
    }
    out
}

fn f64_of(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
}

/// symKey(rel, symPath, line): deterministic keys, so a re-scan overwrites rather than accumulating.
pub fn sym_key(rel: &str, sym_path: &str, line: &str) -> String {
    format!("{rel}::{sym_path}::{line}")
}

/// An id as a short key prefix (base 36).
pub fn fid36(id: u64) -> String {
    const D: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut n = id;
    let mut out = Vec::new();
    loop {
        out.push(D[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

fn unfid36(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 11 {
        return None;
    }
    let mut n: u64 = 0;
    for c in s.bytes() {
        let d = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'z' => c - b'a' + 10,
            _ => return None,
        } as u64;
        n = n.checked_mul(36)?.checked_add(d)?;
    }
    Some(n)
}

/// The path ↔ id map of a store (the `fileids` table, read once at open, extended as ids are
/// assigned or seen). Ids come from a store-wide counter, reserved in blocks under a version check,
/// so concurrent processes never hand out the same one; an id is never reused.
#[derive(Default)]
pub struct Ids {
    by_rel: HashMap<String, u64>,
    by_id: HashMap<u64, Arc<str>>,
    loaded: bool,
    /// this process's reserved, still unused ids: [next, end)
    next: u64,
    end: u64,
}

/// indexedText(v): the SYMBOLS index fields are written as strings whatever an analyser handed over.
pub fn indexed_text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => js_number(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::Object(o)) if o.contains_key("$re") => {
            format!("/{}/{}", js_string(o.get("$re")), o.get("flags").and_then(Value::as_str).unwrap_or(""))
        }
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
    }
}

// ── pure helpers (exported by store.js; used by the workspace too) ─────────

/// envNameFor(id): `okcode_` + slug, plus a short sha1 of the exact id when the slug changed it.
pub fn env_name_for(id: &str) -> Result<String> {
    use sha1::{Digest, Sha1};
    if id.is_empty() {
        return Err(Error::msg("a workspace id is required"));
    }
    let slug = identity::slug(id);
    let s: String = slug.chars().take(SLUG_MAX).collect();
    let tag = if s == id {
        String::new()
    } else {
        let d = Sha1::digest(id.as_bytes());
        let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
        format!("_{}", &hex[..8])
    };
    Ok(format!("okcode_{}{tag}", if s.is_empty() { "ws" } else { &s }))
}

/// queryTerms(query): lowercase terms, split on non-word, len > 1, stopwords out.
pub fn query_terms(query: &str) -> Vec<String> {
    query
        .to_lowercase()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
        .filter(|t| t.chars().count() > 1 && !STOPWORDS.contains(t))
        .map(String::from)
        .collect()
}

/// quoteLines(text, query, perFile = 3): the lines matching the MOST of the query's terms.
pub fn quote_lines(text: &str, query: &str, per_file: usize) -> Vec<Quote> {
    let terms = query_terms(query);
    let mut scored: Vec<Quote> = Vec::new();
    for (i, line) in text.split('\n').enumerate() {
        let low = line.to_lowercase();
        let n = terms.iter().filter(|t| low.contains(t.as_str())).count();
        if n > 0 {
            scored.push(Quote { line: i + 1, n, text: slice_utf16(line.trim_matches(is_js_space), 200) });
        }
    }
    scored.sort_by(|a, b| b.n.cmp(&a.n).then(a.line.cmp(&b.line)));
    scored.truncate(per_file);
    scored
}

/// asQuery(query) — OKCODE_BAD_QUERY (as Err) for anything but a string or `{ text?, vector?, identity? }`.
pub fn as_query(query: &Value) -> Result<Query> {
    let bad = |why: &str| Error::code("OKCODE_BAD_QUERY", format!("ask: {why}"));
    if let Value::String(s) = query {
        return Ok(Query { text: Some(s.clone()), vector: None, identity: None });
    }
    let Value::Object(o) = query else {
        return Err(bad("the query must be a string or { text?, vector? }"));
    };
    let mut vector = None;
    if let Some(v) = o.get("vector").filter(|v| !v.is_null()) {
        let Value::Array(a) = v else {
            return Err(bad("vector must be a Float32Array (or an array of numbers)"));
        };
        let vec: Vec<f32> = a.iter().map(|x| x.as_f64().map_or(f32::NAN, |f| f as f32)).collect();
        if vec.is_empty() {
            return Err(bad("vector is empty"));
        }
        vector = Some(vec);
    }
    let text = o.get("text").and_then(Value::as_str).filter(|t| !t.trim_matches(is_js_space).is_empty()).map(String::from);
    if text.is_none() && vector.is_none() {
        return Err(bad("needs text, a vector, or both"));
    }
    let identity = o.get("identity").and_then(Value::as_str).map(String::from);
    Ok(Query { text, vector, identity })
}

fn query_json(q: &Query) -> Value {
    json!({
        "text": q.text,
        "vector": q.vector.as_ref().map(|v| v.iter().map(|x| json!(*x as f64)).collect::<Vec<_>>()),
        "identity": q.identity,
    })
}

/// store.js's pure exports: envNameFor, quoteLines, queryTerms, asQuery.
pub fn call_pure(name: &str, args: &[Value]) -> Result<Value> {
    let a = |i: usize| args.get(i).unwrap_or(&Value::Null);
    match name {
        "envNameFor" => match a(0) {
            Value::String(s) => env_name_for(s).map(Value::String),
            _ => Err(Error::msg("a workspace id is required")),
        },
        "queryTerms" => Ok(json!(query_terms(&js_string(Some(a(0)))))),
        "quoteLines" => {
            let text = if truthy(Some(a(0))) { js_string(Some(a(0))) } else { String::new() };
            let all = quote_lines(&text, &js_string(Some(a(1))), usize::MAX);
            // `.slice(0, perFile)`: ToIntegerOrInfinity, a negative end counts from the back
            let n = all.len() as f64;
            let pf = js_to_number(a(2));
            let pf = if pf.is_nan() { 0.0 } else { pf.trunc() };
            let end = if pf < 0.0 { (n + pf).max(0.0) } else { pf.min(n) } as usize;
            Ok(Value::Array(all.into_iter().take(end).map(|q| json!({"line": q.line, "n": q.n, "text": q.text})).collect()))
        }
        "asQuery" => as_query(a(0)).map(|q| query_json(&q)),
        other => Err(Error::msg(format!("store.js has no pure export {other}"))),
    }
}

// ── chunking (analysis/chunk.js#headedChunks) ──────────────────────────────

/// The chunk strategy the store registers on the db under `chunk::STRATEGY`: chunks of the PREPARED
/// text (`//@ rel\n` + text), each headed with where it came from. Offsets (UTF-16) stay relative to
/// the prepared text. The store registers this as the Rust-side `okcode-symbols` strategy.
pub fn headed_chunks(text: &str) -> Vec<chunkmod::Chunk> {
    let mut body = text;
    let mut rel: Option<String> = None;
    let mut offset = 0usize;
    if text.starts_with(chunkmod::MARK) {
        let mark = chunkmod::MARK.len();
        match text.find('\n') {
            Some(nl) => {
                rel = Some(text[mark..nl.max(mark)].to_string());
                offset = text[..nl + 1].encode_utf16().count();
                body = &text[nl + 1..];
            }
            None => {
                // no newline: JS `text.slice(MARK.length, -1)` (drops the last char), body = the whole text, offset 0
                let mut end = text.len();
                if end > mark {
                    end -= text[mark..].chars().next_back().map_or(0, char::len_utf8);
                }
                rel = Some(text[mark..end.max(mark)].to_string());
            }
        }
    }
    let chunks = chunkmod::chunk_code(body, rel.as_deref());
    let Some(rel) = rel.filter(|r| !r.is_empty()) else { return chunks };
    let symbols: Vec<Value> = okcode_analysis::extract(&rel, Some(body)).get("symbols").and_then(Value::as_array).cloned().unwrap_or_default();
    // char offset -> line, once
    let mut line_at = vec![0usize];
    for (i, u) in body.encode_utf16().enumerate() {
        if u == 10 {
            line_at.push(i + 1);
        }
    }
    let line_of = |pos: usize| -> f64 {
        let (mut lo, mut hi) = (0usize, line_at.len() - 1);
        while lo < hi {
            let mid = (lo + hi + 1) >> 1;
            if line_at[mid] <= pos {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        (lo + 1) as f64
    };
    let span = |s: &Value| f64_of(s.get("lineEnd")).unwrap_or(f64::NAN) - f64_of(s.get("lineStart")).unwrap_or(f64::NAN);
    chunks
        .into_iter()
        .map(|c| {
            let line = line_of(c.start);
            let mut owner: Option<&Value> = None;
            for s in &symbols {
                let (ls, le) = (f64_of(s.get("lineStart")).unwrap_or(f64::NAN), f64_of(s.get("lineEnd")).unwrap_or(f64::NAN));
                if line < ls || line > le {
                    continue;
                }
                if owner.map_or(true, |o| span(s) < span(o)) {
                    owner = Some(s);
                }
            }
            let mut head = format!("// {rel}");
            if let Some(o) = owner {
                let name = if truthy(o.get("path")) { o.get("path") } else { o.get("name") };
                head.push_str(&format!(" \u{203a} {}", js_string(name)));
            }
            head.push('\n');
            if let Some(doc) = owner.and_then(|o| o.get("doc")).filter(|d| truthy(Some(d))) {
                head.push_str(&format!("// {}\n", slice_utf16(&js_string(Some(doc)), 200)));
            }
            chunkmod::Chunk { text: format!("{head}\n{}", c.text), start: c.start + offset, end: c.end + offset }
        })
        .collect()
}

// ── the store ──────────────────────────────────────────────────────────────

/// profile name -> { name, model, parts, dims, identity, pipeline, scoped, embedderName, error, pending, spec }
#[derive(Clone, Debug)]
struct ProfileState {
    name: String,
    model: Option<String>,
    parts: Parts,
    dims: Option<Value>,
    identity: Option<String>,
    pipeline: Option<String>,
    scoped: Option<String>,
    embedder_name: Option<String>,
    error: Option<String>,
    pending: Option<String>,
    spec: Value,
    /// which `addProfile` created this state (a stale attempt must not overwrite a newer one)
    gen: u64,
}

fn next_gen() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static G: AtomicU64 = AtomicU64::new(1);
    G.fetch_add(1, Ordering::Relaxed)
}

/// A dispatch that the native db does not offer (yet) answers "not implemented": where JS guards the call
/// with a feature check (`resolveModelDims`, `_durableIndexerStats`), that is "absent", not a failure.
fn not_implemented(e: &Error) -> bool {
    e.code.as_deref() == Some("OKCODE_NOT_IMPLEMENTED")
}

impl ProfileState {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "model": self.model,
            "parts": self.parts.to_json(),
            "dims": self.dims,
            "identity": self.identity,
            "pipeline": self.pipeline,
            "scoped": self.scoped,
            "embedderName": self.embedder_name,
            "error": self.error,
            "pending": self.pending,
            "spec": self.spec,
        })
    }
}

enum Attach {
    Done,
    Wait(String),
}

/// Text the resolvers may use WITHOUT reading through the access facade. A facade read can be served
/// by the JS thread, and the resolvers run on the db owner thread — which a JS thread blocked in a
/// sync store call is waiting on. So the threads that save files (never the JS thread, never the owner)
/// read what the text cache lacks BEFORE handing the rows over, and leave it here (bounded, oldest out).
#[derive(Default)]
struct Stash {
    map: IndexMap<String, (String, Arc<str>)>,
    bytes: usize,
}

/// What a store keeps for its resolvers beyond the workspace's own text cache. Overflow costs only a
/// facade read later (the item is retried), never a lost document, so this stays small.
const STASH_MAX_BYTES: usize = 32 << 20;

impl Stash {
    fn put(&mut self, rel: &str, hash: &str, text: Arc<str>) {
        if let Some((_, old)) = self.map.shift_remove(rel) {
            self.bytes -= old.len();
        }
        self.bytes += text.len();
        self.map.insert(rel.to_string(), (hash.to_string(), text));
        while self.bytes > STASH_MAX_BYTES && self.map.len() > 1 {
            if let Some((_, (_, old))) = self.map.shift_remove_index(0) {
                self.bytes -= old.len();
            }
        }
    }
    fn get(&self, rel: &str, hash: &str) -> Option<Arc<str>> {
        self.map.get(rel).filter(|(h, _)| h == hash).map(|(_, t)| t.clone())
    }
    fn forget(&mut self, rel: &str) {
        if let Some((_, old)) = self.map.shift_remove(rel) {
            self.bytes -= old.len();
        }
    }
}

/// Sync store calls in flight (the JS thread is blocked on the db owner thread for each).
static SYNC_PENDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Marks a sync store call (JS thread blocked on the owner) for as long as it lives.
pub struct SyncGuard;
impl SyncGuard {
    pub fn enter() -> SyncGuard {
        SYNC_PENDING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        SyncGuard
    }
}
impl Drop for SyncGuard {
    fn drop(&mut self) {
        SYNC_PENDING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Code of a resolver item whose content is still being read: okdb holds and retries such items
/// (`FIELD_RESOLVER_PENDING`) instead of recording an FTS error and dropping the document.
const PENDING: &str = "FIELD_RESOLVER_PENDING";

/// A text a resolver asked the facade for. Keyed by the facade too: two stores in one process
/// index the same names (consecutive tests), and a read left in flight by one facade must never stall another.
struct Slot {
    since: std::time::Instant,
    /// None while the read is in flight, or waiting to be read again (`retry`)
    got: Option<Got>,
    /// the last read failed: not again before `.0`; the pause was `.1` (50 ms doubling to 5 s)
    retry: Option<(std::time::Instant, std::time::Duration)>,
}

/// `h` is what okcode records: the sha1 of the bytes, upper-case hex (a store caller's own hashes cannot be checked).
fn hash_matches(bytes: &[u8], h: &str) -> bool {
    h.len() != 40 || !h.bytes().all(|b| b.is_ascii_hexdigit()) || crate::workspace::state::sha1_upper(bytes).eq_ignore_ascii_case(h)
}

/// META's record of the files a content index could not be given the recorded text of: rel -> that row's hash. A
/// trigram index keeps such a file as `unvouched`; okdb's WORD index has no such state (it skips the file and keeps what
/// it had), so every answer that trusts the word index adds these. okdb only ever receives the error after the record is
/// committed (`owner_read`), so an index that got past the change has its record in META, whichever process drained it
/// and however it died. An entry goes once the row's hash changed (the index lags then, until it is indexed anew or fails
/// anew, with its own record).
const UNREAD_KEY: &str = "fts.unread";
/// More than this: the word index is not trusted at all.
const UNREAD_MAX: usize = 2000;

/// None = too many to list, or META not readable: do not trust the word index.
fn unread(db: &DbHost, env: &str) -> Option<HashSet<String>> {
    let row = db.call("env", Some(env), "get", vec![json!(META), json!(UNREAD_KEY)]).ok()?;
    if row.get("all") == Some(&Value::Bool(true)) {
        return None;
    }
    Some(row.get("files").and_then(Value::as_object).into_iter().flatten().map(|(k, _)| k.clone()).collect())
}

/// Commit the record of `items` (rel, hash); true = it is in META. Never on the db owner thread, never holding a lock.
fn record_unread(db: &DbHost, env: &str, items: &[(String, String)]) -> bool {
    for _ in 0..16 {
        let Ok(e) = db.call("env", Some(env), "getEntry", vec![json!(META), json!(UNREAD_KEY)]) else { return false };
        let v = e.get("value").cloned().unwrap_or(Value::Null);
        let mut files: Map<String, Value> = v.get("files").and_then(Value::as_object).cloned().unwrap_or_default();
        if v.get("all") == Some(&Value::Bool(true)) || items.iter().all(|(r, h)| files.get(r) == Some(&json!(h))) {
            return true;
        }
        let keys: Vec<String> = files.keys().cloned().collect();
        if let Ok(Value::Array(rows)) = db.call("env", Some(env), "getMany", vec![json!(FILES), json!(keys)]) {
            for (k, row) in keys.iter().zip(&rows) {
                if row_str(row, "hash").map(|h| json!(h)).as_ref() != files.get(k) {
                    files.remove(k);
                }
            }
        }
        files.extend(items.iter().map(|(r, h)| (r.clone(), json!(h))));
        let v = if files.len() > UNREAD_MAX { json!({ "all": true }) } else { json!({ "files": files }) };
        let act = match e.get("version").and_then(Value::as_u64) {
            Some(ver) => json!({ "action": "put", "args": [META, UNREAD_KEY, v, { "ifVersion": ver }] }),
            None => json!({ "action": "create", "args": [META, UNREAD_KEY, v] }),
        };
        if db.call("env", Some(env), "commit", vec![json!([act])]).is_ok() {
            return true;
        }
    }
    false
}

/// What `owner_read` answers for one file.
#[derive(Debug, PartialEq)]
pub(crate) enum Got {
    /// the bytes, and their sha1 is the row's hash
    Text(Vec<u8>),
    /// not readable now (None), or not what the row says (other bytes: changed since): never vouched as any text
    Unreadable(Option<Vec<u8>>),
    /// read in flight: ask again
    Pending,
}

/// A facade read's answer for the resolver. A busy text cache is no proof the text is gone: an unreadable file is asked
/// for there once more (`again`), and stays pending while it is still busy. (owner_read has already recorded it in
/// `fts.unread`: at worst one candidate too many, never one too few.)
fn settle_read(got: Got, again: impl FnOnce() -> Cached) -> std::result::Result<Option<String>, Got> {
    match got {
        Got::Text(b) => Ok(Some(String::from_utf8_lossy(&b).into_owned())),
        Got::Pending => Err(Got::Pending),
        unreadable => match again() {
            Cached::Text(t) => Ok(Some(t.to_string())),
            Cached::Busy => Err(Got::Pending),
            Cached::Miss => Err(unreadable),
        },
    }
}

#[cfg(test)]
mod settle_read_tests {
    use super::*;

    #[test]
    fn a_busy_text_cache_never_makes_a_file_unreadable() {
        let no = || Got::Unreadable(None);
        assert_eq!(settle_read(no(), || Cached::Busy), Err(Got::Pending));
        assert_eq!(settle_read(no(), || Cached::Text("t".into())), Ok(Some("t".into())));
        assert_eq!(settle_read(Got::Unreadable(Some(b"x".to_vec())), || Cached::Miss), Err(Got::Unreadable(Some(b"x".to_vec()))));
        // a text or a pending read never asks again
        assert_eq!(settle_read(Got::Text(b"r".to_vec()), || unreachable!()), Ok(Some("r".into())));
        assert_eq!(settle_read(Got::Pending, || unreachable!()), Err(Got::Pending));
    }
}

/// By (facade, store, rel, hash): the store too, as an answer is an error only once ITS META has the record.
static READS: std::sync::Mutex<Option<HashMap<String, Slot>>> = std::sync::Mutex::new(None);
/// A read in flight longer than this is given up (a hung facade: the next ask reads again), and one delivered but not
/// asked for that long is dropped.
const READ_KEEP: std::time::Duration = std::time::Duration::from_secs(300);

/// Commit the record of unreadable items; true = durable.
pub(crate) type Record = Arc<dyn Fn(&[(String, String)]) -> bool + Send + Sync>;

fn fac_id(acc: &Arc<dyn Access>) -> usize {
    Arc::as_ptr(acc) as *const () as usize
}

/// Forget every read of this facade (a build stopped or gave up, a reset, a close): a late delivery is dropped.
pub(crate) fn purge_reads(acc: &Arc<dyn Access>) {
    let pre = format!("{:x}\0", fac_id(acc));
    if let Some(m) = READS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        m.retain(|k, _| !k.starts_with(&pre));
    }
}

/// The resolvers' last-resort facade read, on the db owner thread. The facade may need the JS thread,
/// which may be blocked on this very thread by a sync call, so this NEVER waits: it takes what an earlier
/// call's background read delivered, starts reads for the rest, and reports those as pending. The
/// caller marks such items `FIELD_RESOLVER_PENDING`, which okdb retries; nothing is dropped.
/// `Unreadable` is answered only once `record` (on the reader thread, which holds no lock then: the owner keeps
/// answering PENDING and is free to run the commit) said it is durable; until then the item stays pending.
pub(crate) fn owner_read(acc: &Arc<dyn Access>, store: &str, record: &Record, items: Vec<(String, String)>) -> Vec<Got> {
    use std::time::{Duration, Instant};
    let sync_pending = SYNC_PENDING.load(std::sync::atomic::Ordering::SeqCst) > 0;
    let fac = fac_id(acc);
    let pre = format!("{fac:x}\0{store}\0");
    let key = move |r: &str, h: &str| format!("{pre}{r}\0{h}");
    let mut out = Vec::with_capacity(items.len());
    let mut start: Vec<(String, String)> = Vec::new();
    {
        let mut g = READS.lock().unwrap_or_else(|e| e.into_inner());
        let m = g.get_or_insert_with(HashMap::new);
        m.retain(|_, s| s.since.elapsed() < READ_KEEP);
        // A batch is retried until EVERY item resolves: delivered reads are handed out (and dropped)
        // only once the whole batch is here, or a half-done batch would discard its finished reads on
        // each retry and never complete.
        let complete = items.iter().all(|(r, h)| m.get(&key(r, h)).is_some_and(|s| s.got.is_some()));
        for (r, h) in &items {
            let k = key(r, h);
            let (done, due) = m.get(&k).map_or((false, true), |s| (s.got.is_some(), s.retry.is_some_and(|(t, _)| Instant::now() >= t)));
            if done && complete {
                out.push(m.remove(&k).and_then(|s| s.got).unwrap_or(Got::Pending));
                continue;
            }
            if !done && due && !sync_pending {
                let pause = m.get(&k).and_then(|s| s.retry).map(|(_, d)| d);
                // in flight: due again only if it fails (`pause` is kept for the next one)
                let far = pause.map(|d| (Instant::now() + READ_KEEP, d));
                m.insert(k, Slot { since: Instant::now(), got: None, retry: far });
                start.push((r.clone(), h.clone()));
            }
            out.push(Got::Pending);
        }
    }
    if !start.is_empty() {
        let (a, record) = (acc.clone(), record.clone());
        std::thread::spawn(move || {
            let rels: Vec<String> = start.iter().map(|(r, _)| r.clone()).collect();
            let got = a.read(&rels).ok();
            // a failed read is not "no content", and neither is an unreadable file nobody recorded: not published
            let mut publish: Vec<(String, Got)> = Vec::new();
            let mut bad: Vec<((String, String), Got)> = Vec::new();
            let mut failed: Vec<String> = Vec::new();
            match got {
                None => failed.extend(start.iter().map(|(r, h)| key(r, h))),
                Some(got) => {
                    let mut have: HashMap<String, Vec<u8>> = got.into_iter().collect();
                    for (r, h) in &start {
                        // what the row says, or nothing: a file the facade did not return (unreadable, gone) or whose
                        // bytes are not the row's (changed since the row was written) is never handed over as text
                        match have.remove(r) {
                            Some(b) if hash_matches(&b, h) => publish.push((key(r, h), Got::Text(b))),
                            other => bad.push(((r.clone(), h.clone()), Got::Unreadable(other))),
                        }
                    }
                }
            }
            if !bad.is_empty() {
                // purged meanwhile (stop, close): nobody will be answered, so nothing is written either
                bad.retain(|((r, h), _)| READS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains_key(&key(r, h))));
                let items: Vec<(String, String)> = bad.iter().map(|(i, _)| i.clone()).collect();
                if items.is_empty() || record(&items) {
                    publish.extend(bad.into_iter().map(|((r, h), g)| (key(&r, &h), g)));
                } else {
                    failed.extend(items.iter().map(|(r, h)| key(r, h)));
                }
            }
            let mut g = READS.lock().unwrap_or_else(|e| e.into_inner());
            let m = g.get_or_insert_with(HashMap::new);
            for (k, got) in publish {
                // (purged meanwhile: dropped)
                if let Some(s) = m.get_mut(&k) {
                    (s.since, s.got) = (Instant::now(), Some(got));
                }
            }
            for k in failed {
                if let Some(s) = m.get_mut(&k).filter(|s| s.got.is_none()) {
                    let d = s.retry.map_or(Duration::from_millis(50), |(_, d)| (d * 2).min(Duration::from_secs(5)));
                    (s.since, s.retry) = (Instant::now(), Some((Instant::now() + d, d)));
                }
            }
        });
    }
    out
}

/// okdb trigram `contains(.., {detail: true})`: candidates = keys ∪ unvouched ∪ pending.
#[derive(Debug, Default, Clone)]
pub struct TriCandidates {
    pub keys: Vec<String>,
    pub unvouched: Vec<String>,
    pub pending: Vec<String>,
}

/// Files written between two compactions of the full-text live tiers by the save path (see `save_records`).
const COMPACT_EVERY: usize = 1000;

pub struct Store {
    pub id: String,
    pub env_name: String,
    pub fts_mode: FtsMode,
    db: Arc<DbHost>,
    access: Arc<dyn Access>,
    fts: bool,
    content_fts: bool,
    /// this okdb has trigram indexes and the store is `fts: full`: `tri` is (being) built
    tri_supported: bool,
    /// the trigram index is wanted now ('auto': decided by the size of what is indexed, see `scan_done`)
    tri_wanted: std::sync::atomic::AtomicBool,
    tri_policy: TriPolicy,
    /// (indexed files, bytes) at the last scan
    tri_size: Mutex<Option<(u64, u64)>>,
    /// okdb answers `containsQuery` (capabilities().containsQuery) over `tri`
    tri_query: bool,
    /// builds of the content indexes (fts_build.rs)
    builder: Arc<Builder>,
    /// a fresh store whose content indexes are registered and built after the initial scan (`scan_done`)
    content_deferred: std::sync::atomic::AtomicBool,
    /// when the word index last answered READY (kept for a second, like `Builder::usable`)
    content_ready_at: Mutex<Option<std::time::Instant>>,
    /// a fresh store whose symbol index is registered and built after the initial scan (`scan_done`)
    sym_deferred: std::sync::atomic::AtomicBool,
    /// when the symbol index last answered READY
    sym_ready_at: Mutex<Option<std::time::Instant>>,
    /// containsQuery threw INVALID_FTS / NOT_FOUND once: logged, not asked again
    cq_failed: std::sync::atomic::AtomicBool,
    /// `db.role.processors !== false`: this process drains derived work (FTS, embeddings)
    drains: bool,
    /// `db.role.engines !== false`: this process may create/repair a profile's embedder and pipeline
    creates: bool,
    text_source: Arc<RwLock<Option<TextSource>>>,
    stash: Arc<Mutex<Stash>>,
    profiles: Mutex<IndexMap<String, ProfileState>>,
    /// profile name -> the in-flight attach attempt (concurrent callers wait for it, as in JS)
    attaching: Mutex<HashMap<(String, u64), Arc<Attempt>>>,
    log: LogFn,
    /// path ↔ id of symbol and link rows (see `fid`)
    ids: RwLock<Ids>,
    /// symbol writes begun and finished (`save_staged`). A read started ahead (`prefetch`) answers only when none
    /// was in flight as it started and neither has moved since.
    sym_writes: [std::sync::atomic::AtomicU64; 2],
    /// held while `ids` are read in (`ids_ensure`)
    ids_loading: Mutex<()>,
    /// a symbol scan started before it is asked for (`prefetch_matching`)
    prefetch: Mutex<Option<Prefetch>>,
    /// okdb filters range reads by text (`range_match_supported`)
    range_match: bool,
    /// `symbols_matching`'s last scan: (okdb filtered it by text, rows okdb sent) — what `symbolStream` reports (tests)
    last_stream: Mutex<(bool, u64)>,
}

/// `symbols_matching` running ahead: what it was asked as, the writes begun (= finished) when it started, its thread.
struct Prefetch {
    key: String,
    at: u64,
    handle: std::thread::JoinHandle<Result<Vec<Value>>>,
}

/// A symbol write: counted as begun now, as finished when dropped (`Store::sym_writes`).
struct WriteMark<'a>(&'a [std::sync::atomic::AtomicU64; 2]);
impl<'a> WriteMark<'a> {
    fn new(n: &'a [std::sync::atomic::AtomicU64; 2]) -> WriteMark<'a> {
        n[0].fetch_add(1, Ordering::SeqCst);
        WriteMark(n)
    }
}
impl Drop for WriteMark<'_> {
    fn drop(&mut self) {
        self.0[1].fetch_add(1, Ordering::SeqCst);
    }
}

/// One in-flight attach attempt: its waiters block on `done` until the leader publishes the outcome.
struct Attempt {
    done: std::sync::Condvar,
    outcome: Mutex<Option<ProfileState>>,
}

fn fts_config(fields: &[&str]) -> Value {
    json!({ "fields": fields, "tokenizer": { "stopwords": STOPWORDS } })
}

/// An fts.list entry whose build was interrupted: neither READY nor being built (nor failed for good).
pub(crate) fn interrupted(e: &Value) -> bool {
    !matches!(e.get("status").and_then(Value::as_str), Some("ready") | Some("error")) && e.get("building") != Some(&Value::Bool(true))
}

/// The symbol index: name, path, doc and signature.
fn sym_fts_config() -> Value {
    fts_config(&["name", "path", "doc", "signature"])
}

fn shape(c: Option<&Value>) -> String {
    let join = |v: Option<&Value>| -> String {
        v.and_then(Value::as_array).map(|a| a.iter().map(|x| js_string(Some(x))).collect::<Vec<_>>().join(",")).unwrap_or_default()
    };
    let kind = c.and_then(|c| c.get("kind")).and_then(Value::as_str).unwrap_or("word");
    format!("{kind}|{}|{}", join(c.and_then(|c| c.get("fields"))), join(c.and_then(|c| c.get("tokenizer")).and_then(|t| t.get("stopwords"))))
}

/// The trigram index over file content (grep's sound substring pre-filter, okdb `kind: 'trigram'`).
pub const TRI_NAME: &str = "tri";

fn tri_config() -> Value {
    json!({ "kind": "trigram", "fields": [CONTENT] })
}

/// May grep build and ask a trigram index? Only an okdb whose builds park and are fenced (`buildParks`): with an earlier
/// one a build over a resolved field re-reads everything on every pending read, and a peer's open can clear it under a
/// READY. An existing `tri` is dropped otherwise (and when it is not a trigram index): such an okdb keeps it up as a
/// second word index over all content, and an okdb with `buildParks` rebuilds it on return anyway.
fn trigram_supported(db: &Arc<DbHost>, env_name: &str, log: &LogFn, caps: Option<FtsCaps>, builder: &Builder) -> bool {
    let ok = caps.is_some_and(|c| c.detail && c.parks);
    if let Some(e) = builder.entry(TRI_NAME) {
        if !ok || e.get("config").and_then(|c| c.get("kind")).and_then(Value::as_str) != Some("trigram") {
            let _ = db.call("fts", None, "drop", vec![json!(FILES), json!(TRI_NAME), json!(env_name)]);
            log("[okcode] dropped a content index `tri` this okdb cannot use as a trigram index");
        }
    }
    ok
}

/// `fts.capabilities()` (okdb with containsQuery and later): feature detection without probing.
#[derive(Debug, Clone, Copy, Default)]
pub struct FtsCaps {
    /// `contains(.., {detail: true})` on trigram indexes
    pub detail: bool,
    /// `containsQuery`
    pub query: bool,
    /// builds park on a pending resolver, one owner per index, READY fenced (fts-trigram.md §16)
    pub parks: bool,
}

/// Does this okdb filter a range read by text (the range `match` option; `bridge.info` lists `rangeMatch` in `features`)? An
/// okdb without the list cannot. `OKCODE_RANGE_MATCH=0` turns its use off (tests compare both paths).
fn range_match_supported(db: &Arc<DbHost>) -> bool {
    if std::env::var_os("OKCODE_RANGE_MATCH").is_some_and(|v| v == "0") {
        return false;
    }
    let info = db.call("bridge", None, "info", vec![]).ok();
    info.as_ref().and_then(|v| v.get("features")).and_then(Value::as_array).is_some_and(|f| f.iter().any(|x| x.as_str() == Some("rangeMatch")))
}

/// Is `text` (lowercased) one okdb's range `match` may filter on? Only a non-empty ASCII one: okdb lowercases the stored text
/// with its own build's Unicode tables, okcode the query with its own; for an ASCII query the two cannot disagree (the only
/// characters that lowercase into ASCII are ASCII, U+212A KELVIN SIGN and U+0130), so okdb never drops a row okcode keeps. A
/// query with any other character is matched here on every row.
pub(crate) fn okdb_filters(text: &str) -> bool {
    !text.is_empty() && text.is_ascii()
}

/// None = this okdb has no `capabilities()` (or it threw): probe as before.
fn fts_caps(db: &Arc<DbHost>) -> Option<FtsCaps> {
    let v = db.call("fts", None, "capabilities", vec![]).ok()?;
    let o = v.as_object()?;
    let t = |k: &str| o.get(k) == Some(&json!(true));
    Some(FtsCaps { detail: t("containsDetail"), query: t("containsQuery"), parks: t("buildParks") })
}

fn ensure_fts(db: &Arc<DbHost>, env_name: &str, ty: &str, config: &Value, drains: bool, log: &LogFn) -> bool {
    ensure_fts_named(db, env_name, ty, FTS_NAME, config, drains, log)
}

fn ensure_fts_named(db: &Arc<DbHost>, env_name: &str, ty: &str, name: &str, config: &Value, drains: bool, log: &LogFn) -> bool {
    let en = Some(env_name);
    let step = (|| -> Result<()> {
        let current = db
            .call("fts", None, "list", vec![json!(ty), json!(env_name)])?
            .as_array()
            .and_then(|l| l.iter().find(|x| x.get("name").and_then(Value::as_str) == Some(name)).cloned());
        let want = shape(Some(config));
        if let Some(cur) = &current {
            if shape(cur.get("config").filter(|c| !c.is_null())) != want {
                let _ = db.call("fts", None, "drop", vec![json!(ty), json!(name), json!(env_name)]);
            }
        }
        db.call("fts", None, "ensure", vec![json!(ty), json!(name), config.clone(), json!(env_name)]).map(|_| ())
    })();
    let _ = en;
    let mut outcome: std::result::Result<(), String> = match step {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.code.as_deref(), Some("FIELD_RESOLVER_PENDING") | Some("FTS_BUILD_CONTINUE")) => {
            // The index is registered. okdb-node's `ensure` (the JS `await db.fts.ensure`) finishes the
            // build whatever the processor role, so every process drives it here, not only a draining one.
            let first = if e.code.as_deref() == Some("FIELD_RESOLVER_PENDING") && !crate::db::build_parked(&e) { Some(Value::Bool(true)) } else { None };
            crate::db::drive_build(db, ty, name, env_name, first).map_err(|e| e.message)
        }
        Err(e) => Err(e.message),
    };
    if outcome.is_ok() && drains {
        // Searching before the index is ready looks exactly like "no such symbol", so a process that
        // drains waits for it. One that does not must not: nothing here would ever make it ready.
        let _ = db.call("fts", Some(env_name), "ready", vec![json!(ty), json!(name), json!(env_name)]);
    }
    match std::mem::replace(&mut outcome, Ok(())) {
        Ok(()) => true,
        Err(m) => {
            log(&format!("[okcode] {name} index on {ty} unavailable: {m}"));
            db.call("fts", None, "has", vec![json!(ty), json!(name), json!(env_name)]).ok().and_then(|v| v.as_bool()).unwrap_or(false)
        }
    }
}


/// The call graph's lock file of an env (workspace/calls.rs `sync_lock`), let go of with the env.
pub(crate) fn remove_links_lock(db: &DbHost, env_name: &str) {
    let _ = std::fs::remove_file(db.path().join(format!("{env_name}.links.lock")));
}

/// okdb's order of string keys (length-prefixed in its key encoding): by length, then bytes.
fn key_order(a: &str, b: &str) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// The arguments of an index lookup, `byIndex` (rows whose index `field` starts with `prefix`, in index order, at most
/// `limit`): an env read, served on the calling thread like any other (a `query` goes through the owner thread, behind
/// whatever it is doing: a build, a commit).
fn by_index(ty: &str, field: &str, prefix: Value, limit: Option<usize>) -> Vec<Value> {
    let mut o = Map::new();
    o.insert("prefix".into(), Value::Array(vec![prefix]));
    if let Some(n) = limit {
        o.insert("limit".into(), json!(n));
    }
    vec![json!(ty), json!([field]), Value::Object(o)]
}

fn row_str<'a>(row: &'a Value, k: &str) -> Option<&'a str> {
    row.get(k).and_then(Value::as_str)
}

/// One file's rows, already encoded as the put actions of its commit (the stale symbol removes go first).
struct StagedBytes {
    rel: String,
    /// for `prefetch`: the row's `indexed` and `hash`
    indexed: bool,
    hash: String,
    warnings: Vec<String>,
    bad: Option<String>,
    logged: bool,
    /// `{action: "put", args: [type, key, row]}` after one another, MessagePack, and how many
    puts: Vec<u8>,
    n_puts: usize,
}

/// The head of a put action up to its key: `{action: "put", args: [ty, ` (key, then value follow).
fn put_head(ty: &str, o: &mut Vec<u8>) {
    use okcode_okdb::wire::put;
    put::map(2, o);
    put::str("action", o);
    put::str("put", o);
    put::str("args", o);
    put::arr(3, o);
    put::str(ty, o);
}

/// `json!(n)` of a u64
fn put_u64(n: u64, o: &mut Vec<u8>) {
    match i64::try_from(n) {
        Ok(i) => okcode_okdb::wire::put::int(i, o),
        Err(_) => okcode_okdb::wire::put::value(&json!(n), o),
    }
}

impl Staged {
    /// As the commit writes it.
    fn encoded(self) -> StagedBytes {
        use okcode_okdb::wire::put;
        let indexed = self.row.get("indexed") != Some(&Value::Bool(false));
        let hash = self.row.get("hash").and_then(Value::as_str).unwrap_or("").to_string();
        let mut puts = Vec::new();
        let mut n_puts = 0;
        if self.bad.is_none() {
            let mut one = |ty: &str, key: &Value, v: &Value| {
                put_head(ty, &mut puts);
                put::value(key, &mut puts);
                put::value(v, &mut puts);
                n_puts += 1;
            };
            one(FILES, &json!(self.rel), &self.row);
            if let Some(d) = &self.deps {
                one(FILEDEPS, &json!(self.rel), d);
            }
            if let Some(r) = &self.refs {
                one(FILEREFS, &json!(self.rel), r);
            }
            for (k, v) in &self.symbols {
                one(SYMBOLS, &Value::String(k.clone()), v);
            }
        }
        StagedBytes { rel: self.rel, indexed, hash, warnings: self.warnings, bad: self.bad, logged: self.logged, puts, n_puts }
    }
}

/// One file's rows, ready to write.
struct Staged {
    rel: String,
    row: Value,
    symbols: Vec<(String, Value)>,
    /// `filedeps` / `filerefs` rows, when the record carries them (a freshly parsed one; a record
    /// loaded without them leaves the stored rows as they are)
    deps: Option<Value>,
    refs: Option<Value>,
    warnings: Vec<String>,
    /// A row the binding could not encode (a cycle): fails alone, with this message.
    bad: Option<String>,
    /// JS already logged the unencodable row (synchronously), so native does not log it again.
    logged: bool,
}

impl Drop for Store {
    fn drop(&mut self) {
        self.builder.stop();
    }
}

impl Store {
    /// openStore({ db, id, access, profiles, fts, log }): get-or-create the env, ensure types,
    /// resolvers, FTS indexes and profiles.
    pub fn open(db: Arc<DbHost>, access: Arc<dyn Access>, opts: StoreOptions) -> Result<Store> {
        let env_name = env_name_for(&opts.id)?;
        let log: LogFn = opts.log.clone().unwrap_or_else(|| Arc::new(|_| {}));
        let text_source: Arc<RwLock<Option<TextSource>>> = Arc::new(RwLock::new(None));
        let mode = opts.fts;

        let stash: Arc<Mutex<Stash>> = Arc::new(Mutex::new(Stash::default()));
        let (acc, ts, sh) = (access.clone(), text_source.clone(), stash.clone());
        // get-or-create
        match db.open_or_create_env(&env_name)? {
            true => {
                // A store written before file ids (symbol rows carry their path as a string) is rebuilt:
                // dropped here, re-indexed by the first sync.
                let first = db.call("env", Some(&env_name), "getRange", vec![json!(SYMBOLS), json!({ "limit": 1 })]).unwrap_or(Value::Null);
                let has_rows = first.as_array().is_some_and(|a| !a.is_empty());
                let format = db.call("env", Some(&env_name), "get", vec![json!(META), json!("format")]).ok().and_then(|v| v.get("v").and_then(Value::as_u64));
                // STORE_FORMAT 3 (okcode 1.1.0) -> 4 changed only the link table: it is dropped and relinked, the rest
                // stays. A failed drop fails the open (the store is not marked 4): `linkfiles` rows left over an empty
                // `linkpack` would mark every file linked. Already gone (another process migrated it): fine.
                if has_rows && format == Some(3) {
                    for ty in [CALLS, CALLFILES] {
                        match db.call("env", Some(&env_name), "dropType", vec![json!(ty)]) {
                            Err(e) if e.code.as_deref() != Some("TYPE_NOT_REGISTERED") => {
                                return Err(Error::msg(format!("{env_name}: dropping the old call graph ({ty}) for the store format 4 failed: {}", e.message)));
                            }
                            _ => {}
                        }
                    }
                    if let Some(l) = &opts.log {
                        l(&format!("[okcode] {env_name}: call graph storage changed — it is relinked"));
                    }
                }
                let old = has_rows && format != Some(STORE_FORMAT) && format != Some(3);
                if old {
                    if let Some(l) = &opts.log {
                        l(&format!("[okcode] {env_name}: store format changed — rebuilding the index"));
                    }
                    db.call("db", None, "removeEnvironment", vec![json!(env_name)])?;
                    db.call("db", None, "createEnvironment", vec![json!(env_name), json!({})])?;
                }
            }
            false => {}
        }
        crate::trace_mark("store: env");
        // Registered per PROCESS, before any profile attaches: okdb calls back into headedChunks.
        static CHUNK_FN: OnceLock<u64> = OnceLock::new();
        let chunk_fn = *CHUNK_FN.get_or_init(|| {
            register_callback(Arc::new(|a: &[Value]| {
                let text = a.first().and_then(Value::as_str).unwrap_or("");
                Ok(Value::Array(headed_chunks(text).into_iter().map(|c| json!({ "text": c.text, "start": c.start, "end": c.end })).collect()))
            }))
        });
        let setup = db.call_batch(
            false,
            vec![
                BatchCall { scope: "embeddings".into(), env: None, method: "registerChunkStrategy".into(), args: vec![json!(chunkmod::STRATEGY), fn_marker(chunk_fn)] },
                BatchCall { scope: "env".into(), env: Some(env_name.clone()), method: "ensureType".into(), args: vec![json!(FILES)] },
                BatchCall { scope: "env".into(), env: Some(env_name.clone()), method: "ensureType".into(), args: vec![json!(SYMBOLS), json!({ "indexes": [["file"], ["name"]] })] },
                BatchCall { scope: "env".into(), env: Some(env_name.clone()), method: "ensureType".into(), args: vec![json!(PACKAGES)] },
                BatchCall { scope: "env".into(), env: Some(env_name.clone()), method: "ensureType".into(), args: vec![json!(LINKPACK)] },
                BatchCall { scope: "env".into(), env: Some(env_name.clone()), method: "ensureType".into(), args: vec![json!(CALLFILES)] },
                BatchCall { scope: "env".into(), env: Some(env_name.clone()), method: "ensureType".into(), args: vec![json!(FILEIDS), json!({ "indexes": [["id"]] })] },
                BatchCall { scope: "env".into(), env: Some(env_name.clone()), method: "ensureType".into(), args: vec![json!(META)] },
                BatchCall { scope: "env".into(), env: Some(env_name.clone()), method: "ensureType".into(), args: vec![json!(FILEDEPS)] },
                BatchCall { scope: "env".into(), env: Some(env_name.clone()), method: "ensureType".into(), args: vec![json!(FILEREFS)] },
            ],
        )?;
        for r in setup {
            r?;
        }
        crate::trace_mark("store: types");
        // A new (or just rebuilt) store is in this okcode's layout.
        let marked = db.call("env", Some(&env_name), "get", vec![json!(META), json!("format")]).ok().and_then(|v| v.get("v").and_then(Value::as_u64));
        if marked != Some(STORE_FORMAT) {
            db.call("env", Some(&env_name), "commit", vec![json!([{ "action": "put", "args": [META, "format", { "v": STORE_FORMAT }] }])])?;
        }
        // The fts mode, for a status that does not open the store (the content index alone cannot tell `symbols` from
        // a `full` store whose index is not built yet).
        let fts_mark = db.call("env", Some(&env_name), "get", vec![json!(META), json!("fts")]).ok().and_then(|v| v.get("mode").and_then(Value::as_str).map(String::from));
        if fts_mark.as_deref() != Some(mode.as_str()) {
            db.call("env", Some(&env_name), "commit", vec![json!([{ "action": "put", "args": [META, "fts", { "mode": mode.as_str() }] }])])?;
        }

        let has_files = db
            .call("env", Some(&env_name), "getKeys", vec![json!(FILES), json!({ "limit": 1 })])
            .ok()
            .and_then(|v| v.as_array().map(|a| !a.is_empty()))
            .unwrap_or(false);
        crate::trace_mark("store: format + has_files");
        let builder = Builder::new(db.clone(), env_name.clone(), access.clone(), log.clone());
        builder.clean_legacy(db.path());
        // ── resolved content ────────────────────────────────────
        // The workspace holds the text it has already read, keyed by rel and hash. A resolver batch
        // asks there first, then the stash the saving thread filled, and reads through the facade only
        // for what neither has. They run on okdb's owner thread (attached: the JS thread): they must never
        // be the reason the JS thread is waited on (see `Stash`); a read still in flight answers PENDING and
        // okdb holds and retries the item.
        // Err(Got): pending, or not readable as the row says (never vouched).
        let reads_of = format!("{}\0{env_name}", db.path().display());
        let record: Record = {
            let (db, env) = (Arc::downgrade(&db), env_name.clone());
            Arc::new(move |items| db.upgrade().is_some_and(|db| record_unread(&db, &env, items)))
        };
        let texts_of = Arc::new(move |items: &[Value]| -> Vec<std::result::Result<Option<String>, Got>> {
            let mut out: Vec<std::result::Result<Option<String>, Got>> = (0..items.len()).map(|_| Ok(None)).collect();
            let mut need: Vec<(usize, bool)> = Vec::new(); // (item, the text cache was busy)
            let source = ts.read().ok().and_then(|g| g.clone());
            for (i, it) in items.iter().enumerate() {
                let row = &it["row"];
                // Opaque rows (binary, oversized, secret) are never read: a `.env` must not become tokens.
                let Some(rel) = row_str(row, "rel") else { continue };
                if row.get("indexed") == Some(&Value::Bool(false)) {
                    continue;
                }
                let hash = row_str(row, "hash").unwrap_or("");
                let cached = source.as_ref().map_or(Cached::Miss, |f| f(rel, hash));
                let busy = matches!(cached, Cached::Busy);
                let text = match cached {
                    Cached::Text(t) => Some(t),
                    _ => sh.lock().ok().and_then(|g| g.get(rel, hash)),
                };
                match text {
                    Some(t) => out[i] = Ok(Some(t.to_string())),
                    None => need.push((i, busy)),
                }
            }
            if !need.is_empty() {
                let want: Vec<(String, String)> =
                    need.iter().map(|&(i, _)| (row_str(&items[i]["row"], "rel").unwrap_or("").to_string(), row_str(&items[i]["row"], "hash").unwrap_or("").to_string())).collect();
                for (&(i, busy), got) in need.iter().zip(owner_read(&acc, &reads_of, &record, want)) {
                    out[i] = settle_read(got, || match &source {
                        Some(f) if busy => f(row_str(&items[i]["row"], "rel").unwrap_or(""), row_str(&items[i]["row"], "hash").unwrap_or("")),
                        _ => Cached::Miss,
                    });
                }
            }
            out
        });
        // A resolver error makes okdb index the file as UNVOUCHED in a trigram index (always a candidate) and leave a word
        // index's postings of it as they are (see `UNREAD_KEY`): never "this file is empty".
        let pending = |got: Got| match got {
            Got::Pending => json!({ "__error": true, "code": PENDING, "message": "content read in flight" }),
            _ => json!({ "__error": true, "code": "OKCODE_CONTENT_UNREADABLE", "message": "content not readable as recorded (unreadable, gone or changed since)" }),
        };
        let items_of = |a: &[Value]| a.first().and_then(Value::as_array).cloned().unwrap_or_default();
        let t1 = texts_of.clone();
        let content_fn = register_callback(Arc::new(move |a: &[Value]| {
            let items = items_of(a);
            Ok(Value::Array(t1(&items).into_iter().map(|t| match t {
                Ok(Some(t)) => Value::String(t),
                Ok(None) => Value::Null,
                Err(got) => pending(got),
            }).collect()))
        }));
        let t2 = texts_of.clone();
        let prepared_fn = register_callback(Arc::new(move |a: &[Value]| {
            let items = items_of(a);
            let texts = t2(&items);
            // (embeddings promise no superset: they take the bytes there are, as before)
            let lax = |t| match t {
                Err(Got::Unreadable(b)) => Ok(b.map(|b| String::from_utf8_lossy(&b).into_owned()).or(Some(String::new()))),
                t => t,
            };
            Ok(Value::Array(items.iter().zip(texts).map(|(it, t)| match lax(t) {
                Err(got) => pending(got),
                Ok(t) => {
                    let row = &it["row"];
                    let rel = row_str(row, "rel").unwrap_or("");
                    let indexed = row.get("indexed") != Some(&Value::Bool(false));
                    let p = chunkmod::prepare_text(rel, t.as_deref(), indexed);
                    if p.is_empty() { Value::Null } else { Value::String(p) }
                }
            }).collect()))
        }));
        for (field, id) in [(CONTENT, content_fn), (PREPARED, prepared_fn)] {
            db.call("env", Some(&env_name), "resolveField", vec![json!(FILES), json!(field), Value::Null, json!({ "batch": fn_marker(id) })])?;
        }
        crate::trace_mark("store: resolvers");
        let role = db.call("db", None, "role", vec![])?;
        struct Role {
            processors: bool,
            engines: bool,
        }
        let role = Role { processors: role.get("processors") != Some(&Value::Bool(false)), engines: role.get("engines") != Some(&Value::Bool(false)) };
        let (drains, creates) = (role.processors, role.engines);
        // ── full text ───────────────────────────────────────────
        // A fresh store over the native local filesystem builds its symbol index after the initial scan too (as the
        // content indexes below): updated file by file it commits after every batch of the scan.
        let early_caps = fts_caps(&db);
        let range_match = range_match_supported(&db);
        let sym_entry = builder.entry_of(SYMBOLS, FTS_NAME);
        let sym_bg = drains && early_caps.is_some_and(|c| c.parks);
        let sym_deferred = !has_files && opts.defer_content && access.local() && sym_bg && sym_entry.is_none();
        // An interrupted build of it (neither READY nor being built): rebuilt by the background builder at once, as an
        // absent one would be (an `ensure` here would build it on the open's thread).
        let sym_interrupted = sym_bg
            && sym_entry.as_ref().is_some_and(|e| interrupted(e) && shape(e.get("config").filter(|c| !c.is_null())) == shape(Some(&sym_fts_config())));
        let fts = sym_deferred || sym_interrupted || ensure_fts(&db, &env_name, SYMBOLS, &sym_fts_config(), drains, &log);
        crate::trace_mark("store: symbol fts");
        // `fts: 'symbols'` drops the full-text index over file CONTENT; 'full' builds it if absent.
        // Flipping the option on a workspace that already has one takes effect on this very open.
        let content_fts = if mode == FtsMode::Symbols {
            for name in [FTS_NAME, TRI_NAME] {
                if db.call("fts", None, "has", vec![json!(FILES), json!(name), json!(env_name)]).ok().and_then(|v| v.as_bool()).unwrap_or(false) {
                    let _ = db.call("fts", None, "drop", vec![json!(FILES), json!(name), json!(env_name)]);
                }
            }
            false
        } else {
            true
        };
        // Builds park (okdb `buildParks`) and this process drains: the content indexes can be built in the background.
        // Only then: an earlier okdb would re-read every file per pending read.
        let caps = if content_fts { early_caps } else { None };
        let background = drains && caps.is_some_and(|c| c.detail && c.parks);
        // A fresh store over the native local filesystem: neither content index during the initial scan, both built
        // after it in one go (`scan_done`). A remote facade keeps the live path (its reads are what a build costs).
        let mut deferred = false;
        let mut urgent = false;
        if content_fts {
            let config = fts_config(&["rel", CONTENT]);
            match builder.entry(FTS_NAME) {
                // In place: READY, or being (re)built — never waited for here (`fts.ready` waits for EVERY index
                // of the type, so for `tri` too). A broken one is rebuilt in the background below: at once (urgent)
                // when its build was interrupted, as an absent one.
                Some(e) if shape(e.get("config").filter(|c| !c.is_null())) == shape(Some(&config)) => {
                    if background && interrupted(&e) {
                        urgent = true;
                    }
                }
                found => {
                    if found.is_some() {
                        // another shape: dropped, then built as an absent one
                        let _ = db.call("fts", None, "drop", vec![json!(FILES), json!(FTS_NAME), json!(env_name)]);
                    }
                    if !background {
                        // built now, over existing rows too (`symbols` → `full`), as before
                        ensure_fts(&db, &env_name, FILES, &config, drains, &log);
                    } else if !has_files && opts.defer_content && access.local() {
                        deferred = true;
                    } else {
                        // absent over existing rows (an interrupted build, `symbols` → `full`) or a fresh remote store:
                        // over rows, the background builder (at once); fresh and remote, registered now (live)
                        if has_files {
                            urgent = true;
                        } else {
                            ensure_fts(&db, &env_name, FILES, &config, false, &log);
                        }
                    }
                }
            }
        }
        crate::trace_mark("store: content fts");
        // grep's trigram pre-filter rides on the content index (same type, so the docIds are shared).
        // Over an empty type it is registered here and now (deferred: after the scan); over existing rows it is built in
        // the background (grep uses its other paths until it is READY).
        let policy = opts.trigram;
        let tri_supported = content_fts && policy.mode != TriMode::Off && trigram_supported(&db, &env_name, &log, caps, &builder);
        if policy.mode == TriMode::Off && builder.entry(TRI_NAME).is_some() {
            let _ = db.call("fts", None, "drop", vec![json!(FILES), json!(TRI_NAME), json!(env_name)]);
        }
        let tri_query = tri_supported && caps.is_some_and(|c| c.query);
        // 'auto': wanted as the last local scan decided (recorded); none recorded: decided by the next scan over the local
        // filesystem, wanted over any other access (a remote store). A store a local scan decided for keeps that decision
        // when opened through another facade (a JS one over the same disk).
        let tri_auto = policy.mode == TriMode::Auto;
        let tri_size: Option<(u64, u64)> = if tri_auto {
            db.call("env", Some(&env_name), "get", vec![json!(META), json!("trigram")])
                .ok()
                .and_then(|v| Some((v.get("files")?.as_u64()?, v.get("bytes")?.as_u64()?)))
        } else {
            None
        };
        let tri_wanted = tri_supported
            && match (tri_auto, tri_size) {
                (false, _) => true,
                (true, Some((n, b))) => policy.wants(n, b, builder.entry(TRI_NAME).is_some()),
                (true, None) => !access.local(),
            };
        if tri_wanted && !has_files && !deferred && builder.entry(TRI_NAME).is_none() {
            ensure_fts_named(&db, &env_name, FILES, TRI_NAME, &tri_config(), false, &log);
        }
        if tri_wanted && background && builder.entry(TRI_NAME).is_some_and(|e| interrupted(&e)) {
            urgent = true;
        }
        let mut wanted = Vec::new();
        if sym_interrupted {
            wanted.push((SYMBOLS, FTS_NAME, sym_fts_config()));
            urgent = true;
        }
        if content_fts && background && !deferred {
            wanted.push((FILES, FTS_NAME, fts_config(&["rel", CONTENT])));
            if tri_wanted {
                wanted.push((FILES, TRI_NAME, tri_config()));
            }
        }
        if !wanted.is_empty() {
            builder.start(wanted, urgent);
        }

        crate::trace_mark("store: trigram");
        let store = Store {
            id: opts.id.clone(),
            env_name,
            fts_mode: mode,
            db,
            access,
            fts,
            content_fts,
            tri_supported,
            tri_wanted: std::sync::atomic::AtomicBool::new(tri_wanted),
            tri_policy: policy,
            tri_size: Mutex::new(tri_size),
            tri_query,
            builder,
            content_deferred: std::sync::atomic::AtomicBool::new(deferred),
            content_ready_at: Mutex::new(None),
            sym_deferred: std::sync::atomic::AtomicBool::new(sym_deferred),
            sym_ready_at: Mutex::new(None),
            cq_failed: std::sync::atomic::AtomicBool::new(false),
            drains,
            creates,
            text_source,
            stash,
            profiles: Mutex::new(IndexMap::new()),
            attaching: Mutex::new(HashMap::new()),
            log,
            ids: RwLock::new(Ids::default()),
            sym_writes: Default::default(),
            ids_loading: Mutex::new(()),
            prefetch: Mutex::new(None),
            range_match,
            last_stream: Mutex::new((false, 0)),
        };
        for p in &opts.profiles {
            store.ensure_profile(p)?;
        }
        Ok(store)
    }

    pub fn db(&self) -> &Arc<DbHost> {
        &self.db
    }
    pub fn access(&self) -> &Arc<dyn Access> {
        &self.access
    }
    /// `store.fts` — symbol FTS present
    pub fn fts(&self) -> bool {
        self.fts
    }
    /// `store.contentFts` — content FTS present
    pub fn content_fts(&self) -> bool {
        self.content_fts
    }
    /// The trigram index over file content is present.
    pub fn content_tri(&self) -> bool {
        self.tri_on() && self.builder.usable()
    }
    /// This okdb has trigram indexes and the `trigram` option allows one (whatever its state).
    pub fn tri_supported(&self) -> bool {
        self.tri_supported
    }
    /// ... and this store wants one now ('auto': by the size of what is indexed).
    pub fn tri_wanted(&self) -> bool {
        self.tri_wanted.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn tri_on(&self) -> bool {
        self.tri_supported && self.tri_wanted()
    }
    pub fn tri_policy(&self) -> TriPolicy {
        self.tri_policy
    }
    /// (indexed files, bytes) the 'auto' decision was made on.
    pub fn tri_size(&self) -> Option<(u64, u64)> {
        *self.tri_size.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn builder(&self) -> &Arc<Builder> {
        &self.builder
    }

    /// The initial scan of a store opened with `defer_content` is done (written): a deferred store registers its
    /// content indexes now, built in the background at once (an explicit sync or flush waits for it).
    /// `files` / `bytes`: what is indexed now (the trigram index follows it, 'auto' over the local filesystem).
    pub fn scan_done(&self, files: u64, bytes: u64) {
        use std::sync::atomic::Ordering;
        let tri_start = self.tri_follow(files, bytes);
        let (sym, content) = (self.sym_deferred.load(Ordering::SeqCst), self.content_deferred.load(Ordering::SeqCst));
        if !sym && !content {
            if tri_start {
                self.builder.start(vec![(FILES, TRI_NAME, tri_config())], true);
            }
            return;
        }
        // the symbol index first: find() asks it before the file text
        let mut wanted = Vec::new();
        if sym {
            wanted.push((SYMBOLS, FTS_NAME, sym_fts_config()));
        }
        if content {
            wanted.push((FILES, FTS_NAME, fts_config(&["rel", CONTENT])));
            if self.tri_on() {
                wanted.push((FILES, TRI_NAME, tri_config()));
            }
        }
        self.builder.start(wanted, true);
        self.sym_deferred.store(false, Ordering::SeqCst);
        self.content_deferred.store(false, Ordering::SeqCst);
    }

    /// 'auto' over the local filesystem: whether the trigram index is wanted at this size (recorded for the next process:
    /// `status` decides nothing); an unwanted one is dropped. true: wanted and not there yet (the caller builds it).
    fn tri_follow(&self, files: u64, bytes: u64) -> bool {
        use std::sync::atomic::Ordering;
        if !(self.tri_supported && self.tri_policy.mode == TriMode::Auto && self.access.local()) || self.fts_mode == FtsMode::Symbols {
            return false;
        }
        let exists = self.builder.entry(TRI_NAME).is_some();
        let want = self.tri_policy.wants(files, bytes, exists);
        let before = self.tri_size();
        *self.tri_size.lock().unwrap_or_else(|e| e.into_inner()) = Some((files, bytes));
        let was = self.tri_wanted.swap(want, Ordering::SeqCst);
        if before != Some((files, bytes)) || was != want {
            let p = self.tri_policy;
            let _ = self.env_call("put", vec![json!(META), json!("trigram"), json!({ "files": files, "bytes": bytes, "wanted": want, "minFiles": p.min_files, "minBytes": p.min_bytes })]);
        }
        if !want && exists {
            let _ = self.db.call("fts", None, "drop", vec![json!(FILES), json!(TRI_NAME), json!(self.env_name)]);
            self.log(&format!("[okcode] {}: grep's trigram index dropped ({files} indexed files, {} MB: below the size threshold)", self.env_name, bytes / 1_000_000));
        }
        want && !self.builder.ready_of(FILES, TRI_NAME) && !self.content_deferred.load(Ordering::SeqCst)
    }

    /// The symbol index is wanted and READY (a true answer kept for a second, as `content_ready`).
    pub fn sym_ready(&self) -> bool {
        use std::sync::atomic::Ordering;
        if !self.fts || self.sym_deferred.load(Ordering::SeqCst) {
            return false;
        }
        if self.sym_ready_at.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1)) {
            return true;
        }
        let ok = self.builder.ready_of(SYMBOLS, FTS_NAME);
        *self.sym_ready_at.lock().unwrap_or_else(|e| e.into_inner()) = ok.then(std::time::Instant::now);
        ok
    }

    /// The symbol index is wanted and not there yet: deferred until the initial scan, or being built by us.
    pub fn sym_building(&self) -> bool {
        self.fts && (self.sym_deferred.load(std::sync::atomic::Ordering::SeqCst) || (self.builder.active() && !self.sym_ready()))
    }

    /// The content (word) index is wanted and READY: find and ask may use its eye. A true answer is kept for a second
    /// (it can only turn into okdb answering null or nothing).
    pub fn content_ready(&self) -> bool {
        use std::sync::atomic::Ordering;
        if !self.content_fts || self.content_deferred.load(Ordering::SeqCst) {
            return false;
        }
        if self.content_ready_at.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1)) {
            return true;
        }
        let ok = self.builder.ready(FTS_NAME);
        *self.content_ready_at.lock().unwrap_or_else(|e| e.into_inner()) = ok.then(std::time::Instant::now);
        ok
    }

    /// The content indexes are wanted and not there yet: deferred until the initial scan, or being built by us.
    pub fn content_building(&self) -> bool {
        self.content_fts && (self.content_deferred.load(std::sync::atomic::Ordering::SeqCst) || self.builder.active())
    }

    /// Wait for a content-index build of ours, then for the content indexes to take in what was written meanwhile
    /// (an explicit sync or flush: read-your-writes; a write during the build may still be pending to them).
    pub fn wait_content(&self) {
        self.builder.wait();
        if self.drains && !self.db.on_js_thread() {
            if self.fts {
                let _ = self.db.call("fts", None, "flush", vec![json!(SYMBOLS), json!(self.env_name)]);
            }
            if self.content_fts {
                let _ = self.db.call("fts", None, "flush", vec![json!(FILES), json!(self.env_name)]);
            }
        }
    }

    fn log(&self, msg: &str) {
        (self.log)(msg);
    }

    /// One request against this store's env.
    // ── file ids (see `Ids`) ──────────────────────────────────────────────

    /// The id map, read from the `fileids` table on first need.
    fn ids_ensure(&self) {
        if self.ids.read().map_or(true, |g| g.loaded) {
            return;
        }
        // one reader loads them; threads asking meanwhile (a parallel scan's) wait for it rather than read them too.
        // Never the host's JS thread: the loader's own reads may need that very thread (attached okdb), so it
        // reads them itself, as before.
        let _one = (!self.db.on_js_thread()).then(|| self.ids_loading.lock().unwrap_or_else(|e| e.into_inner()));
        if self.ids.read().map_or(true, |g| g.loaded) {
            return;
        }
        // read in place (in key-ordered ranges on threads of their own); the ordinary way when this okdb cannot
        let raw = self.scan_rows_raw_par(FILEIDS, &Vec::new, &|out: &mut Vec<(String, u64)>, rel, p| {
            let bad = |e: String| Error::msg(format!("okdb reply: {e}"));
            let Some(n) = p.map_len().map_err(bad)? else { return Ok(()) };
            let mut id = None;
            for _ in 0..n {
                match p.str().map_err(bad)? {
                    // (a repeated key: the last one, as a decoded map keeps it; undefined is no entry at all)
                    Some(k) if k == "id" => {
                        if let Some(v) = p.value().map_err(bad)? {
                            id = v.as_u64();
                        }
                    }
                    Some(_) => p.skip().map_err(bad)?,
                    None => {
                        p.skip().map_err(bad)?;
                        p.skip().map_err(bad)?;
                    }
                }
            }
            if let Some(id) = id {
                out.push((rel.to_string(), id));
            }
            Ok(())
        });
        let pairs: Vec<(String, u64)> = match raw {
            Ok(Some(parts)) => parts.into_iter().flatten().collect(),
            _ => {
                let mut pairs = Vec::new();
                let _ = self.scan_rows(FILEIDS, |rel, v| {
                    if let Some(id) = v.get("id").and_then(Value::as_u64) {
                        pairs.push((rel, id));
                    }
                });
                pairs
            }
        };
        if let Ok(mut g) = self.ids.write() {
            if !g.loaded {
                g.by_id.reserve(pairs.len());
                g.by_rel.reserve(pairs.len());
                for (rel, id) in pairs {
                    g.by_id.insert(id, Arc::from(rel.as_str()));
                    g.by_rel.insert(rel, id);
                }
                g.loaded = true;
            }
        }
    }

    /// Every primary key of `ty` (keys only: no values are read).
    fn keys_of(&self, ty: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut opts = Map::new();
            opts.insert("limit".into(), json!(LOAD_PAGE_RAW * 8));
            if let Some(k) = after.take() {
                opts.insert("start".into(), Value::String(k));
                opts.insert("exclusiveStart".into(), Value::Bool(true));
            }
            let Ok(Value::Array(page)) = self.env_call("getKeys", vec![json!(ty), Value::Object(opts)]) else { break };
            let n = page.len();
            out.extend(page.into_iter().filter_map(|k| k.as_str().map(String::from)));
            if n < LOAD_PAGE_RAW * 8 {
                break;
            }
            after = out.last().cloned();
            if after.is_none() {
                break;
            }
        }
        out
    }

    fn id_of(&self, rel: &str) -> Option<u64> {
        self.ids_ensure();
        self.ids.read().ok()?.by_rel.get(rel).copied()
    }

    /// Reserve the next block of ids: read the counter, write it forward under its version (a
    /// concurrent reservation makes the write fail, and it is retried).
    fn reserve_ids(&self, at_least: u64) -> Result<(u64, u64)> {
        let n = at_least.max(ID_BLOCK);
        for _ in 0..64 {
            let entry = self.env_call("getEntry", vec![json!(META), json!(ID_COUNTER)]).unwrap_or(Value::Null);
            let start = entry.get("value").and_then(|v| v.get("next")).and_then(Value::as_u64).unwrap_or(1);
            let act = match entry.get("version").and_then(Value::as_u64) {
                Some(ver) => json!({ "action": "put", "args": [META, ID_COUNTER, { "next": start + n }, { "ifVersion": ver }] }),
                None => json!({ "action": "create", "args": [META, ID_COUNTER, { "next": start + n }] }),
            };
            if self.env_call("commit", vec![json!([act])]).is_ok() {
                return Ok((start, start + n));
            }
        }
        Err(Error::msg("could not reserve file ids (the counter kept changing)"))
    }

    /// `rel`'s id, assigned now if it has none. A path another process registered first keeps that
    /// process's id (the row is created only if absent; on a clash the stored one is adopted).
    fn id_or_assign(&self, rel: &str) -> Result<u64> {
        if let Some(id) = self.id_of(rel) {
            return Ok(id);
        }
        let mut g = self.ids.write().map_err(|_| Error::msg("file ids poisoned"))?;
        if let Some(&id) = g.by_rel.get(rel) {
            return Ok(id);
        }
        if g.next >= g.end {
            drop(g);
            let (a, b) = self.reserve_ids(1)?;
            g = self.ids.write().map_err(|_| Error::msg("file ids poisoned"))?;
            if g.next >= g.end {
                g.next = a;
                g.end = b;
            }
            if let Some(&id) = g.by_rel.get(rel) {
                return Ok(id);
            }
        }
        let mine = g.next;
        g.next += 1;
        // Never hold the map across an okdb call: the owner thread may be waiting on a thread that waits on it.
        drop(g);
        let act = json!({ "action": "create", "args": [FILEIDS, rel, { "id": mine }] });
        let id = if self.env_call("commit", vec![json!([act])]).is_ok() {
            mine
        } else {
            match self.env_call("get", vec![json!(FILEIDS), json!(rel)]).ok().and_then(|v| v.get("id").and_then(Value::as_u64)) {
                Some(theirs) => theirs,
                None => return Err(Error::msg(format!("could not register a file id for {rel}"))),
            }
        };
        let mut g = self.ids.write().map_err(|_| Error::msg("file ids poisoned"))?;
        if let Some(&have) = g.by_rel.get(rel) {
            return Ok(have);
        }
        g.by_id.insert(id, Arc::from(rel));
        g.by_rel.insert(rel.to_string(), id);
        Ok(id)
    }

    /// Assign ids to every path of `rels` that has none, in ONE commit (a batch of new files). On a
    /// clash with another process registering the same path, falls back to one at a time (adopting theirs).
    fn assign_ids(&self, rels: &[String]) -> Result<()> {
        let mut want: Vec<String> = rels.iter().filter(|r| self.id_of(r).is_none()).cloned().collect();
        want.sort();
        want.dedup();
        if want.is_empty() {
            return Ok(());
        }
        // One contiguous range for the whole batch: what is left of this process's block if it is
        // enough, else a fresh reservation (the rest of the old block is simply never used).
        let need = want.len() as u64;
        let have = self.ids.read().map(|g| g.end - g.next).unwrap_or(0);
        if have < need {
            let (a, b) = self.reserve_ids(need)?;
            let mut g = self.ids.write().map_err(|_| Error::msg("file ids poisoned"))?;
            g.next = a;
            g.end = b;
        }
        let got: Vec<(String, u64)> = {
            let mut g = self.ids.write().map_err(|_| Error::msg("file ids poisoned"))?;
            if g.end - g.next < need {
                drop(g);
                for r in &want {
                    self.id_or_assign(r)?;
                }
                return Ok(());
            }
            want.iter().map(|r| {
                let id = g.next;
                g.next += 1;
                (r.clone(), id)
            }).collect()
        };
        let acts: Vec<Value> = got.iter().map(|(r, id)| json!({ "action": "create", "args": [FILEIDS, r, { "id": id }] })).collect();
        if self.env_call("commit", vec![Value::Array(acts)]).is_ok() {
            let mut g = self.ids.write().map_err(|_| Error::msg("file ids poisoned"))?;
            for (r, id) in got {
                g.by_id.insert(id, Arc::from(r.as_str()));
                g.by_rel.insert(r, id);
            }
            return Ok(());
        }
        for r in &want {
            self.id_or_assign(r)?;
        }
        Ok(())
    }

    /// The remove actions for the ids of `rels` (those that have one), and forget them here. Used
    /// where a path leaves the store for good: no file row and no link rows reference it any more.
    fn id_removals(&self, rels: &[&String]) -> Vec<Value> {
        let Ok(mut g) = self.ids.write() else { return Vec::new() };
        rels.iter()
            .filter_map(|r| {
                let id = g.by_rel.remove(r.as_str())?;
                g.by_id.remove(&id);
                Some(json!({ "action": "remove", "args": [FILEIDS, r.as_str()] }))
            })
            .collect()
    }

    /// Whether a row of `ty` exists under `key`.
    fn has_row(&self, ty: &str, key: &str) -> bool {
        self.env_call("get", vec![json!(ty), json!(key)]).is_ok_and(|v| !v.is_null())
    }

    /// A path as it is written into a row (assigning its id if new).
    pub fn enc_file(&self, rel: &str) -> Value {
        match self.id_or_assign(rel) {
            Ok(id) => json!(id),
            Err(_) => json!(rel), // a row by full path still decodes; only less compact
        }
    }

    /// The `file` value to query `rel`'s rows by (-1: it has no id, so no rows).
    fn file_key(&self, rel: &str) -> Value {
        self.id_of(rel).map_or(json!(-1), |id| json!(id))
    }

    /// The key prefix of `rel`'s rows.
    fn key_prefix(&self, rel: &str) -> String {
        match self.id_or_assign(rel) {
            Ok(id) => fid36(id),
            Err(_) => rel.to_string(),
        }
    }

    /// A link target as written: `rel#path` → `<id36>#path`, a file `rel` → its id; anything that is
    /// not a file with an id (a name) stays as it is.
    pub fn enc_target(&self, t: &str) -> Value {
        match t.split_once('#') {
            Some((r, rest)) if !r.is_empty() => match self.id_of(r) {
                Some(id) => json!(format!("{}#{rest}", fid36(id))),
                None => json!(t),
            },
            None if !t.is_empty() => self.id_of(t).map_or(json!(t), |id| json!(id)),
            _ => json!(t),
        }
    }

    /// An id back as its path: the map, else the `fileids` index (an id another process assigned).
    fn rel_of_id(&self, id: u64) -> Option<Arc<str>> {
        self.ids_ensure();
        if let Some(r) = self.ids.read().ok()?.by_id.get(&id).cloned() {
            return Some(r);
        }
        let hits = self.env_call("byIndex", by_index(FILEIDS, "id", json!(id), Some(1))).ok()?;
        let rel = hits.as_array()?.first()?.get("key")?.as_str()?.to_string();
        let mut g = self.ids.write().ok()?;
        let r: Arc<str> = Arc::from(rel.as_str());
        g.by_id.insert(id, r.clone());
        g.by_rel.insert(rel, id);
        Some(r)
    }

    /// A row's `file` back as its path (a string is already one).
    fn dec_file(&self, v: &Value) -> Option<String> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => n.as_u64().and_then(|id| self.rel_of_id(id)).map(|r| r.to_string()),
            _ => None,
        }
    }

    fn dec_target(&self, v: &Value) -> Value {
        match v {
            Value::Number(n) => n.as_u64().and_then(|id| self.rel_of_id(id)).map_or(Value::Null, |r| json!(r.as_ref())),
            Value::String(s) => match s.split_once('#') {
                Some((h, rest)) => match unfid36(h).and_then(|id| self.rel_of_id(id)) {
                    Some(r) => json!(format!("{r}#{rest}")),
                    None => v.clone(),
                },
                None => v.clone(),
            },
            _ => v.clone(),
        }
    }

    /// A stored link or symbol row with paths in place of ids. None: its file is unknown (gone).
    fn dec_row(&self, mut v: Value) -> Option<Value> {
        let file = self.dec_file(v.get("file")?)?;
        if let Value::Object(o) = &mut v {
            o.insert("file".into(), json!(file));
            if let Some(t) = o.get("target") {
                let t = self.dec_target(t);
                o.insert("target".into(), t);
            }
        }
        Some(v)
    }

    /// A link row as written: `file` and `target` as ids.
    fn enc_link(&self, rel: &str, mut v: Value) -> Value {
        if let Value::Object(o) = &mut v {
            o.insert("file".into(), self.enc_file(rel));
            if let Some(t) = o.get("target").and_then(Value::as_str).map(String::from) {
                o.insert("target".into(), self.enc_target(&t));
            }
        }
        v
    }

    fn env_call(&self, method: &str, args: Vec<Value>) -> Result<Value> {
        self.db.call("env", Some(&self.env_name), method, args)
    }

    fn env_req(&self, method: &str, args: Vec<Value>) -> BatchCall {
        BatchCall { scope: "env".into(), env: Some(self.env_name.clone()), method: method.into(), args }
    }

    pub fn set_text_source(&self, f: Option<TextSource>) {
        if let Ok(mut g) = self.text_source.write() {
            *g = f;
        }
    }

    /// Every row of `ty`, in key order, read in bounded pages (`LOAD_PAGE` rows per request) and
    /// handed over one at a time, OWNED: the caller converts it and lets it go, so at no point is a
    /// whole table alive as JSON. Pages are separate reads (consistency is per row, as okdb's own
    /// renewable range scans are).
    fn scan_rows(&self, ty: &str, mut each: impl FnMut(String, Value)) -> Result<()> {
        let mut after: Option<String> = None;
        loop {
            let mut opts = Map::new();
            opts.insert("limit".into(), json!(LOAD_PAGE));
            if let Some(k) = after.take() {
                opts.insert("start".into(), Value::String(k));
                opts.insert("exclusiveStart".into(), Value::Bool(true));
            }
            let page = match self.env_call("getRange", vec![json!(ty), Value::Object(opts)])? {
                Value::Array(a) => a,
                _ => Vec::new(),
            };
            let n = page.len();
            for e in page {
                let Value::Object(mut e) = e else { continue };
                let key = match e.remove("key") {
                    Some(Value::String(k)) => k,
                    Some(other) => js_string(Some(&other)),
                    None => continue,
                };
                after = Some(key.clone());
                each(key, e.remove("value").unwrap_or(Value::Null));
            }
            if n < LOAD_PAGE || after.is_none() {
                return Ok(());
            }
        }
    }

    /// The packages rows, keyed as JS keys its packages Map (by name, last write wins, first position
    /// kept; a nameless one under `undefined`): `(name | null, row)`.
    fn load_packages(&self) -> Result<Vec<(Value, Value)>> {
        let mut by_name: IndexMap<String, (Value, Value)> = IndexMap::new();
        self.scan_rows(PACKAGES, |_, p| {
            if !truthy(Some(&p)) {
                return;
            }
            let key = p.get("name").cloned().unwrap_or(Value::Null);
            let id = if p.get("name").is_some() { js_string(p.get("name")) } else { "\u{0}undefined".to_string() };
            by_name.insert(id, (key, p));
        })?;
        Ok(by_name.into_values().collect())
    }

    /// load() as JSON in the JS shape (the binding's `store.load`): `(files: [(rel, row)], packages:
    /// [(name | null, row)])`. Rows keep every stored field verbatim (nulls included); `path`, `rel`,
    /// `symbols`, `imports`, `exports` are set the way store.js sets them.
    pub fn load_raw(&self) -> Result<(Vec<(String, Value)>, Vec<(Value, Value)>)> {
        let mut recs: IndexMap<String, Map<String, Value>> = IndexMap::new();
        self.scan_rows(FILES, |rel, v| {
            if !truthy(Some(&v)) {
                return;
            }
            let mut o = match v {
                Value::Object(o) => o,
                _ => Map::new(),
            };
            o.insert("path".into(), json!(rel));
            o.insert("rel".into(), json!(rel));
            o.insert("symbols".into(), json!([]));
            for k in ["imports", "exports"] {
                if !truthy(o.get(k)) {
                    o.insert(k.into(), json!([]));
                }
            }
            recs.insert(rel, o);
        })?;
        // imports/exports and call sites live beside the file rows
        self.scan_rows(FILEDEPS, |rel, v| {
            if let Some(o) = recs.get_mut(&rel) {
                for k in ["imports", "exports"] {
                    if let Some(x) = v.get(k).filter(|x| truthy(Some(*x))) {
                        o.insert(k.into(), x.clone());
                    }
                }
            }
        })?;
        self.scan_rows(FILEREFS, |rel, v| {
            if let (Some(o), Some(r)) = (recs.get_mut(&rel), v.get("references")) {
                o.insert("references".into(), r.clone());
            }
        })?;
        self.scan_rows(SYMBOLS, |_, s| {
            if !truthy(Some(&s)) {
                return;
            }
            let Some(s) = self.dec_row(s) else { return };
            if let Some(Value::Array(a)) = s.get("file").and_then(Value::as_str).map(String::from).and_then(|f| recs.get_mut(&f)).and_then(|o| o.get_mut("symbols")) {
                a.push(s);
            }
        })?;
        for o in recs.values_mut() {
            if let Some(Value::Array(a)) = o.get_mut("symbols") {
                a.sort_by(|x, y| match (f64_of(x.get("lineStart")), f64_of(y.get("lineStart"))) {
                    (Some(p), Some(q)) => p.partial_cmp(&q).unwrap_or(std::cmp::Ordering::Equal),
                    _ => std::cmp::Ordering::Equal,
                });
            }
        }
        let packages = self.load_packages()?;
        Ok((recs.into_iter().map(|(k, o)| (k, Value::Object(o))).collect(), packages))
    }

    /// [`scan_rows`] without JSON values: each page's reply is walked in place ([`wire::Pull`]) and every
    /// entry handed over as its key and a cursor at its value. Ok(false) = this bridge cannot hand
    /// over raw replies (use `scan_rows`).
    fn scan_rows_raw(&self, ty: &str, each: &mut dyn FnMut(&str, &mut Pull) -> Result<()>) -> Result<bool> {
        self.scan_rows_raw_range(ty, None, None, None, each)
    }

    /// `scan_rows_raw` over the rows of `ty` with keys in [`from`, `to`) (None: unbounded); with `filter`, only the rows okdb's
    /// range `match` option keeps (pass one only when `range_match`).
    fn scan_rows_raw_range(&self, ty: &str, from: Option<&Value>, to: Option<&Value>, filter: Option<&Value>, each: &mut dyn FnMut(&str, &mut Pull) -> Result<()>) -> Result<bool> {
        let bad = |e: String| Error::msg(format!("okdb reply: {e}"));
        let mut after: Option<String> = None;
        let mut first = true;
        loop {
            let page = LOAD_PAGE_RAW;
            let mut opts = Map::new();
            opts.insert("limit".into(), json!(page));
            if let Some(t) = to {
                opts.insert("end".into(), t.clone());
                opts.insert("inclusiveEnd".into(), Value::Bool(false));
            }
            if let (true, Some(f)) = (first, from) {
                opts.insert("start".into(), f.clone());
            }
            if let Some(m) = filter {
                opts.insert("match".into(), m.clone());
            }
            first = false;
            if let Some(k) = after.take() {
                opts.insert("start".into(), Value::String(k));
                opts.insert("exclusiveStart".into(), Value::Bool(true));
            }
            let Some(bytes) = self.db.read_raw(&self.env_name, "getRange", vec![json!(ty), Value::Object(opts)])? else { return Ok(false) };
            let mut p = Pull::new(&bytes);
            let mut n = 0usize;
            let mut ok = false;
            let top = p.map_len().map_err(bad)?.unwrap_or(0);
            for _ in 0..top {
                let is_ok = p.str().map_err(bad)?.is_some_and(|k| k == "ok");
                if !is_ok {
                    p.skip().map_err(bad)?;
                    continue;
                }
                ok = true;
                let Some(len) = p.arr_len().map_err(bad)? else {
                    p.skip().map_err(bad)?;
                    continue;
                };
                for _ in 0..len {
                    n += 1;
                    let Some(m) = p.map_len().map_err(bad)? else {
                        p.skip().map_err(bad)?;
                        continue;
                    };
                    let (mut key, mut vpos) = (None::<String>, None::<usize>);
                    for _ in 0..m {
                        match p.str().map_err(bad)?.map(|k| k.into_owned()).as_deref() {
                            Some("key") => {
                                key = Some(match p.str().map_err(bad)? {
                                    Some(k) => k.into_owned(),
                                    None => js_string(p.value().map_err(bad)?.as_ref()),
                                });
                            }
                            Some("value") => {
                                vpos = Some(p.pos());
                                p.skip().map_err(bad)?;
                            }
                            Some(_) => p.skip().map_err(bad)?,
                            None => {
                                p.skip().map_err(bad)?;
                                p.skip().map_err(bad)?;
                            }
                        }
                    }
                    let Some(k) = key else { continue };
                    if let Some(at) = vpos {
                        each(&k, &mut p.at(at))?;
                    }
                    after = Some(k);
                }
            }
            if !ok {
                // an {err} envelope: decoded the ordinary way for its code and message
                let v = okcode_okdb::wire::decode(&bytes).map_err(bad)?;
                return okcode_okdb::envelope(0, v).map(|_| false).map_err(crate::db::berr);
            }
            if n < page || after.is_none() {
                return Ok(true);
            }
        }
    }

    /// `scan_rows_raw` split into `parts` ranges of the key order read on threads of their own (reads run on any thread):
    /// each range gets a fresh visitor from `make`, and the visitors come back in key order (the rows each saw are the
    /// rows a single scan would have handed over, in the same order). A small type is one range. Ok(None) = this
    /// okdb cannot read in place (the caller scans the ordinary way).
    fn scan_rows_raw_par<V: Send>(&self, ty: &str, make: &(dyn Fn() -> V + Sync), visit: &(dyn Fn(&mut V, &str, &mut Pull) -> Result<()> + Sync)) -> Result<Option<Vec<V>>> {
        self.scan_rows_raw_par_where(ty, None, make, visit)
    }

    /// [`scan_rows_raw_par`] with okdb's range `match` option (`filter`, see `scan_rows_raw_range`).
    fn scan_rows_raw_par_where<V: Send>(&self, ty: &str, filter: Option<&Value>, make: &(dyn Fn() -> V + Sync), visit: &(dyn Fn(&mut V, &str, &mut Pull) -> Result<()> + Sync)) -> Result<Option<Vec<V>>> {
        let total = self.env_call("getCount", vec![json!(ty), json!({})]).ok().and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let parts = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8).min(total / PAR_SCAN_MIN).max(1);
        if parts == 1 {
            let mut v = make();
            let ok = self.scan_rows_raw_range(ty, None, None, filter, &mut |k, p| visit(&mut v, k, p))?;
            return Ok(ok.then(|| vec![v]));
        }
        // The ranges are bounded by KEYS (the key at every chunk-th position): rows written meanwhile fall in one range,
        // never in two or in none.
        let chunk = total.div_ceil(parts);
        let mut bounds: Vec<Value> = Vec::new();
        for i in 1..parts {
            match self.env_call("getKeys", vec![json!(ty), json!({ "offset": i * chunk, "limit": 1 })]) {
                Ok(Value::Array(mut a)) if !a.is_empty() => {
                    let k = a.remove(0);
                    if bounds.last().is_none_or(|b| *b != k) {
                        bounds.push(k);
                    }
                }
                _ => break,
            }
        }
        let parts = bounds.len() + 1;
        let bounds = &bounds;
        let range = move |i: usize| -> Result<(bool, V)> {
            let mut v = make();
            let (from, to) = (i.checked_sub(1).map(|j| &bounds[j]), bounds.get(i));
            let ok = self.scan_rows_raw_range(ty, from, to, filter, &mut |k, p| visit(&mut v, k, p))?;
            Ok((ok, v))
        };
        let got: Vec<Result<(bool, V)>> = std::thread::scope(|s| {
            // (a range the OS gives no thread for is read here, after the others are started)
            let hs: Vec<_> = (0..parts).map(|i| (i, std::thread::Builder::new().spawn_scoped(s, move || range(i)).ok())).collect();
            hs.into_iter()
                .map(|(i, h)| match h {
                    Some(h) => h.join().unwrap_or_else(|_| Err(Error::msg("a range scan panicked"))),
                    None => range(i),
                })
                .collect()
        });
        let mut out = Vec::with_capacity(parts);
        for r in got {
            let (ok, v) = r?;
            if !ok {
                return Ok(None);
            }
            out.push(v);
        }
        Ok(Some(out))
    }

    /// One stored file row, decoded in place into a record (same result as `FileRecord::from_map`).
    fn file_from_pull(rel: &str, p: &mut Pull) -> std::result::Result<Option<FileRecord>, String> {
        let Some(n) = p.map_len()? else { return Ok(None) };
        let mut r = FileRecord { rel: rel.to_string(), lang: "other".into(), indexed: true, lossless: true, ..Default::default() };
        let mut extra = String::from("{");
        let mut symbols: Vec<crate::record::Sym> = Vec::new();
        for _ in 0..n {
            let Some(k) = p.str()? else {
                p.skip()?;
                p.skip()?;
                continue;
            };
            let num = |p: &mut Pull| -> std::result::Result<Option<f64>, String> { Ok(p.value()?.and_then(|v| v.as_f64())) };
            let flag = |p: &mut Pull| -> std::result::Result<Option<bool>, String> { Ok(p.value()?.and_then(|v| v.as_bool())) };
            let text = |p: &mut Pull| -> std::result::Result<Option<String>, String> {
                Ok(match p.str()? {
                    Some(s) => Some(s.into_owned()),
                    None => {
                        p.skip()?;
                        None
                    }
                })
            };
            match &*k {
                "size" => r.size = num(p)?.unwrap_or(0.0) as u64,
                "mtime" => r.mtime = num(p)?,
                "lines" => r.lines = num(p)?.unwrap_or(0.0) as u64,
                "parsed" => r.parsed = flag(p)?.unwrap_or(false),
                "indexed" => r.indexed = flag(p)?.unwrap_or(true),
                "lossless" => r.lossless = flag(p)?.unwrap_or(true),
                "hash" => r.hash = text(p)?,
                "lang" => r.lang = text(p)?.unwrap_or_else(|| "other".into()),
                "reason" => r.reason = text(p)?,
                "analyzerVersion" => r.analyzer_version = text(p)?,
                "imports" | "exports" => {
                    let start = p.pos();
                    let j = if p.arr_len()?.is_some() {
                        let mut q = p.at(start);
                        let mut t = String::new();
                        q.json_text(&mut t)?;
                        *p = q;
                        crate::record::Json::from_text(t)
                    } else {
                        p.skip()?;
                        crate::record::Json::default()
                    };
                    if k == "imports" {
                        r.imports = j;
                    } else {
                        r.exports = j;
                    }
                }
                "symbols" => {
                    if let Some(Value::Array(a)) = p.value()? {
                        symbols = a.into_iter().map(|s| crate::record::Sym::from_value(s, Some(rel))).collect();
                    }
                }
                // Call sites stay in the store: read per file by the verbs that need them (`references_of`).
                "path" | "rel" | "content" | "references" => p.skip()?,
                _ => {
                    let before = extra.len();
                    if extra.len() > 1 {
                        extra.push(',');
                    }
                    okcode_okdb::wire::push_json_str(&mut extra, &k);
                    extra.push(':');
                    if !p.json_text(&mut extra)? {
                        extra.truncate(before);
                    }
                }
            }
        }
        extra.push('}');
        r.extra = crate::record::Json::from_text(extra);
        r.symbols = symbols.into();
        Ok(Some(r))
    }

    /// One stored symbol row, decoded in place: (its `file`, the symbol without it).
    fn sym_from_pull(p: &mut Pull) -> std::result::Result<Option<(Value, crate::record::Sym)>, String> {
        let Some(n) = p.map_len()? else { return Ok(None) };
        let mut s = crate::record::Sym::default();
        let mut rest: Option<Map<String, Value>> = None;
        let mut file: Option<Value> = None;
        for _ in 0..n {
            let Some(k) = p.str()? else {
                p.skip()?;
                p.skip()?;
                continue;
            };
            let k = k.into_owned();
            let v = match p.str()? {
                Some(t) => Value::String(t.into_owned()),
                None => match p.value()? {
                    Some(v) => v,
                    None => continue, // undefined: dropped, as decode() drops it
                },
            };
            if k == "file" {
                file = Some(v);
                continue;
            }
            s.put(&mut rest, k, v);
        }
        s.finish(rest);
        Ok(file.map(|f| (f, s)))
    }

    /// The workspace's file records and packages, decoded straight into the compact in-memory form
    /// (each page converted as it arrives and dropped). Symbols are NOT loaded here: a record that has
    /// stored symbols is marked `syms_pending`, and [`load_symbols`](Self::load_symbols) fills them in
    /// when a verb first needs them, so commands that never look at symbols never decode them.
    pub fn load(&self) -> Result<Loaded> {
        let bad = |e: String| Error::msg(format!("okdb reply: {e}"));
        let mut files: IndexMap<String, FileRecord> = IndexMap::new();
        let scan_files = || {
            self.scan_rows_raw_par(FILES, &Vec::new, &|out: &mut Vec<(String, FileRecord)>, rel, p| {
                if let Some(rec) = Self::file_from_pull(rel, p).map_err(bad)? {
                    out.push((rel.to_string(), rec));
                }
                Ok(())
            })
        };
        // The id map (read only: load runs while the JS thread waits, so it never writes), read alongside the file
        // rows — except on the host's JS thread, whose reads may need that very thread: there, after them.
        let parts = if self.db.on_js_thread() {
            scan_files()
        } else {
            std::thread::scope(|s| {
                let ids = std::thread::Builder::new().name("okcode-ids".into()).spawn_scoped(s, || self.ids_ensure());
                let parts = scan_files();
                if let Ok(h) = ids {
                    let _ = h.join();
                }
                parts
            })
        }?;
        let in_place = parts.is_some();
        for part in parts.into_iter().flatten() {
            files.extend(part);
        }
        if !in_place {
            self.scan_rows(FILES, |rel, v| {
                let Value::Object(mut o) = v else { return };
                o.shift_remove("references");
                let rec = FileRecord::from_map(&rel, o, Vec::new());
                files.insert(rel, rec);
            })?;
        }
        for r in files.values_mut() {
            r.syms_pending = true;
            r.deps_pending = true;
        }
        crate::trace_mark("load: files");
        self.ids_ensure();
        crate::trace_mark("load: ids");
        Ok(Loaded { files, packages: self.load_packages()?.into_iter().map(|(_, p)| p).collect() })
    }

    /// Every stored symbol of the files `wanted` accepts, grouped by file in line order.
    pub fn load_symbols(&self, wanted: &dyn Fn(&str) -> bool) -> Result<HashMap<String, Vec<crate::record::Sym>>> {
        let bad = |e: String| Error::msg(format!("okdb reply: {e}"));
        let mut syms: HashMap<String, Vec<crate::record::Sym>> = HashMap::new();
        let in_place = self.scan_rows_raw(SYMBOLS, &mut |_, p| {
            let Some((file, sym)) = Self::sym_from_pull(p).map_err(bad)? else { return Ok(()) };
            let Some(file) = self.dec_file(&file) else { return Ok(()) };
            if wanted(&file) {
                syms.entry(file).or_default().push(sym);
            }
            Ok(())
        })?;
        if !in_place {
            self.scan_rows(SYMBOLS, |_, s| {
                let Some(Value::Object(o)) = self.dec_row(s) else { return };
                let Some(file) = o.get("file").and_then(Value::as_str).map(String::from) else { return };
                if !wanted(&file) {
                    return;
                }
                let sym = crate::record::Sym::from_map(o, Some(&file));
                syms.entry(file).or_default().push(sym);
            })?;
        }
        for list in syms.values_mut() {
            list.sort_by(|x, y| match (x.line_start(), y.line_start()) {
                (Some(p), Some(q)) => p.partial_cmp(&q).unwrap_or(std::cmp::Ordering::Equal),
                _ => std::cmp::Ordering::Equal,
            });
        }
        Ok(syms)
    }

    /// The stored call sites (`references`) of each of `rels`, read in one batch. A file without a
    /// stored row is absent from the answer.
    pub fn references_of(&self, rels: &[String]) -> Result<HashMap<String, Vec<Value>>> {
        let mut out = HashMap::new();
        for chunk in rels.chunks(256) {
            let reqs: Vec<BatchCall> = chunk.iter().map(|r| self.env_req("get", vec![json!(FILEREFS), json!(r)])).collect();
            for (rel, got) in chunk.iter().zip(self.db.call_batch(false, reqs)?) {
                if let Ok(Value::Object(mut o)) = got {
                    if let Some(Value::Array(a)) = o.remove("references") {
                        out.insert(rel.clone(), a);
                    }
                }
            }
        }
        Ok(out)
    }

    /// The lines where each of `rels` calls `name` (its stored call sites, reduced as they are read:
    /// only the numbers are kept, never the reference lists).
    pub fn call_lines_of(&self, rels: &[String], name: &str) -> Result<HashMap<String, HashSet<i64>>> {
        let mut out = HashMap::new();
        for chunk in rels.chunks(256) {
            let reqs: Vec<BatchCall> = chunk.iter().map(|r| self.env_req("get", vec![json!(FILEREFS), json!(r)])).collect();
            for (rel, got) in chunk.iter().zip(self.db.call_batch(false, reqs)?) {
                let Ok(row) = got else { continue };
                let Some(refs) = row.get("references").and_then(Value::as_array) else { continue };
                let lines: HashSet<i64> = refs
                    .iter()
                    .filter(|r| r.get("name").and_then(Value::as_str) == Some(name))
                    .filter(|r| r.get("kind").and_then(Value::as_str).map_or(true, |k| k == "call"))
                    .filter_map(|r| r.get("line").and_then(Value::as_i64))
                    .collect();
                out.insert(rel.clone(), lines);
            }
        }
        Ok(out)
    }

    /// The database's path (a lock file for the link table goes beside it).
    pub(crate) fn db_path(&self) -> &std::path::Path {
        self.db.path()
    }

    // ── the caller index (see workspace/calls.rs) ─────────────────────────

    /// Every `callfiles` row: rel → (hash, symbol signature) the file's call rows were resolved from.
    /// The link table has no row at all (never built): one key read, not the table.
    pub fn callfiles_empty(&self) -> Result<bool> {
        Ok(self.env_call("getKeys", vec![json!(CALLFILES), json!({ "limit": 1 })])?.as_array().is_none_or(|a| a.is_empty()))
    }

    pub fn callfiles(&self) -> Result<HashMap<String, (String, String)>> {
        self.ids_ensure();
        // read in place (key-ordered ranges on threads of their own); the ordinary way when this okdb cannot
        let parts = self.scan_rows_raw_par(CALLFILES, &Vec::new, &|out: &mut Vec<(String, (String, String))>, rel, p| {
            let bad = |e: String| Error::msg(format!("okdb reply: {e}"));
            // (what `v.get(k).and_then(Value::as_str).unwrap_or("")` of the decoded row gives: the last entry of a
            // repeated key, an undefined one being no entry, a value that is not a string "")
            let (mut h, mut g) = (String::new(), String::new());
            if let Some(n) = p.map_len().map_err(bad)? {
                for _ in 0..n {
                    let slot = match p.str().map_err(bad)? {
                        Some(k) if k == "hash" => Some(&mut h),
                        Some(k) if k == "sig" => Some(&mut g),
                        Some(_) => None,
                        None => {
                            p.skip().map_err(bad)?;
                            None
                        }
                    };
                    let Some(slot) = slot else {
                        p.skip().map_err(bad)?;
                        continue;
                    };
                    match p.str().map_err(bad)? {
                        Some(t) => *slot = t.into_owned(),
                        None => {
                            if p.value().map_err(bad)?.is_some() {
                                slot.clear();
                            }
                        }
                    }
                }
            }
            out.push((rel.to_string(), (h, g)));
            Ok(())
        })?;
        let mut out = HashMap::new();
        match parts {
            Some(parts) => {
                out.reserve(parts.iter().map(Vec::len).sum());
                // (in key order, as the scan hands them over: a key seen twice keeps its last row)
                out.extend(parts.into_iter().flatten());
            }
            None => self.scan_rows(CALLFILES, |rel, v| {
                let h = v.get("hash").and_then(Value::as_str).unwrap_or("").to_string();
                let g = v.get("sig").and_then(Value::as_str).unwrap_or("").to_string();
                out.insert(rel, (h, g));
            })?,
        }
        Ok(out)
    }

    // ── the link table: one pack per file + reverse postings ───────────────────────────────────────────
    //
    // `linkpack["p:<file id36>"] = { rows: [row, …] }`: a file's link rows, as they are stored (`enc_link`: `file` and
    // `target` as ids), in their order (row n = what used to be `links[<id36>:<n>]`). `linkpack[<term>] = { f: "<file
    // id36>:<row>,<row> …" }` (packs sorted): the files whose rows carry the term — `tf:<id>` / `ts:<target>` (a row's `target`, a file id
    // or a string) and `n:<name>` (its `name`; not `\n:<rel>`, which only its own file's pack is asked for). The postings are diffed on every replace (written under the call graph's sync lock: one writer).

    /// The posting terms of a pack's stored rows, each with the positions of the rows that carry it.
    fn link_terms(rows: &[Value]) -> std::collections::BTreeMap<String, Vec<usize>> {
        let mut out: std::collections::BTreeMap<String, Vec<usize>> = std::collections::BTreeMap::new();
        for (i, r) in rows.iter().enumerate() {
            if let Some(t) = r.get("target").and_then(Self::target_term) {
                out.entry(t).or_default().push(i);
            }
            if let Some(n) = r.get("name").and_then(Value::as_str) {
                if !n.starts_with("\\n:") {
                    out.entry(format!("n:{n}")).or_default().push(i);
                }
            }
        }
        out
    }

    /// The posting key of a target as stored (`enc_target`).
    fn target_term(t: &Value) -> Option<String> {
        match t {
            Value::Number(n) => Some(format!("tf:{n}")),
            Value::String(s) => Some(format!("ts:{s}")),
            _ => None,
        }
    }

    /// The stored rows of each pack key (None: no pack), one read group. A pack is stored in chunks of PACK_ROWS rows,
    /// `p:<id36>:<c>` (row n in chunk n / PACK_ROWS): a reader of a few posted rows reads only their chunks.
    fn packs_get(&self, keys: &[String]) -> Result<Vec<Option<Vec<Value>>>> {
        let mut out = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(512) {
            let reqs: Vec<BatchCall> = chunk
                .iter()
                .map(|k| self.env_req("getRange", vec![json!(LINKPACK), json!({ "start": format!("p:{k}:"), "end": format!("p:{k}:\u{10FFFF}"), "inclusiveEnd": true })]))
                .collect();
            for got in self.db.call_batch(false, reqs)? {
                // the pack's chunks `p:<id36>:<c>`, in chunk order
                let mut parts: Vec<(usize, Vec<Value>)> = got
                    .ok()
                    .and_then(|v| match v {
                        Value::Array(a) => Some(a),
                        _ => None,
                    })
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|mut e| {
                        let c = e.get("key").and_then(Value::as_str)?.rsplit(':').next()?.parse::<usize>().ok()?;
                        let rows = match e.get_mut("value").and_then(|v| v.get_mut("rows")).map(Value::take) {
                            Some(Value::Array(a)) => a,
                            _ => Vec::new(),
                        };
                        Some((c, rows))
                    })
                    .collect();
                if parts.is_empty() {
                    out.push(None);
                    continue;
                }
                parts.sort_by_key(|x| x.0);
                out.push(Some(parts.into_iter().flat_map(|x| x.1).collect()));
            }
        }
        Ok(out)
    }

    /// The posting of each term: (pack key, positions of its rows that carry the term), by pack key; absent = none.
    fn postings_get(&self, terms: &[String]) -> Result<HashMap<String, Vec<(String, Vec<usize>)>>> {
        let mut out = HashMap::new();
        for chunk in terms.chunks(512) {
            let reqs: Vec<BatchCall> = chunk.iter().map(|t| self.env_req("get", vec![json!(LINKREV), json!(t)])).collect();
            for (t, got) in chunk.iter().zip(self.db.call_batch(false, reqs)?) {
                if let Ok(v) = got {
                    out.insert(t.clone(), Self::posting_of(&v));
                }
            }
        }
        Ok(out)
    }

    /// A posting row `{ f: "<id36>:<n>,<n> <id36>:<n> …" }` (one string: cheap to read and write), packs in key order.
    fn posting_of(v: &Value) -> Vec<(String, Vec<usize>)> {
        v.get("f")
            .and_then(Value::as_str)
            .map(|f| {
                f.split(' ')
                    .filter_map(|e| {
                        let (k, at) = e.split_once(':')?;
                        Some((k.to_string(), at.split(',').filter_map(|n| n.parse().ok()).collect()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn posting_text(post: std::collections::BTreeMap<String, Vec<usize>>) -> String {
        use std::fmt::Write;
        let mut f = String::new();
        for (k, at) in post {
            if !f.is_empty() {
                f.push(' ');
            }
            f.push_str(&k);
            for (j, n) in at.iter().enumerate() {
                f.push(if j == 0 { ':' } else { ',' });
                let _ = write!(f, "{n}");
            }
        }
        f
    }

    /// The rows at the given positions of each pack (decoded, `dec_row`), with their stored target, as `("<id36>:<n>",
    /// target, row)` in the old index's order. The packs are read as they are stored and only those rows decoded.
    fn pack_rows_at(&self, sel: &[(String, Vec<usize>)]) -> Result<Vec<(String, Value, Value)>> {
        let bad = |e: String| Error::msg(format!("okdb reply: {e}"));
        let mut out: Vec<(String, Value, Value)> = Vec::new();
        // (pack key, chunk, the positions wanted in it)
        let mut chunks: Vec<(String, usize, HashSet<usize>)> = Vec::new();
        for (k, at) in sel {
            let mut by: std::collections::BTreeMap<usize, HashSet<usize>> = std::collections::BTreeMap::new();
            for &n in at {
                by.entry(n / PACK_ROWS).or_default().insert(n);
            }
            chunks.extend(by.into_iter().map(|(c, w)| (k.clone(), c, w)));
        }
        for part in chunks.chunks(512) {
            let keys: Vec<Value> = part.iter().map(|(k, c, _)| json!(format!("p:{k}:{c}"))).collect();
            let Some(bytes) = self.db.read_raw(&self.env_name, "getMany", vec![json!(LINKPACK), Value::Array(keys.clone())])? else {
                // no in-place read: the chunks decoded whole
                let reqs: Vec<BatchCall> = keys.iter().map(|k| self.env_req("get", vec![json!(LINKPACK), k.clone()])).collect();
                for ((k, c, want), got) in part.iter().zip(self.db.call_batch(false, reqs)?) {
                    let rows = got.ok().and_then(|mut v| v.get_mut("rows").map(Value::take)).and_then(|v| match v {
                        Value::Array(a) => Some(a),
                        _ => None,
                    });
                    for (i, r) in rows.into_iter().flatten().enumerate() {
                        let n = c * PACK_ROWS + i;
                        if want.contains(&n) {
                            let t = r.get("target").cloned().unwrap_or(Value::Null);
                            if let Some(v) = self.dec_row(r) {
                                out.push((format!("{k}:{n}"), t, v));
                            }
                        }
                    }
                }
                continue;
            };
            let mut p = Pull::new(&bytes);
            let mut ok = false;
            for _ in 0..p.map_len().map_err(bad)?.unwrap_or(0) {
                if !p.str().map_err(bad)?.is_some_and(|k| k == "ok") {
                    p.skip().map_err(bad)?;
                    continue;
                }
                ok = true;
                let n_vals = p.arr_len().map_err(bad)?.unwrap_or(0);
                for (k, c, want) in part.iter().take(n_vals) {
                    let Some(m) = p.map_len().map_err(bad)? else {
                        p.skip().map_err(bad)?;
                        continue;
                    };
                    for _ in 0..m {
                        if !p.str().map_err(bad)?.is_some_and(|f| f == "rows") {
                            p.skip().map_err(bad)?;
                            continue;
                        }
                        let n_rows = p.arr_len().map_err(bad)?.unwrap_or(0);
                        for i in 0..n_rows {
                            let n = c * PACK_ROWS + i;
                            if !want.contains(&n) {
                                p.skip().map_err(bad)?;
                                continue;
                            }
                            let Some(r) = p.value().map_err(bad)? else { continue };
                            let t = r.get("target").cloned().unwrap_or(Value::Null);
                            if let Some(v) = self.dec_row(r) {
                                out.push((format!("{k}:{n}"), t, v));
                            }
                        }
                    }
                }
                for _ in part.len()..n_vals {
                    p.skip().map_err(bad)?;
                }
            }
            if !ok {
                let v = okcode_okdb::wire::decode(&bytes).map_err(bad)?;
                okcode_okdb::envelope(0, v).map_err(crate::db::berr)?;
            }
        }
        out.sort_by(|a, b| key_order(&a.0, &b.0));
        Ok(out)
    }

    /// Replace the call rows of each file in `files` ((rel, rows, (hash, sig))) and drop those of `removed`, in ONE
    /// commit: the files' packs, their `linkfiles` rows and the postings they change.
    /// `fresh`: the table holds no rows for these files yet (a first build): their old packs are not read.
    pub fn calls_replace(&self, files: &[(String, Vec<Value>, (String, String))], removed: &[String], fresh: bool) -> Result<()> {
        self.calls_replace_owned(files.to_vec(), removed, fresh)
    }

    /// `calls_replace` taking the rows over (they are moved into the write, not copied).
    pub fn calls_replace_owned(&self, files: Vec<(String, Vec<Value>, (String, String))>, removed: &[String], fresh: bool) -> Result<()> {
        use std::collections::BTreeMap;
        if files.is_empty() && removed.is_empty() {
            return Ok(());
        }
        // the packs there are now (a file with no id has none), and the terms (with row positions) they posted
        let old_keys: Vec<(usize, String)> = if fresh {
            Vec::new()
        } else {
            files.iter().map(|f| f.0.as_str()).chain(removed.iter().map(String::as_str)).enumerate().filter_map(|(i, rel)| self.id_of(rel).map(|id| (i, fid36(id)))).collect()
        };
        let old_rows = self.packs_get(&old_keys.iter().map(|(_, k)| k.clone()).collect::<Vec<_>>())?;
        let mut old_terms: rustc_hash::FxHashMap<usize, BTreeMap<String, Vec<usize>>> = Default::default();
        // the old packs' chunk counts
        let mut had_pack: rustc_hash::FxHashMap<usize, usize> = Default::default();
        for ((i, _), rows) in old_keys.iter().zip(old_rows) {
            if let Some(rows) = rows {
                had_pack.insert(*i, rows.len().div_ceil(PACK_ROWS).max(1));
                old_terms.insert(*i, Self::link_terms(&rows));
            }
        }
        let put = |ty: &str, key: Value, v: Value| -> Value {
            let mut m = Map::with_capacity(2);
            m.insert("action".into(), Value::String("put".into()));
            m.insert("args".into(), Value::Array(vec![Value::String(ty.into()), key, v]));
            Value::Object(m)
        };
        let rm = |ty: &str, key: Value| json!({ "action": "remove", "args": [ty, key] });
        // term -> pack key -> its new positions (None: the file no longer carries the term)
        // (iterated in hash order below: the postings are written in one commit, keyed, so their order there decides nothing)
        let mut diff: rustc_hash::FxHashMap<String, BTreeMap<String, Option<Vec<usize>>>> = Default::default();
        let mut note = |k: &str, old: BTreeMap<String, Vec<usize>>, new: BTreeMap<String, Vec<usize>>| {
            for (t, at) in &new {
                if old.get(t) != Some(at) {
                    diff.entry(t.clone()).or_default().insert(k.to_string(), Some(at.clone()));
                }
            }
            for t in old.keys().filter(|t| !new.contains_key(*t)) {
                diff.entry(t.clone()).or_default().insert(k.to_string(), None);
            }
        };
        let mut acts: Vec<Value> = Vec::new();
        let n_files = files.len();
        for (i, (rel, rows, (hash, sig))) in files.into_iter().enumerate() {
            let lf = json!({ "hash": hash, "sig": sig });
            let old = old_terms.remove(&i).unwrap_or_default();
            let old_n = had_pack.get(&i).copied().unwrap_or(0);
            if rows.is_empty() {
                // (the table's own rows, `//sync` and `//mods`, have no pack)
                if old_n > 0 {
                    let k = self.key_prefix(&rel);
                    note(&k, old, BTreeMap::new());
                    acts.extend((0..old_n).map(|c| rm(LINKPACK, json!(format!("p:{k}:{c}")))));
                }
            } else {
                let k = self.key_prefix(&rel);
                let mut stored: Vec<Value> = rows.into_iter().map(|r| self.enc_link(&rel, r)).collect();
                note(&k, old, Self::link_terms(&stored));
                let mut c = 0;
                while !stored.is_empty() {
                    let rest = stored.split_off(stored.len().min(PACK_ROWS));
                    acts.push(put(LINKPACK, Value::String(format!("p:{k}:{c}")), obj([("rows", Value::Array(std::mem::replace(&mut stored, rest)))])));
                    c += 1;
                }
                acts.extend((c..old_n).map(|c| rm(LINKPACK, json!(format!("p:{k}:{c}")))));
            }
            acts.push(put(CALLFILES, json!(rel), lf));
        }
        for (j, rel) in removed.iter().enumerate() {
            let i = n_files + j;
            if let Some(&old_n) = had_pack.get(&i) {
                if let Some(id) = self.id_of(rel) {
                    let k = fid36(id);
                    note(&k, old_terms.remove(&i).unwrap_or_default(), BTreeMap::new());
                    acts.extend((0..old_n).map(|c| rm(LINKPACK, json!(format!("p:{k}:{c}")))));
                }
            }
            acts.push(rm(CALLFILES, json!(rel)));
            if !self.has_row(FILES, rel) {
                acts.extend(self.id_removals(&[rel]));
            }
        }
        // the postings the replace changes: read, changed, written (an empty one removed)
        let terms: Vec<String> = diff.keys().cloned().collect();
        let cur = self.postings_get(&terms)?;
        for t in terms {
            let changes = diff.remove(&t).unwrap_or_default();
            let mut post: BTreeMap<String, Vec<usize>> = cur.get(&t).map(|v| v.iter().cloned().collect()).unwrap_or_default();
            let before = post.len();
            for (k, at) in changes {
                match at {
                    Some(at) => {
                        post.insert(k, at);
                    }
                    None => {
                        post.remove(&k);
                    }
                }
            }
            if post.is_empty() {
                if before > 0 {
                    acts.push(rm(LINKREV, json!(t)));
                }
            } else {
                acts.push(put(LINKREV, json!(t), json!({ "f": Self::posting_text(post) })));
            }
        }
        for r in self.db.call_batch(false, vec![self.env_req("commit", vec![Value::Array(acts)])])? {
            r?;
        }
        Ok(())
    }

    /// The rows of the packs `keys` for which `keep(stored row)` holds, with their stored target, decoded (`dec_row`),
    /// in the order of their old keys `<id36>:<n>` as okdb ordered them (keys compare by length, then bytes).
    fn pack_rows_where(&self, keys: &[String], keep: &dyn Fn(&Value) -> bool) -> Result<Vec<(String, Value, Value)>> {
        let mut out: Vec<(String, Value, Value)> = Vec::new();
        for (k, rows) in keys.iter().zip(self.packs_get(keys)?) {
            let Some(rows) = rows else { continue };
            for (n, r) in rows.into_iter().enumerate().filter(|(_, r)| keep(r)) {
                let t = r.get("target").cloned().unwrap_or(Value::Null);
                if let Some(v) = self.dec_row(r) {
                    out.push((format!("{k}:{n}"), t, v));
                }
            }
        }
        out.sort_by(|a, b| key_order(&a.0, &b.0));
        Ok(out)
    }

    /// The link rows whose `field` (target, file or name) equals `value` exactly, at most `limit` (None = all), in the
    /// order of the old index (files by key, rows by key). (rows, whether the limit cut them).
    pub fn calls_where(&self, field: &str, value: &str, limit: Option<usize>) -> Result<(Vec<Value>, bool)> {
        let want = match field {
            "file" => self.file_key(value),
            "target" => self.enc_target(value),
            _ => json!(value),
        };
        let got: Vec<(String, Value, Value)> = match field {
            "file" => self.pack_rows_where(&self.id_of(value).map(fid36).into_iter().collect::<Vec<_>>(), &|_| true)?,
            // a file's own `\n:<rel>` row: in its pack only (`\c:` names are PHP class keys as well as `\c:<rel>`: posted)
            "name" if value.starts_with("\\n:") => self.pack_rows_where(&self.id_of(&value[3..]).map(fid36).into_iter().collect::<Vec<_>>(), &|r| r.get("name") == Some(&want))?,
            "name" => self.pack_rows_at(&Self::first_of(self.postings_get(&[format!("n:{value}")])?.into_values().next().unwrap_or_default(), limit))?,
            "target" => match Self::target_term(&want) {
                Some(t) => self.pack_rows_at(&Self::first_of(self.postings_get(&[t])?.into_values().next().unwrap_or_default(), limit))?,
                None => Vec::new(),
            },
            _ => Vec::new(),
        };
        let mut rows: Vec<Value> = got.into_iter().map(|(_, _, v)| v).filter(|v| v.get(field).and_then(Value::as_str) == Some(value)).collect();
        let cut = limit.is_some_and(|n| rows.len() > n);
        if let Some(n) = limit {
            rows.truncate(n);
        }
        Ok((rows, cut))
    }

    /// A posting cut to its first `limit + 1` rows in the old index's order (None: whole): only those are read.
    fn first_of(post: Vec<(String, Vec<usize>)>, limit: Option<usize>) -> Vec<(String, Vec<usize>)> {
        let Some(n) = limit else { return post };
        let mut keys: Vec<(String, String, usize)> = post.into_iter().flat_map(|(k, at)| at.into_iter().map(move |i| (format!("{k}:{i}"), k.clone(), i))).collect();
        keys.sort_by(|a, b| key_order(&a.0, &b.0));
        keys.truncate(n + 1);
        let mut by: std::collections::BTreeMap<String, Vec<usize>> = std::collections::BTreeMap::new();
        for (_, k, i) in keys {
            by.entry(k).or_default().push(i);
        }
        by.into_iter().collect()
    }

    /// `calls_where("target", t, None)` for each of `targets` at once (one posting read group, one pack read):
    /// target -> its rows.
    pub fn calls_into_many(&self, targets: &[String]) -> Result<HashMap<String, Vec<Value>>> {
        let mut out: HashMap<String, Vec<Value>> = HashMap::new();
        let mut term_of: HashMap<String, String> = HashMap::new(); // posting term -> target
        for t in targets {
            out.entry(t.clone()).or_default();
            if let Some(term) = Self::target_term(&self.enc_target(t)) {
                term_of.insert(term, t.clone());
            }
        }
        let terms: Vec<String> = term_of.keys().cloned().collect();
        let mut sel: std::collections::BTreeMap<String, std::collections::BTreeSet<usize>> = std::collections::BTreeMap::new();
        for (_, post) in self.postings_get(&terms)? {
            for (k, at) in post {
                sel.entry(k).or_default().extend(at);
            }
        }
        let sel: Vec<(String, Vec<usize>)> = sel.into_iter().map(|(k, at)| (k, at.into_iter().collect())).collect();
        // (in the old order already: per target it stays so)
        for (_, stored, v) in self.pack_rows_at(&sel)? {
            let Some(t) = Self::target_term(&stored).and_then(|term| term_of.get(&term)) else { continue };
            if v.get("target").and_then(Value::as_str) == Some(t.as_str()) {
                out.entry(t.clone()).or_default().push(v);
            }
        }
        Ok(out)
    }

    /// `calls_where` with a PREFIX of the target (every target inside one file: `rel#`). All rows, ordered by target
    /// then file and row (the old index's order).
    pub fn calls_where_prefix(&self, field: &str, prefix: &str) -> Result<(Vec<Value>, bool)> {
        if field != "target" {
            return Ok((Vec::new(), false));
        }
        // `rel#` (every target inside a file) is `<id36>#` as stored.
        let enc = match prefix.strip_suffix('#') {
            Some(r) if self.id_of(r).is_some() => format!("{}#", fid36(self.id_of(r).unwrap_or(0))),
            _ => prefix.to_string(),
        };
        let lo = format!("ts:{enc}");
        let hi = format!("ts:{enc}\u{10FFFF}");
        // every posting in the range, united per pack
        let mut sel: std::collections::BTreeMap<String, std::collections::BTreeSet<usize>> = std::collections::BTreeMap::new();
        let page = self.env_call("getRange", vec![json!(LINKREV), json!({ "start": lo, "end": hi, "inclusiveEnd": true })])?;
        for e in page.as_array().into_iter().flatten() {
            for (k, at) in e.get("value").map(Self::posting_of).unwrap_or_default() {
                sel.entry(k).or_default().extend(at);
            }
        }
        let sel: Vec<(String, Vec<usize>)> = sel.into_iter().map(|(k, at)| (k, at.into_iter().collect())).collect();
        let mut got = self.pack_rows_at(&sel)?;
        // the old index's order: by the target as stored, then the old key (both compare by length, then bytes)
        got.sort_by(|a, b| key_order(a.1.as_str().unwrap_or(""), b.1.as_str().unwrap_or("")).then_with(|| key_order(&a.0, &b.0)));
        let rows = got.into_iter().map(|x| x.2).filter(|v| v.get(field).and_then(Value::as_str).is_some_and(|x| x.starts_with(prefix))).collect();
        Ok((rows, false))
    }

    /// The stored imports and exports of each of `rels` (`filedeps`), in batches. A file without a row
    /// is absent.
    pub fn deps_of_files(&self, rels: &[String]) -> Result<HashMap<String, (Value, Value)>> {
        let mut out = HashMap::new();
        for chunk in rels.chunks(256) {
            let reqs: Vec<BatchCall> = chunk.iter().map(|r| self.env_req("get", vec![json!(FILEDEPS), json!(r)])).collect();
            for (rel, got) in chunk.iter().zip(self.db.call_batch(false, reqs)?) {
                if let Ok(Value::Object(mut o)) = got {
                    let i = o.remove("imports").unwrap_or_else(|| json!([]));
                    let e = o.remove("exports").unwrap_or_else(|| json!([]));
                    out.insert(rel.clone(), (i, e));
                }
            }
        }
        Ok(out)
    }

    /// The stored symbols of each of `rels` (the `file` index), grouped and in line order — for
    /// loading a few files' symbols without the whole table.
    pub fn symbols_of_files(&self, rels: &[String]) -> Result<HashMap<String, Vec<crate::record::Sym>>> {
        let mut out: HashMap<String, Vec<crate::record::Sym>> = HashMap::new();
        for chunk in rels.chunks(256) {
            let reqs: Vec<BatchCall> =
                chunk.iter().map(|r| self.env_req("byIndex", by_index(SYMBOLS, "file", self.file_key(r), None))).collect();
            for (rel, got) in chunk.iter().zip(self.db.call_batch(false, reqs)?) {
                let Ok(Value::Array(hits)) = got else { continue };
                let mut list: Vec<crate::record::Sym> = hits
                    .into_iter()
                    .filter_map(|mut h| h.get_mut("value").map(Value::take))
                    .filter(|v| v.get("file") == Some(&self.file_key(rel)))
                    .map(|v| crate::record::Sym::from_value(v, Some(rel)))
                    .collect();
                list.sort_by(|x, y| match (x.line_start(), y.line_start()) {
                    (Some(p), Some(q)) => p.partial_cmp(&q).unwrap_or(std::cmp::Ordering::Equal),
                    _ => std::cmp::Ordering::Equal,
                });
                out.insert(rel.clone(), list);
            }
        }
        Ok(out)
    }

    /// Only the `import` rows of each of `rels`, in row order (a file without a pack: no rows).
    pub fn import_rows_of(&self, rels: &[String]) -> Result<HashMap<String, Vec<Value>>> {
        let mut out: HashMap<String, Vec<Value>> = HashMap::new();
        let keyed: Vec<(&String, String)> = rels.iter().filter_map(|r| self.id_of(r).map(|id| (r, fid36(id)))).collect();
        let keys: Vec<String> = keyed.iter().map(|(_, k)| k.clone()).collect();
        for ((rel, _), rows) in keyed.iter().zip(self.packs_get(&keys)?) {
            let Some(rows) = rows else { continue };
            out.insert((*rel).clone(), rows.into_iter().filter(|r| r.get("kind").and_then(Value::as_str) == Some("import")).filter_map(|r| self.dec_row(r)).collect());
        }
        Ok(out)
    }

    /// Every link row of each of `rels`, in row order (the order of their old keys).
    pub fn links_of_files(&self, rels: &[String]) -> Result<HashMap<String, Vec<Value>>> {
        let mut out: HashMap<String, Vec<Value>> = HashMap::new();
        let keyed: Vec<(&String, String)> = rels.iter().filter_map(|r| self.id_of(r).map(|id| (r, fid36(id)))).collect();
        let keys: Vec<String> = keyed.iter().map(|(_, k)| k.clone()).collect();
        let got = self.pack_rows_where(&keys, &|_| true)?;
        let by_key: HashMap<&str, &String> = keyed.iter().map(|(r, k)| (k.as_str(), *r)).collect();
        for (k, _, v) in got {
            if let Some(rel) = by_key.get(k.as_str()) {
                out.entry((*rel).clone()).or_default().push(v);
            }
        }
        for (rel, _) in &keyed {
            out.entry((*rel).clone()).or_default();
        }
        Ok(out)
    }

    /// The stored symbols for which `keep(name, path, doc, kind)` holds, streamed: each row's few
    /// string fields are read in place and only kept rows are decoded (no symbol table in memory).
    /// `text` (lowercase, non-empty): `keep` holds only for rows whose name, path or doc contains it, case-insensitively —
    /// then an okdb that can (`range_match`) sends only those rows; `keep` still decides every row it sends.
    pub fn symbols_matching(&self, keep: &(dyn Fn(&str, &str, &str, &str) -> bool + Sync), text: Option<&str>) -> Result<Vec<Value>> {
        let bad = |e: String| Error::msg(format!("okdb reply: {e}"));
        let filter = text.filter(|t| self.range_match && okdb_filters(t)).map(|t| json!({ "fields": ["name", "path", "doc"], "contains": t, "ignoreCase": true }));
        let parts = self.scan_rows_raw_par_where(SYMBOLS, filter.as_ref(), &|| (Vec::new(), 0u64), &|(out, sent): &mut (Vec<Value>, u64), _, p| {
            *sent += 1;
            let start = p.pos();
            let Some(n) = p.map_len().map_err(bad)? else { return Ok(()) };
            let (mut name, mut path, mut doc, mut kind) = (None, None, None, None);
            for _ in 0..n {
                // (keys compared as bytes: a key that is not valid UTF-8 decodes to none of these)
                let k = p.str_bytes().map_err(bad)?;
                let slot = match k {
                    Some(b"name") => Some(&mut name),
                    Some(b"path") => Some(&mut path),
                    Some(b"doc") => Some(&mut doc),
                    Some(b"kind") => Some(&mut kind),
                    _ => None,
                };
                match slot {
                    Some(sl) => {
                        let at = p.pos();
                        match p.str() {
                            Ok(Some(v)) => *sl = Some(v),
                            _ => {
                                *p = p.at(at);
                                p.skip().map_err(bad)?;
                            }
                        }
                    }
                    None => p.skip().map_err(bad)?,
                }
            }
            fn g<'x>(x: &'x Option<std::borrow::Cow<'_, str>>) -> &'x str {
                x.as_deref().unwrap_or("")
            }
            if keep(g(&name), g(&path), g(&doc), g(&kind)) {
                if let Some(v) = p.at(start).value().map_err(bad)?.and_then(|v| self.dec_row(v)) {
                    out.push(v);
                }
            }
            Ok(())
        })?;
        let mut out: Vec<Value> = Vec::new();
        let in_place = parts.is_some();
        let mut sent = 0;
        for (part, n) in parts.into_iter().flatten() {
            out.extend(part);
            sent += n;
        }
        if !in_place {
            self.scan_rows(SYMBOLS, |_, v| {
                sent += 1;
                let g = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                if keep(&g("name"), &g("path"), &g("doc"), &g("kind")) {
                    if let Some(v) = self.dec_row(v.clone()) {
                        out.push(v);
                    }
                }
            })?;
        }
        *self.last_stream.lock().unwrap_or_else(|e| e.into_inner()) = (filter.is_some(), sent);
        Ok(out)
    }

    /// Start `symbols_matching(keep)` now on a thread of its own, for a question that asks it (as `key`) once the
    /// workspace is loaded and walked: the scan runs alongside both. `symbols_matching_as` takes it.
    pub fn prefetch_matching(self: &Arc<Self>, key: String, keep: Box<dyn Fn(&str, &str, &str, &str) -> bool + Send + Sync>, text: Option<String>) {
        let Some(at) = self.writes_quiet() else {
            return; // a write in flight: whatever it read could be half of it
        };
        let st = self.clone();
        if let Ok(handle) = std::thread::Builder::new().name("okcode-prefetch".into()).spawn(move || st.symbols_matching(&*keep, text.as_deref())) {
            if let Some(old) = self.prefetch.lock().unwrap_or_else(|e| e.into_inner()).replace(Prefetch { key, at, handle }) {
                let _ = old.handle.join();
            }
        }
    }

    /// `symbols_matching(keep)`: the prefetched answer when it was asked as `key`, nothing was written to the
    /// symbols since it started, and the caller has nothing unwritten (`settled`); else read now.
    pub fn symbols_matching_as(&self, key: &str, keep: &(dyn Fn(&str, &str, &str, &str) -> bool + Sync), text: Option<&str>, settled: bool) -> Result<Vec<Value>> {
        let mut slot = self.prefetch.lock().unwrap_or_else(|e| e.into_inner());
        // one that cannot answer this is not waited for (it is joined when the workspace closes)
        if slot.as_ref().is_some_and(|p| settled && p.key == key && self.writes_quiet() == Some(p.at)) {
            if let Some(p) = slot.take() {
                drop(slot);
                let got = p.handle.join();
                if self.writes_quiet() == Some(p.at) {
                    if let Ok(Ok(rows)) = got {
                        return Ok(rows);
                    }
                }
            }
        } else {
            drop(slot);
        }
        self.symbols_matching(keep, text)
    }

    /// The symbol writes begun so far, when every one of them has finished.
    fn writes_quiet(&self) -> Option<u64> {
        let begun = self.sym_writes[0].load(Ordering::SeqCst);
        (self.sym_writes[1].load(Ordering::SeqCst) == begun).then_some(begun)
    }

    /// A prefetch nobody took ends before the store is let go.
    pub fn join_prefetch(&self) {
        let ahead = self.prefetch.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(p) = ahead {
            let _ = p.handle.join();
        }
    }

    /// Every distinct symbol name in the store, read in place (only the names are kept).
    pub fn symbol_names(&self) -> Result<HashSet<String>> {
        let mut out: HashSet<String> = HashSet::new();
        let bad = |e: String| Error::msg(format!("okdb reply: {e}"));
        let in_place = self.scan_rows_raw(SYMBOLS, &mut |_, p| {
            let Some(n) = p.map_len().map_err(bad)? else { return Ok(()) };
            for _ in 0..n {
                let k = p.str().map_err(bad)?.map(|k| k.into_owned());
                if k.as_deref() == Some("name") {
                    if let Some(v) = p.str().map_err(bad)? {
                        if !out.contains(v.as_ref()) {
                            out.insert(v.into_owned());
                        }
                        continue;
                    }
                }
                p.skip().map_err(bad)?;
            }
            Ok(())
        })?;
        if !in_place {
            self.scan_rows(SYMBOLS, |_, v| {
                if let Some(n) = v.get("name").and_then(Value::as_str) {
                    out.insert(n.to_string());
                }
            })?;
        }
        Ok(out)
    }

    /// The stored symbols named `name` (the okdb `name` index), at most `limit`.
    pub fn symbols_named(&self, name: &str, limit: usize) -> Result<(Vec<Value>, bool)> {
        let hits = self.env_call("byIndex", by_index(SYMBOLS, "name", json!(name), Some(limit + 1)))?;
        let mut rows: Vec<Value> = match hits {
            Value::Array(a) => a
                .into_iter()
                .filter_map(|mut h| h.get_mut("value").map(Value::take))
                .filter(|v| v.get("name").and_then(Value::as_str) == Some(name))
                .filter_map(|v| self.dec_row(v))
                .collect(),
            _ => Vec::new(),
        };
        let cut = rows.len() > limit;
        rows.truncate(limit);
        Ok((rows, cut))
    }

    /// Write-through for a batch of files, in ONE transaction. Fault-isolated: one transaction means
    /// one bad row aborts every file in it, so a failed batch is retried a file at a time, and only
    /// the file that cannot be written is left out (its old rows stay, and it comes back in `failed`).
    pub fn save_files(&self, saves: &[FileRecord], removals: &[String]) -> Result<SaveOutcome> {
        if saves.is_empty() && removals.is_empty() {
            return Ok(SaveOutcome::default());
        }
        self.assign_ids(&saves.iter().map(|f| f.rel.clone()).collect::<Vec<_>>())?;
        let staged: Vec<StagedBytes> = saves.iter().map(|f| self.stage_record(f)).collect();
        self.save_staged(staged, removals)
    }

    /// saveFiles on JS-shaped records (what the binding hands over): nothing is lost to a typed round trip.
    pub fn save_files_json(&self, saves: &[Value], removals: &[String]) -> Result<SaveOutcome> {
        self.save_files_owned(saves.to_vec(), removals)
    }

    /// `save_files_json` taking the records over (their parts are moved into the write, not copied).
    fn save_files_owned(&self, saves: Vec<Value>, removals: &[String]) -> Result<SaveOutcome> {
        if saves.is_empty() && removals.is_empty() {
            return Ok(SaveOutcome::default());
        }
        let new_rels: Vec<String> = saves.iter().map(|f| indexed_text(f.get("rel"))).collect();
        self.assign_ids(&new_rels)?;
        let staged: Vec<StagedBytes> = saves.into_iter().map(|f| self.stage(f).encoded()).collect();
        self.save_staged(staged, removals)
    }

    fn save_staged(&self, staged: Vec<StagedBytes>, removals: &[String]) -> Result<SaveOutcome> {
        use okcode_okdb::wire::put;
        let _writing = WriteMark::new(&self.sym_writes);
        self.prefetch(&staged);
        let removals: Vec<String> = removals.to_vec();
        let (log, fts, content_fts, drains) = (self.log.clone(), self.fts, self.content_fts, self.drains);
        let rels: Vec<String> = staged.iter().map(|f| f.rel.clone()).collect();
        let outcome = (|| -> Result<SaveOutcome> {
            for f in &staged {
                for w in &f.warnings {
                    log(w);
                }
            }
            // stale symbol keys of every touched file, in one read group
            let stale_reqs: Vec<BatchCall> = removals
                .iter()
                .chain(staged.iter().map(|f| &f.rel))
                .map(|rel| self.env_req("byIndex", by_index(SYMBOLS, "file", self.file_key(rel), None)))
                .collect();
            let stale: Vec<Vec<Value>> = self
                .db
                .call_batch(false, stale_reqs)?
                .into_iter()
                .map(|r| r.map(|v| v.as_array().map(|hits| hits.iter().filter_map(|h| h.get("key").cloned()).collect()).unwrap_or_default()))
                .collect::<Result<_>>()?;
            let (stale_r, stale_s) = stale.split_at(removals.len());
            let rm = |ty: &str, key: Value| json!({ "action": "remove", "args": [ty, key] });
            // one item per FILE: its removes and puts commit atomically; a failing file fails alone
            // (rel, logged, bad, has a request); the requests themselves (each commit's args, encoded) go to
            // `reqs`, in item order
            let mut items: Vec<(String, bool, Option<String>, bool)> = Vec::new();
            let mut reqs: Vec<Vec<u8>> = Vec::new();
            for (rel, st) in removals.iter().zip(stale_r) {
                let mut acts = vec![rm(FILES, json!(rel))];
                acts.extend(st.iter().map(|k| rm(SYMBOLS, k.clone())));
                // (a remove of an absent key aborts the commit: only rows that exist)
                for ty in [FILEDEPS, FILEREFS] {
                    if self.has_row(ty, rel) {
                        acts.push(rm(ty, json!(rel)));
                    }
                }
                if !self.has_row(CALLFILES, rel) {
                    acts.extend(self.id_removals(&[rel]));
                }
                reqs.push(okcode_okdb::wire::encode(&json!([acts])));
                items.push((rel.clone(), false, None, true));
            }
            for (f, st) in staged.into_iter().zip(stale_s) {
                if let Some(m) = f.bad {
                    items.push((f.rel, f.logged, Some(m), false));
                    continue;
                }
                // Stale symbol rows go first, so a symbol deleted from the source does not linger in the graph.
                // (`[[...removes, ...puts]]`, the puts as staged)
                let mut args = Vec::with_capacity(f.puts.len() + 32 * st.len() + 8);
                put::arr(1, &mut args);
                put::arr(st.len() + f.n_puts, &mut args);
                for k in st {
                    put::value(&rm(SYMBOLS, k.clone()), &mut args);
                }
                args.extend_from_slice(&f.puts);
                reqs.push(args);
                items.push((f.rel, false, None, true));
            }
            let mut results = self.db.commit_batch(&self.env_name, reqs)?.into_iter();
            let (mut written, mut failed) = (0usize, Vec::new());
            for (rel, logged, bad, req) in items {
                let r: std::result::Result<(), String> = match (bad, req) {
                    (Some(m), _) => Err(m),
                    (None, true) => results.next().unwrap_or(Ok(Value::Null)).map(|_| ()).map_err(|e| e.message),
                    (None, false) => Ok(()),
                };
                match r {
                    Ok(()) => written += 1,
                    Err(e) => {
                        let error: String = e.chars().take(300).collect();
                        // an unencodable row was already logged, synchronously, by lib/store.js (when it had a log)
                        if !logged {
                            log(&format!("[okcode] {rel}: not written to the store — {error}"));
                        }
                        failed.push((rel, error));
                    }
                }
            }
            // FTS indexing is asynchronous — waiting for BOTH indexes here is what makes find() read its
            // own writes, where this process drains them. A wait only (catchUp); the live tiers are compacted once
            // COMPACT_EVERY files were written since the last compaction (and by every sync's wait_content).
            if drains {
                static SINCE: AtomicUsize = AtomicUsize::new(0);
                let compact = SINCE.fetch_add(written, Ordering::Relaxed) + written >= COMPACT_EVERY;
                if compact {
                    SINCE.store(0, Ordering::Relaxed);
                }
                let wait = if compact { "flush" } else { "catchUp" };
                if fts {
                    let _ = self.db.call("fts", None, wait, vec![json!(SYMBOLS), json!(self.env_name)]);
                }
                if content_fts {
                    let _ = self.db.call("fts", None, wait, vec![json!(FILES), json!(self.env_name)]);
                }
            }
            Ok(SaveOutcome { written, failed })
        })();
        if let (Ok(_), true, true) = (&outcome, self.drains && self.content_fts, self.profiles.lock().map_or(true, |p| p.is_empty())) {
            // indexed, and nothing else will want the text: let go of it
            if let Ok(mut g) = self.stash.lock() {
                for rel in &rels {
                    g.forget(rel);
                }
            }
        }
        outcome
    }

    /// Read, on THIS thread (a save never runs on the JS thread or the db owner), the text of every
    /// indexable file the workspace's text cache no longer holds, and stash it for the resolvers.
    fn prefetch(&self, staged: &[StagedBytes]) {
        if !self.drains || (!self.content_fts && !self.has_profiles()) {
            return;
        }
        let source = self.text_source.read().ok().and_then(|g| g.clone());
        let mut need: Vec<(String, String)> = Vec::new();
        for f in staged {
            if !f.indexed {
                continue;
            }
            let hash = f.hash.clone();
            if source.as_ref().is_some_and(|s| matches!(s(&f.rel, &hash), Cached::Text(_))) {
                continue;
            }
            need.push((f.rel.clone(), hash));
        }
        if need.is_empty() {
            return;
        }
        let rels: Vec<String> = need.iter().map(|(r, _)| r.clone()).collect();
        let Ok(got) = self.access.read(&rels) else { return };
        let got: HashMap<String, Vec<u8>> = got.into_iter().collect();
        if let Ok(mut g) = self.stash.lock() {
            for (rel, hash) in need {
                // only the bytes the row was hashed from (the file may have changed since the scan)
                if let Some(buf) = got.get(&rel).filter(|b| hash_matches(b, &hash)) {
                    g.put(&rel, &hash, Arc::from(String::from_utf8_lossy(buf).as_ref()));
                }
            }
        }
    }

    /// The rows of one file as they are written (pure; the symbols' names are coerced to strings).
    /// Fields the record does not have stay absent, as `undefined` does in JS.
    fn stage(&self, mut file: Value) -> Staged {
        let rel = indexed_text(file.get("rel"));
        if let Some(msg) = file.get("__unencodable").and_then(Value::as_str) {
            return Staged { rel, row: json!({ "indexed": false }), symbols: Vec::new(), deps: None, refs: None, warnings: Vec::new(), bad: Some(msg.to_string()), logged: file.get("__logged").and_then(Value::as_bool).unwrap_or(false) };
        }
        // Every indexed file gets an id, symbols or not (links may target it).
        let _ = self.id_or_assign(&rel);
        let mut row = Map::new();
        row.insert("rel".into(), json!(rel));
        for k in ["hash", "size", "mtime", "lang", "lines"] {
            if let Some(v) = file.get(k) {
                row.insert(k.into(), v.clone());
            }
        }
        row.insert("parsed".into(), json!(truthy(file.get("parsed"))));
        // false = opaque (binary, oversized, secret): hashed, never read — and the resolver refuses to read it too.
        row.insert("indexed".into(), json!(file.get("indexed") != Some(&Value::Bool(false))));
        let or = |k: &str, default: Value| match file.get(k) {
            Some(v) if truthy(Some(v)) => v.clone(),
            _ => default,
        };
        row.insert("reason".into(), or("reason", Value::Null));
        // (moved out of the record: read once)
        let has_deps = file.get("imports").is_some() || file.get("exports").is_some();
        let mut take_or = |k: &str, default: Value| match file.get_mut(k) {
            Some(v) if truthy(Some(v)) => v.take(),
            _ => default,
        };
        let deps = if has_deps {
            let imports = take_or("imports", json!([]));
            let exports = take_or("exports", json!([]));
            Some(obj([("imports", imports), ("exports", exports)]))
        } else {
            None
        };
        let or = |k: &str, default: Value| match file.get(k) {
            Some(v) if truthy(Some(v)) => v.clone(),
            _ => default,
        };
        // Which version of an extension's analyser produced this file's SYMBOLS (re-ingest on mismatch).
        row.insert("analyzerVersion".into(), or("analyzerVersion", Value::Null));
        // Whether the text round-trips byte-for-byte as UTF-8 (a strict write refuses a lossy decode).
        row.insert("lossless".into(), json!(file.get("lossless") != Some(&Value::Bool(false))));
        // Call sites (name, line, receiver) and local class bindings (`bind`: name, line, of) — what the
        // caller index resolves from — kept small. A call row carries no `kind` (as before).
        let has_refs = file.get("references").is_some();
        let refs: Vec<Value> = match file.get("references") {
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(|r| {
                    let kind = r.get("kind").and_then(Value::as_str);
                    let keep: &[&str] = match kind {
                        Some("call") => &["name", "line", "recv"],
                        Some("bind") => &["name", "line", "of"],
                        // a supertype as written (recv: its module, `mod.Base`), of = the subtype
                        Some("extends") => &["name", "line", "of", "recv"],
                        _ => return None,
                    };
                    let mut m = Map::new();
                    if let Some(k @ ("bind" | "extends")) = kind {
                        m.insert("kind".into(), json!(k));
                    }
                    for k in keep {
                        if let Some(v) = r.get(*k) {
                            m.insert((*k).into(), v.clone());
                        }
                    }
                    Some(Value::Object(m))
                })
                .collect(),
            _ => Vec::new(),
        };
        let refs = has_refs.then(|| obj([("references", Value::Array(refs))]));
        // The lines a recovering parser hit ERROR/MISSING nodes at (coverage reports the file as partial).
        if let Some(Value::Array(a)) = file.get_mut("syntaxErrors") {
            if !a.is_empty() {
                row.insert("syntaxErrors".into(), Value::Array(std::mem::take(a)));
            }
        }
        let row = Value::Object(row);
        let mut warnings = Vec::new();
        let syms: Vec<Value> = match file.get_mut("symbols") {
            Some(Value::Array(a)) => std::mem::take(a),
            _ => Vec::new(),
        };
        let symbols = syms.into_iter().enumerate().map(|(i, s)| self.stage_symbol(&rel, i, s, &mut warnings)).collect();
        Staged { rel, row, symbols, deps, refs, warnings, bad: None, logged: false }
    }

    /// One symbol row as it is written (key, row): `stage`'s, for the `n`th symbol of `rel`.
    fn stage_symbol(&self, rel: &str, n: usize, mut s: Value, warnings: &mut Vec<String>) -> (String, Value) {
        {
            let name = indexed_text(s.get("name"));
            if s.get("name").and_then(Value::as_str) != Some(name.as_str()) {
                warnings.push(format!("[okcode] {rel}: symbol name {} is not a string — stored as \"{name}\"", js_string(s.get("name"))));
            }
            let sym_path = if truthy(s.get("path")) { indexed_text(s.get("path")) } else { name.clone() };
            let int = |k: &str| match s.get(k) {
                Some(Value::Number(n)) if n.as_f64().map_or(false, |f| f.fract() == 0.0) => Value::Number(n.clone()),
                _ => Value::Null,
            };
            let key = format!("{}:{}", self.key_prefix(rel), n);
            let mut sym = Map::new();
            sym.insert("file".into(), self.enc_file(rel));
            sym.insert("name".into(), json!(name));
            for k in ["kind", "lineStart", "lineEnd"] {
                if let Some(v) = s.get(k) {
                    sym.insert(k.into(), v.clone());
                }
            }
            // Character offsets, so a symbol rehydrated after a restart reads and edits the same region.
            sym.insert("start".into(), int("start"));
            sym.insert("end".into(), int("end"));
            sym.insert("path".into(), json!(sym_path));
            let exported = truthy(s.get("exported"));
            let mut keep = |k: &str, default: Value| if truthy(s.get(k)) { s[k].take() } else { default };
            sym.insert("parent".into(), keep("parent", Value::Null));
            sym.insert("signature".into(), keep("signature", Value::Null));
            sym.insert("doc".into(), keep("doc", json!("")));
            sym.insert("exported".into(), json!(exported));
            (key, Value::Object(sym))
        }
    }

    /// `stage(f.to_json(false)).encoded()`, written straight from the record: no `Value` for the rows, the symbols or
    /// the references (the same bytes; a record or symbol holding a field of an unusual type goes that way instead).
    fn stage_record(&self, f: &FileRecord) -> StagedBytes {
        use crate::workspace::refs::{self, Any};
        use okcode_okdb::wire::put;
        let Some(x) = refs::stage_extra(f.extra.text()) else { return self.stage(f.to_json(false)).encoded() };
        let rel = &f.rel;
        // Every indexed file gets an id, symbols or not (links may target it).
        let _ = self.id_or_assign(rel);
        let mut o: Vec<u8> = Vec::with_capacity(256 + 160 * f.symbols.len());
        let mut n_puts = 0;
        fn text(s: &Option<String>) -> Option<&str> {
            s.as_deref().filter(|s| !s.is_empty())
        }
        // files
        let syntax = match &x.syntax_errors {
            Some(Value::Array(a)) if !a.is_empty() => Some(a),
            _ => None,
        };
        put_head(FILES, &mut o);
        put::str(rel, &mut o);
        put::map(10 + usize::from(f.hash.is_some()) + usize::from(syntax.is_some()), &mut o);
        put::str("rel", &mut o);
        put::str(rel, &mut o);
        if let Some(h) = &f.hash {
            put::str("hash", &mut o);
            put::str(h, &mut o);
        }
        put::str("size", &mut o);
        put_u64(f.size, &mut o);
        put::str("mtime", &mut o);
        match f.mtime {
            Some(m) => put::f64(m, &mut o),
            None => put::nil(&mut o),
        }
        put::str("lang", &mut o);
        put::str(&f.lang, &mut o);
        put::str("lines", &mut o);
        put_u64(f.lines, &mut o);
        put::str("parsed", &mut o);
        put::bool(f.parsed, &mut o);
        put::str("indexed", &mut o);
        put::bool(f.indexed, &mut o);
        for (k, v) in [("reason", text(&f.reason)), ("analyzerVersion", text(&f.analyzer_version))] {
            put::str(k, &mut o);
            match v {
                Some(v) => put::str(v, &mut o),
                None => put::nil(&mut o),
            }
        }
        put::str("lossless", &mut o);
        put::bool(f.lossless, &mut o);
        if let Some(a) = syntax {
            put::str("syntaxErrors", &mut o);
            put::arr(a.len(), &mut o);
            for e in a {
                put::value(e, &mut o);
            }
        }
        n_puts += 1;
        // filedeps (a record loaded without its imports leaves the stored row as it is)
        if !f.deps_pending {
            put_head(FILEDEPS, &mut o);
            put::str(rel, &mut o);
            put::map(2, &mut o);
            put::str("imports", &mut o);
            put::value(&f.imports.list_value(), &mut o);
            put::str("exports", &mut o);
            put::value(&f.exports.list_value(), &mut o);
            n_puts += 1;
        }
        // filerefs: what `stage` keeps of each reference
        if let Some(list) = &x.refs {
            let kept: Vec<(&refs::StoredRef, Option<&str>, &[&str])> = list
                .iter()
                .flatten()
                .filter_map(|r| {
                    let kind = r.kind.as_ref().and_then(Any::as_str);
                    let keep: &[&str] = match kind {
                        Some("call") => &["name", "line", "recv"],
                        Some("bind") => &["name", "line", "of"],
                        Some("extends") => &["name", "line", "of", "recv"],
                        _ => return None,
                    };
                    Some((r, kind.filter(|k| *k != "call"), keep))
                })
                .collect();
            put_head(FILEREFS, &mut o);
            put::str(rel, &mut o);
            put::map(1, &mut o);
            put::str("references", &mut o);
            put::arr(kept.len(), &mut o);
            for (r, kind, keep) in kept {
                let field = |k: &str| match k {
                    "name" => r.name.as_ref(),
                    "line" => r.line.as_ref(),
                    "recv" => r.recv.as_ref(),
                    _ => r.of.as_ref(),
                };
                put::map(usize::from(kind.is_some()) + keep.iter().filter(|k| field(k).is_some()).count(), &mut o);
                if let Some(k) = kind {
                    put::str("kind", &mut o);
                    put::str(k, &mut o);
                }
                for k in keep {
                    if let Some(v) = field(k) {
                        put::str(k, &mut o);
                        v.put(&mut o);
                    }
                }
            }
            n_puts += 1;
        }
        // symbols
        let mut warnings = Vec::new();
        let file = {
            let mut b = Vec::new();
            put::value(&self.enc_file(rel), &mut b);
            b
        };
        let prefix = self.key_prefix(rel);
        for (i, s) in f.symbols.iter().enumerate() {
            put_head(SYMBOLS, &mut o);
            n_puts += 1;
            let Some(p) = s.parts() else {
                let (k, v) = self.stage_symbol(rel, i, s.to_json(), &mut warnings);
                put::str(&k, &mut o);
                put::value(&v, &mut o);
                continue;
            };
            put::str(&format!("{prefix}:{i}"), &mut o);
            put::map(9 + usize::from(p.kind.is_some()) + usize::from(p.line_start.is_some()) + usize::from(p.line_end.is_some()), &mut o);
            put::str("file", &mut o);
            o.extend_from_slice(&file);
            put::str("name", &mut o);
            put::str(p.name, &mut o);
            if let Some(k) = p.kind {
                put::str("kind", &mut o);
                match k {
                    Some(k) => put::str(k, &mut o),
                    None => put::nil(&mut o),
                }
            }
            for (k, v) in [("lineStart", p.line_start), ("lineEnd", p.line_end)] {
                if let Some(v) = v {
                    put::str(k, &mut o);
                    match v {
                        Some(n) => put::int(i64::from(n), &mut o),
                        None => put::nil(&mut o),
                    }
                }
            }
            for (k, v) in [("start", p.start), ("end", p.end)] {
                put::str(k, &mut o);
                match v {
                    Some(n) => put::int(i64::from(n), &mut o),
                    None => put::nil(&mut o),
                }
            }
            put::str("path", &mut o);
            put::str(p.path.filter(|x| !x.is_empty()).unwrap_or(p.name), &mut o);
            for (k, v) in [("parent", p.parent), ("signature", p.signature)] {
                put::str(k, &mut o);
                match v.filter(|x| !x.is_empty()) {
                    Some(v) => put::str(v, &mut o),
                    None => put::nil(&mut o),
                }
            }
            put::str("doc", &mut o);
            put::str(p.doc.unwrap_or(""), &mut o);
            put::str("exported", &mut o);
            put::bool(p.exported, &mut o);
        }
        StagedBytes { rel: rel.clone(), indexed: f.indexed, hash: f.hash.clone().unwrap_or_default(), warnings, bad: None, logged: false, puts: o, n_puts }
    }

    /// The dependency surface. Separate from files and symbols because it has a different lifetime.
    pub fn save_packages(&self, list: &[Value]) -> Result<()> {
        if list.is_empty() {
            return Ok(());
        }
        let acts: Vec<Value> = list.iter().map(|p| json!({ "action": "put", "args": [PACKAGES, js_string(p.get("name")), p] })).collect();
        self.env_call("commit", vec![Value::Array(acts)]).map(|_| ())
    }

    fn search_opts(limit: usize, mode: &str) -> Value {
        json!({ "limit": limit.min(9_007_199_254_740_991), "mode": if mode == "or" { "or" } else { "and" } })
    }

    /// search(query, limit = 20, mode = 'and') → symbol rows with `relevance`; None = FTS unavailable.
    /// The MODE is the caller's, deliberately: the fallback belongs to whoever can see both answers.
    pub fn search_opt(&self, query: &str, limit: usize, mode: &str) -> Option<Vec<Value>> {
        if !self.sym_ready() {
            return None;
        }
        let docs = self.db.call("fts", None, "ftsQuery", vec![json!(SYMBOLS), json!(FTS_NAME), json!(query), json!({}), Self::search_opts(limit, mode), json!(self.env_name)]).ok()?;
        Some(
            docs.as_array()?
                .iter()
                .filter_map(|d| {
                    let mut v = self.dec_row(d.get("value").filter(|v| !v.is_null())?.clone())?;
                    if let Value::Object(o) = &mut v {
                        o.insert("relevance".into(), json!(d.get("score").and_then(Value::as_f64).unwrap_or(0.0)));
                    }
                    Some(v)
                })
                .collect(),
        )
    }

    /// search(query, limit, mode): `[]` when the symbol index is unavailable (see `search_opt`).
    pub fn search(&self, query: &str, limit: usize, mode: &str) -> Result<Vec<Value>> {
        Ok(self.search_opt(query, limit, mode).unwrap_or_default())
    }

    /// searchContent(query, limit = 10, { mode = 'and' }) → `[{ file, hash, lang, relevance }]`;
    /// None = no content index (or not READY yet: being built). Quoting the matching lines needs the text, which the
    /// workspace has.
    pub fn search_content_opt(&self, query: &str, limit: usize, mode: &str) -> Option<Vec<Value>> {
        if !self.content_ready() {
            return None;
        }
        let docs = self.db.call("fts", None, "ftsQuery", vec![json!(FILES), json!(FTS_NAME), json!(query), json!({}), Self::search_opts(limit, mode), json!(self.env_name)]).ok()?;
        Some(
            docs.as_array()?
                .iter()
                .filter_map(|d| {
                    let v = d.get("value").filter(|v| !v.is_null())?;
                    Some(json!({
                        "file": d.get("key").cloned().unwrap_or(Value::Null),
                        "hash": v.get("hash").cloned().unwrap_or(Value::Null),
                        "lang": v.get("lang").cloned().unwrap_or(Value::Null),
                        "relevance": d.get("score").and_then(Value::as_f64).unwrap_or(0.0),
                    }))
                })
                .collect(),
        )
    }

    /// searchContent(query, limit = 10, { mode = 'and' }): `[]` when there is no content index.
    pub fn search_content(&self, query: &str, limit: usize, mode: &str) -> Result<Vec<Value>> {
        Ok(self.search_content_opt(query, limit, mode).unwrap_or_default())
    }

    /// grep's ACCELERATOR, never its gate: the rels of every file the content index says holds all of
    /// `literal`'s indexable terms. None whenever that promise cannot be kept: no terms, no content
    /// index, or an index that has not caught up with the files type. Keys only.
    pub fn content_candidates(&self, literal: &str) -> Result<Option<HashSet<String>>> {
        Ok(self.content_candidates_ordered(literal)?.map(|v| v.into_iter().collect()))
    }

    /// okdb trigram `contains(literal)`: a SOUND superset of the files with a line holding `literal`
    /// (case-sensitively or under Unicode simple case folding), split as okdb answers it. None = unknown
    /// (no trigram index, a piece too short, not ready, lagging, too many pending writes) or an okdb error.
    pub fn trigram_candidates(&self, literal: &str) -> Option<TriCandidates> {
        if !self.tri_on() {
            return None;
        }
        let opts = json!({ "limit": CONTAINS_LIMIT, "detail": true });
        let v = self.db.call("fts", None, "contains", vec![json!(FILES), json!(TRI_NAME), json!(literal), opts, json!(self.env_name)]).ok()?;
        if !v.is_object() {
            return None;
        }
        let keys = |k: &str| -> Vec<String> { v.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default() };
        Some(TriCandidates { keys: keys("keys"), unvouched: keys("unvouched"), pending: keys("pending") })
    }

    /// okdb `containsQuery(tree, {detail, stopAt})` on `tri` (word leaves name index `text`): one
    /// SOUND superset for the whole tree. None = unknown (null answer), or okdb rejected the query
    /// (INVALID_FTS / NOT_FOUND: logged once, then the tree path is off for this store).
    pub fn trigram_query(&self, tree: &Value, stop_at: usize) -> Option<TriCandidates> {
        use std::sync::atomic::Ordering;
        if !self.tri_query || !self.tri_on() || self.cq_failed.load(Ordering::Relaxed) {
            return None;
        }
        let opts = json!({ "limit": CONTAINS_LIMIT, "detail": true, "stopAt": stop_at });
        let v = match self.db.call("fts", None, "containsQuery", vec![json!(FILES), json!(TRI_NAME), tree.clone(), opts, json!(self.env_name)]) {
            Ok(v) => v,
            Err(e) => {
                if matches!(e.code.as_deref(), Some("INVALID_FTS") | Some("NOT_FOUND")) && !self.cq_failed.swap(true, Ordering::Relaxed) {
                    self.log(&format!("[okcode] trigram containsQuery unavailable ({}): {}", e.code.as_deref().unwrap_or(""), e.message));
                }
                return None;
            }
        };
        if !v.is_object() {
            return None;
        }
        let keys = |k: &str| -> Vec<String> { v.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default() };
        Some(TriCandidates { keys: keys("keys"), unvouched: keys("unvouched"), pending: keys("pending") })
    }

    /// The tree path is available (and has not failed).
    pub fn tri_query(&self) -> bool {
        self.tri_query && self.tri_on() && !self.cq_failed.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The word index's answer alone (fts.contains or the term search): see `content_candidates`.
    pub fn word_candidates(&self, literal: &str) -> Result<Option<HashSet<String>>> {
        self.content_candidates(literal)
    }

    /// What the word index may have missed (see `UNREAD_KEY`). None = do not trust it. To be asked BEFORE and AFTER the
    /// index's answer, and united. After: an answer that got past a skipped change comes after the error reached okdb, so
    /// after the record's commit (a change not got past is pending to okdb, or the answer is null). Before: an entry
    /// dropped in between (its row was written anew) is one the answer, given before that write, may still need.
    pub fn word_unread(&self) -> Option<HashSet<String>> {
        unread(&self.db, &self.env_name)
    }

    /// `content_candidates` in okdb's key order, de-duplicated (the order a JS `Set` would iterate in), then the files
    /// the index may have missed.
    pub fn content_candidates_ordered(&self, literal: &str) -> Result<Option<Vec<String>>> {
        if !self.content_ready() {
            return Ok(None);
        }
        let Some(mut missed) = self.word_unread() else { return Ok(None) };
        let Some(mut out) = self.word_answer(literal)? else { return Ok(None) };
        let Some(after) = self.word_unread() else { return Ok(None) };
        missed.extend(after);
        for k in &out {
            missed.remove(k);
        }
        out.extend(missed);
        Ok(Some(out))
    }

    fn word_answer(&self, literal: &str) -> Result<Option<Vec<String>>> {
        if !self.content_fts {
            return Ok(None);
        }
        // okdb's fts.contains: a sound, case-insensitive superset straight from the term dictionary (infix,
        // stopwords, truncation and pending writes handled okdb-side), or null = unknown. Older okdb builds
        // don't have it (NOT_IMPLEMENTED_NATIVE) → the term-search path below. ASCII-only literals: contains
        // promises ASCII folding, and okcode's ignore-case is Unicode.
        if literal.is_ascii() {
            let opts = json!({ "limit": CONTAINS_LIMIT });
            if let Ok(v) = self.db.call("fts", None, "contains", vec![json!(FILES), json!(FTS_NAME), json!(literal), opts, json!(self.env_name)]) {
                if let Some(a) = v.as_array() {
                    let mut seen = HashSet::new();
                    return Ok(Some(a.iter().filter_map(|k| k.as_str().map(String::from)).filter(|k| seen.insert(k.clone())).collect()));
                }
                // Null: unknown to the index. The term search can't do better (no indexable run, not ready,
                // lagging, or too many candidates) → let the caller fall back to the target / a scan.
                if v.is_null() {
                    return Ok(None);
                }
            }
        }
        let stop: Vec<String> = STOPWORDS.iter().map(|s| s.to_string()).collect();
        let terms = okcode_analysis::grep::index_terms(literal, &stop, 2, 64);
        if terms.is_empty() {
            return Ok(None);
        }
        let joined = terms.join(" ");
        let r = (|| -> Result<Option<Vec<String>>> {
            let list = self.db.call("fts", None, "list", vec![json!(FILES), json!(self.env_name)])?;
            let meta = list.as_array().and_then(|l| l.iter().find(|x| x.get("name").and_then(Value::as_str) == Some(FTS_NAME)).cloned());
            match meta {
                Some(m) if m.get("status").and_then(Value::as_str) == Some("ready") && m.get("lag").and_then(Value::as_f64) == Some(0.0) => {}
                _ => return Ok(None),
            }
            let opts = json!({ "limit": 9_007_199_254_740_991u64, "prefix": true, "keysOnly": true });
            let keys = self.db.call("fts", None, "search", vec![json!(FILES), json!(FTS_NAME), json!(joined), opts, json!(self.env_name)])?;
            Ok(Some(keys.as_array().map(|a| a.iter().filter_map(|k| k.as_str().map(String::from)).collect()).unwrap_or_default()))
        })();
        Ok(r.ok().flatten().map(|keys| {
            let mut seen = HashSet::new();
            keys.into_iter().filter(|k| seen.insert(k.clone())).collect()
        }))
    }

    // ── embeddings ─────────────────────────────────────────────────────────

    /// True when some profile is usable or pending (a passive process waiting for the pipeline).
    pub fn has_profiles(&self) -> bool {
        self.profiles.lock().map(|p| p.values().any(|p| p.error.is_none())).unwrap_or(false)
    }

    pub fn add_profile(&self, profile: Value) -> Result<Value> {
        Ok(self.ensure_profile(&profile)?.to_json())
    }

    fn ensure_profile(&self, profile: &Value) -> Result<ProfileState> {
        let name = match profile.get("name") {
            Some(n) if truthy(Some(n)) => js_string(Some(n)),
            _ => return Err(Error::msg("an embedding profile needs a name")),
        };
        let embedder = match profile.get("embedder") {
            Some(e) if e.is_object() => e.clone(),
            _ => return Err(Error::msg(format!("profile \"{name}\" needs an embedder config"))),
        };
        // The vector space this profile embeds into, minus the dims (the provider, not a derived factory
        // type); a bare store profile falls back to its embedder config.
        let parts = match profile.get("identity") {
            Some(i) if truthy(Some(i)) => Parts::from_json(i),
            _ => identity::parts_of(&embedder),
        };
        let model = embedder.get("model").filter(|m| truthy(Some(m))).or_else(|| embedder.get("type").filter(|t| truthy(Some(t)))).map(|m| js_string(Some(m)));
        let mut st = ProfileState {
            name: name.clone(),
            model,
            parts,
            dims: None,
            identity: None,
            pipeline: None,
            scoped: None,
            embedder_name: None,
            error: None,
            pending: None,
            spec: profile.clone(),
            gen: next_gen(),
        };
        self.put_profile(&st);
        self.attach(&mut st);
        self.put_profile_if_current(&st);
        Ok(st)
    }

    fn put_profile(&self, st: &ProfileState) {
        if let Ok(mut p) = self.profiles.lock() {
            p.insert(st.name.clone(), st.clone());
        }
    }

    /// Store `st` only while it is still the state `addProfile` made for its name.
    fn put_profile_if_current(&self, st: &ProfileState) {
        if let Ok(mut p) = self.profiles.lock() {
            if p.get(&st.name).map_or(false, |cur| cur.gen == st.gen) {
                p.insert(st.name.clone(), st.clone());
            }
        }
    }

    fn snapshot_profiles(&self) -> Vec<ProfileState> {
        self.profiles.lock().map(|p| p.values().cloned().collect()).unwrap_or_default()
    }

    /// One attempt to bring a profile up — create/repair where engines run, attach-only elsewhere.
    /// Concurrent callers for one profile share the in-flight attempt (no lock is held while it runs).
    fn attach(&self, st: &mut ProfileState) {
        let (attempt, leader) = {
            let mut m = self.attaching.lock().unwrap_or_else(|e| e.into_inner());
            match m.get(&(st.name.clone(), st.gen)) {
                Some(a) => (a.clone(), false),
                None => {
                    let a = Arc::new(Attempt { done: std::sync::Condvar::new(), outcome: Mutex::new(None) });
                    m.insert((st.name.clone(), st.gen), a.clone());
                    (a, true)
                }
            }
        };
        if !leader {
            let mut g = attempt.outcome.lock().unwrap_or_else(|e| e.into_inner());
            while g.is_none() {
                g = attempt.done.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            if let Some(done) = g.clone() {
                *st = done;
            }
            return;
        }
        let mut work = st.clone();
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.attach_outcome(&mut work)));
        if ran.is_err() {
            work.error = Some("attaching the embedding profile panicked".into());
            work.pending = None;
        }
        *attempt.outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(work.clone());
        self.attaching.lock().unwrap_or_else(|e| e.into_inner()).remove(&(st.name.clone(), st.gen));
        attempt.done.notify_all();
        *st = work;
    }

    fn attach_outcome(&self, st: &mut ProfileState) {
        match self.attach_once(st) {
            Ok(Attach::Done) => {
                st.pending = None;
                st.error = None;
            }
            Ok(Attach::Wait(why)) => {
                st.pending = Some(why);
                st.error = None;
                st.pipeline = None;
                st.scoped = None;
            }
            Err(e) => {
                st.error = Some(e.message.clone());
                st.pending = None;
                self.log(&format!("[okcode] embedding profile {} unavailable: {}", st.name, e.message));
            }
        }
    }

    /// A pending profile (passive process) tries again: cheap — durable record reads, no model call.
    fn retry_pending(&self) {
        for mut st in self.snapshot_profiles().into_iter().filter(|p| p.pending.is_some()) {
            self.attach(&mut st);
            self.put_profile_if_current(&st);
        }
    }

    /// The okdb features the store uses for embeddings (embeddings, engines, pipelines) go
    /// through `DbHost::call(scope, env, method, args) -> JSON`. These are all
    /// the store's calls; env is Some only where listed; args/results are JSON, absent = null):
    ///
    /// - `engines.apiCall(type, name, method, args[]) -> {"value": v}` or `{"__absent": true}` when the
    ///   engine is missing or has no api/method (JS `engine.api?.[method]?.(...args)`). Used for the
    ///   embedder (`health`, `dims`) and the indexer (`stats`, `flush`).
    /// - `engines.getEngine(type, name) -> null | {"hasApi": bool, "isRunning": bool, "docEntry": {..}}`
    /// - `engines.engineStart(type, name)`, `engines.restart(type, name)`,
    ///   `engines.patchDeclaration(type, name, patch)` (patch e.g. `{"config": {..}}`)
    /// - `embeddings.resolveModelDims(type, model) -> int | null`
    /// - `embeddings.createEmbedder(name, spec, {}, envName)`, `embeddings.createPipeline(name, cfg)`
    /// - `embeddings.ensureTypeEnv(envName, type)` (JS `_ensureTypeEnv`)
    /// - `embeddings.durableStats(scoped)` (JS `_durableIndexerStats`)
    /// - `embeddings.search(scoped, query: string | number[], {"limit": n}) -> [{key, score, ..}]`
    ///   (JS `search(scoped).search(query, opts)`)
    /// - `embeddings.describeChunk(scoped, file, chunkHash, row | null)`; may fail `FIELD_RESOLVER_PENDING`
    /// - `pipelines.listRecords()`, `pipelines.get(name)` (-> `{engines: [..]}`), `pipelines.getRecord(name)`
    ///   (all three with `env` = the store's env name)
    ///
    /// A method the db does not offer MUST fail with `Error.code == "OKCODE_NOT_IMPLEMENTED"` (and only
    /// then): the store reads that as "feature absent" (JS feature guards). Any other error is a failure.
    fn emb(&self, scope: &str, env: Option<&str>, method: &str, args: Vec<Value>) -> Result<Value> {
        self.db.call(scope, env, method, args)
    }

    /// The dimension a previous run already committed to, read off the pipeline record it left behind.
    fn dims_from_records(&self, parts: &Parts) -> Option<Value> {
        let recs = self.emb("pipelines", Some(&self.env_name), "listRecords", vec![]).ok()?;
        let names: Vec<String> = recs
            .as_array()?
            .iter()
            .map(|r| {
                let n = r.get("value").and_then(|v| v.get("name")).filter(|n| truthy(Some(n)));
                match n.or_else(|| r.get("key").filter(|k| truthy(Some(k)))) {
                    Some(n) => js_string(Some(n)),
                    None => String::new(),
                }
            })
            .collect();
        identity::find_pipeline(&names, parts, &Value::Null).map(|(_, d)| json!(d))
    }

    /// The member engines (type@name) a pipeline record names that have no engine record.
    fn missing_members(&self, pipeline: &str) -> Vec<String> {
        let Ok(view) = self.emb("pipelines", Some(&self.env_name), "get", vec![json!(pipeline)]) else { return Vec::new() };
        view.get("engines")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|e| e.get("exists") == Some(&Value::Bool(false)))
                    .map(|e| format!("{}@{}", js_string(e.get("type")), js_string(e.get("name"))))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `engine.api.<method>(args)` through the engines facade: Some(value) or None when the engine has no api.
    fn api_call(&self, ty: &str, name: &str, method: &str, args: Vec<Value>) -> Result<Option<Value>> {
        let r = match self.emb("engines", None, "apiCall", vec![json!(ty), json!(name), json!(method), Value::Array(args)]) {
            // a passive process (engines role off): no live engine here, as JS's getRunningEngine() → null
            Err(e) if e.code.as_deref() == Some("ENGINE_SYSTEM_NOT_STARTED") => return Ok(None),
            r => r?,
        };
        if r.get("__absent").is_some() {
            return Ok(None);
        }
        Ok(Some(r.get("value").cloned().unwrap_or(Value::Null)))
    }

    fn get_engine(&self, ty: &str, name: &str) -> Option<Value> {
        self.emb("engines", None, "getEngine", vec![json!(ty), json!(name)]).ok().filter(|v| !v.is_null())
    }

    fn attach_once(&self, st: &mut ProfileState) -> Result<Attach> {
        let profile = st.spec.clone();
        let parts = st.parts.clone();
        // A host's own embed function is told WHICH workspace it embeds for: the id rides in the embedder
        // config — the one thing okdb hands a factory — which is not part of the vector space's fingerprint.
        let custom = parts.r#type == "custom";
        let mut embedder = profile["embedder"].clone();
        if custom {
            if let Value::Object(o) = &mut embedder {
                o.insert("workspace".into(), json!(self.id));
            }
        }
        let creates = self.creates;
        let env_name = &self.env_name;

        let mut dims: Option<Value> = [profile.get("dims"), embedder.get("dims")].into_iter().flatten().find(|d| truthy(Some(d))).cloned();
        if dims.is_none() {
            let model = if parts.model.is_empty() { embedder.get("model").cloned().unwrap_or(Value::Null) } else { json!(parts.model) };
            dims = match self.emb("embeddings", None, "resolveModelDims", vec![json!(parts.r#type), model]) {
                Ok(d) => Some(d).filter(|d| truthy(Some(d))),
                Err(e) if not_implemented(&e) => None,
                Err(e) => return Err(e),
            };
        }
        if dims.is_none() {
            dims = self.dims_from_records(&parts);
        }
        let mut embedder_ref: Option<Value> = None;
        if dims.is_none() {
            // A passive process must not probe the model (that starts an engine): the dims arrive with
            // the indexing process's record.
            if !creates {
                return Ok(Attach::Wait("waiting for an indexing process to create the pipeline".into()));
            }
            // Dimensionality is the model's to state, not ours to assume. Start the embedder on its own
            // (probing it) and hand the same engine to the pipeline. Named after the space too: a url
            // change must probe the NEW endpoint, not reuse an engine still pointed at the old one.
            let space = identity::short_hash(&serde_json::to_string(&json!([parts.r#type, parts.endpoint, parts.model]))?);
            let emb_name = format!("{env_name}:emb_{}_{space}", identity::slug(&st.name));
            let engine = match self.get_engine("embedder", &emb_name) {
                Some(e) => e,
                None => self.emb("embeddings", None, "createEmbedder", vec![json!(emb_name), embedder.clone(), json!({}), json!(env_name)])?,
            };
            let has_api = engine.get("hasApi") != Some(&Value::Bool(false));
            let health = if has_api { self.api_call("embedder", &emb_name, "health", vec![])? } else { None };
            let api_dims = if has_api { self.api_call("embedder", &emb_name, "dims", vec![]).ok().flatten() } else { None };
            dims = api_dims.filter(|d| truthy(Some(d))).or_else(|| health.as_ref().and_then(|h| h.get("dims")).filter(|d| truthy(Some(d))).cloned());
            if dims.is_none() {
                return Err(Error::msg(format!("could not learn the dimensions of {} — pass dims", st.model.clone().unwrap_or_else(|| "null".into()))));
            }
            embedder_ref = Some(json!({ "name": emb_name }));
        }
        let dims = dims.unwrap();
        let pipeline = identity::pipeline_name(&parts, &dims).map_err(Error::msg)?;
        let scoped = format!("{env_name}:{pipeline}");
        st.dims = Some(dims.clone());
        st.pipeline = Some(pipeline.clone());
        st.scoped = Some(scoped);
        st.identity = identity::identity_of(&parts, &dims);

        let rec_of = || -> Result<Option<Value>> { Ok(Some(self.emb("pipelines", Some(env_name), "getRecord", vec![json!(pipeline)])?).filter(|r| !r.is_null())) };
        let mut existing = rec_of()?;
        if existing.is_none() && !creates {
            return Ok(Attach::Wait("waiting for an indexing process to create the pipeline".into()));
        }
        // A record is not proof of a working pipeline: one whose member engines are gone never indexes.
        // Where engines run, hand it back to createPipeline, which re-creates the missing members.
        if existing.is_some() && creates {
            let missing = self.missing_members(&pipeline);
            if !missing.is_empty() {
                self.log(&format!("[okcode] pipeline {pipeline} is missing {} — repairing it", missing.join(", ")));
                existing = None;
            }
        }
        if existing.is_none() {
            let mut cfg = profile.get("pipeline").and_then(Value::as_object).cloned().unwrap_or_default();
            cfg.insert("source_type".into(), json!(FILES));
            cfg.insert("source_env".into(), json!(env_name));
            cfg.insert("field".into(), json!(PREPARED));
            cfg.insert("chunk".into(), json!({ "strategy": chunkmod::STRATEGY, "size": chunkmod::CHUNK }));
            cfg.insert("dims".into(), dims.clone());
            let emb_cfg = match embedder_ref {
                Some(r) => r,
                None => {
                    let mut e = embedder.as_object().cloned().unwrap_or_default();
                    e.insert("dims".into(), dims.clone());
                    Value::Object(e)
                }
            };
            cfg.insert("embedder".into(), emb_cfg);
            self.emb("embeddings", None, "createPipeline", vec![json!(pipeline), Value::Object(cfg)])?;
        }
        let rec = rec_of()?;
        st.embedder_name = rec
            .as_ref()
            .and_then(|r| r.get("engines"))
            .and_then(Value::as_array)
            .and_then(|a| a.iter().find(|e| e.get("role").and_then(Value::as_str) == Some("embedder")))
            .and_then(|e| e.get("name"))
            .map(|n| js_string(Some(n)));
        // The embedder is a lifecycle-skipped member of the pipeline record, so bringing a pipeline back
        // up may start the indexer but not the thing it embeds with. Start it explicitly wherever engines run.
        if creates {
            if let Some(en) = st.embedder_name.clone() {
                if let Some(eng) = self.get_engine("embedder", &en) {
                    // A pipeline created before the embedder config carried its workspace: patched in, then
                    // restarted so the running instance has it. The fingerprint does not move.
                    let cfg = eng.get("docEntry").and_then(|d| d.get("value")).and_then(|v| v.get("config")).cloned();
                    if let (true, Some(Value::Object(cfg))) = (custom, cfg) {
                        if cfg.get("workspace").and_then(Value::as_str) != Some(self.id.as_str()) {
                            let mut c = cfg.clone();
                            c.insert("workspace".into(), json!(self.id));
                            let patched = self.emb("engines", None, "patchDeclaration", vec![json!("embedder"), json!(en), json!({ "config": c })]);
                            match patched.and_then(|_| self.emb("engines", None, "restart", vec![json!("embedder"), json!(en)])) {
                                Ok(_) => {}
                                Err(err) => self.log(&format!("[okcode] could not name workspace {} on embedder {en}: {}", self.id, err.message)),
                            }
                        }
                    }
                    if let Some(eng) = self.get_engine("embedder", &en) {
                        if eng.get("isRunning") != Some(&Value::Bool(true)) {
                            let _ = self.emb("engines", None, "engineStart", vec![json!("embedder"), json!(en)]);
                        }
                    }
                }
            }
        }
        // okdb reads a pipeline's durable doc status from its vector sub-env, which a process opens only
        // for envs it saw at boot or touched since.
        if !creates {
            let _ = self.emb("embeddings", None, "ensureTypeEnv", vec![json!(env_name), json!(FILES)]);
        }
        Ok(Attach::Done)
    }

    fn profile_for(&self, name: Option<&str>) -> Option<ProfileState> {
        let p = self.profiles.lock().ok()?;
        if p.is_empty() {
            return None;
        }
        match name {
            None => p.values().find(|p| p.error.is_none() && p.pending.is_none()).or_else(|| p.values().find(|p| p.error.is_none())).cloned(),
            Some(n) => p.get(n).cloned(),
        }
    }

    /// Per profile: name, model, pipeline, dims, and the indexer's own progress (live where this
    /// process runs it, durable otherwise).
    pub fn profiles(&self) -> Result<Vec<Value>> {
        self.retry_pending();
        let mut out = Vec::new();
        for p in self.snapshot_profiles() {
            let status = p.scoped.as_deref().map_or(Value::Null, |scoped| self.indexer_status(scoped));
            let nz = |s: &str| if s.is_empty() { Value::Null } else { json!(s) };
            out.push(json!({
                "name": p.name,
                "model": p.model,
                "type": nz(&p.parts.r#type),
                "endpoint": nz(&p.parts.endpoint),
                "pipeline": p.pipeline,
                "dims": p.dims,
                "identity": p.identity,
                "error": p.error,
                "pending": p.pending,
                "status": status,
            }));
        }
        Ok(out)
    }

    /// A pipeline's indexer progress: live where this process runs it, durable otherwise.
    fn indexer_status(&self, scoped: &str) -> Value {
        match self.api_call("indexer", scoped, "stats", vec![]) {
            Ok(Some(v)) => v,
            Ok(None) => match self.emb("embeddings", None, "durableStats", vec![json!(scoped)]) {
                Ok(v) => v,
                Err(e) if not_implemented(&e) => Value::Null,
                Err(e) => json!({ "error": e.message }),
            },
            Err(err) => json!({ "error": err.message }),
        }
    }

    /// How far the profile ask() would use has embedded the files it was handed:
    /// `{ done, pending }` while it is still behind, None once it has caught up (or can't say).
    pub fn building(&self, profile: Option<&str>) -> Option<Value> {
        let scoped = self.profile_for(profile)?.scoped?;
        let counts = self.indexer_status(&scoped).get("doc_counts").cloned()?;
        let n = |k: &str| counts.get(k).and_then(Value::as_u64).unwrap_or(0);
        let (done, pending) = (n("done"), n("pending"));
        (pending > 0).then(|| json!({ "done": done, "pending": pending }))
    }

    /// Wait for a profile's indexer to drain what it has been handed. For a test, a CLI run or a
    /// deliberate rebuild — never a read path.
    pub fn settle(&self, profile: Option<&str>) -> Result<Value> {
        let list: Vec<ProfileState> = match profile {
            Some(n) => self.profile_for(Some(n)).into_iter().collect(),
            None => self.snapshot_profiles(),
        };
        for p in list {
            if let Some(scoped) = &p.scoped {
                // an indexer that is not running here has nothing to flush
                self.api_call("indexer", scoped, "flush", vec![])?;
            }
        }
        Ok(Value::Null)
    }

    /// Wait until every profile's indexer has embedded everything written so far, however long that
    /// takes while it makes progress. Each wait is one okdb flush (`timeoutMs`); on its timeout the
    /// error's cursor/head tell whether the indexer advanced: it did → wait again; it did not → stop,
    /// with okdb's own reason (`waiting`: an embedder not running, a missing registration, …).
    /// Ok: per profile `{ name, done: true }`; Err: the stall, with `details` { profile, cursor, head, waiting }.
    /// `stall_ms`: how long without the cursor advancing counts as stalled (one embed request may
    /// outlast a single wait, so a single wait is not enough to say so).
    pub fn settle_all(&self, each_ms: u64, stall_ms: u64, progress: &dyn Fn(&str, u64, u64)) -> Result<Value> {
        let mut out = Vec::new();
        for p in self.snapshot_profiles() {
            let Some(scoped) = &p.scoped else { continue };
            let mut last: Option<u64> = None;
            let mut since = std::time::Instant::now();
            loop {
                match self.api_call("indexer", scoped, "flush", vec![json!({ "timeoutMs": each_ms })]) {
                    Ok(_) => {
                        out.push(json!({ "name": p.name, "done": true }));
                        break;
                    }
                    Err(e) if e.code.as_deref() == Some("INDEXER_FLUSH_TIMEOUT") => {
                        let d = e.extra.get("details").cloned().unwrap_or(Value::Null);
                        let cursor = d.get("cursor").and_then(Value::as_u64).unwrap_or(0);
                        let head = d.get("head").and_then(Value::as_u64).unwrap_or(0);
                        progress(&p.name, cursor, head);
                        if last.map_or(true, |l| cursor > l) {
                            since = std::time::Instant::now();
                        } else if since.elapsed().as_millis() as u64 >= stall_ms {
                            let why = d.get("waiting").filter(|w| !w.is_null()).map(|w| {
                                let r = w.get("reason").and_then(Value::as_str).unwrap_or("");
                                let m = w.get("error").and_then(Value::as_str).unwrap_or("");
                                if m.is_empty() { r.to_string() } else { format!("{r}: {m}") }
                            });
                            return Err(Error::code(
                                "OKCODE_EMBEDDING_STALLED",
                                format!(
                                    "embedding profile \"{}\" stopped making progress at {cursor} of {head}{}",
                                    p.name,
                                    why.map(|w| format!(" — {w}")).unwrap_or_default()
                                ),
                            )
                            .with("details", json!({ "profile": p.name, "cursor": cursor, "head": head, "waiting": d.get("waiting").cloned().unwrap_or(Value::Null) })));
                        }
                        last = Some(cursor);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(Value::Array(out))
    }

    /// Semantic search in one profile's pipeline. Returns FILE locations
    /// `[{ file, hash, score, chunkHash, start, end }]` with start/end as offsets into the file's text
    /// as it was when embedded (the chunk manifest's offsets, minus the path stamp). With `text`,
    /// each hit also carries the chunk's text.
    pub fn ask(&self, query: &Query, o: &AskOptions) -> Result<Value> {
        self.retry_pending();
        let p = match self.profile_for(o.profile.as_deref()) {
            Some(p) => p,
            None => {
                return Err(Error::code(
                    "OKCODE_NO_EMBEDDINGS",
                    match &o.profile {
                        None => "no embedding profile is configured for this workspace — ask() is unavailable".to_string(),
                        Some(n) => format!("no embedding profile named \"{n}\""),
                    },
                ))
            }
        };
        if let Some(e) = &p.error {
            return Err(Error::code("OKCODE_NO_EMBEDDINGS", format!("embedding profile \"{}\" is unavailable: {e}", p.name)));
        }
        if let Some(w) = &p.pending {
            // Not an error in the profile — the vectors are not there YET. Same code, so a caller's "no
            // semantic eye" fallback covers it; `pending` tells the two apart.
            return Err(Error::code("OKCODE_NO_EMBEDDINGS", format!("embedding profile \"{}\" is pending: {w}", p.name)).with("pending", Value::Bool(true)));
        }
        if let Some(v) = &query.vector {
            let dims = p.dims.as_ref().and_then(identity::dims_of);
            if Some(v.len() as u64) != dims {
                return Err(Error::code(
                    "OKCODE_DIMS_MISMATCH",
                    format!("embedding profile \"{}\" holds {}-dim vectors; the query vector has {}", p.name, p.dims.as_ref().map_or("null".into(), |d| js_string(Some(d))), v.len()),
                ));
            }
            if let Some(id) = query.identity.as_ref().filter(|i| !i.is_empty()) {
                if Some(id) != p.identity.as_ref() {
                    return Err(Error::code(
                        "OKCODE_IDENTITY_MISMATCH",
                        format!("embedding profile \"{}\" is {}; the query vector is from {id}", p.name, p.identity.clone().unwrap_or_else(|| "null".into())),
                    ));
                }
            }
        }
        let scoped = p.scoped.clone().unwrap_or_default();
        let q = match (&query.vector, &query.text) {
            (Some(v), _) => Value::Array(v.iter().map(|x| json!(*x as f64)).collect()),
            (None, t) => json!(t),
        };
        let raw = self.emb("embeddings", None, "search", vec![json!(scoped), q, json!({ "limit": o.limit.saturating_mul(3) })])?;
        // Best chunk per file.
        let mut best: IndexMap<String, (Option<String>, f64)> = IndexMap::new();
        for r in raw.as_array().cloned().unwrap_or_default() {
            let key = if truthy(r.get("key")) { js_string(r.get("key")) } else { String::new() };
            let mut it = key.split('\t');
            let file = it.next().unwrap_or("").to_string();
            let chunk_hash = it.next().filter(|h| !h.is_empty()).map(String::from);
            if file.is_empty() {
                continue;
            }
            let score = f64_of(r.get("score")).unwrap_or(f64::NAN);
            if let Some(prior) = best.get(&file) {
                if prior.1 >= score {
                    continue;
                }
            }
            best.insert(file, (chunk_hash, score));
        }
        let mut ranked: Vec<(String, Option<String>, f64)> = best.into_iter().map(|(f, (h, s))| (f, h, s)).collect();
        ranked.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        ranked.truncate(o.limit);
        let files: Vec<String> = ranked.iter().map(|r| r.0.clone()).collect();
        let rows: Vec<Option<Value>> = self
            .db
            .call_batch(false, files.iter().map(|f| self.env_req("get", vec![json!(FILES), json!(f)])).collect())?
            .into_iter()
            .map(|r| r.map(|v| Some(v).filter(|v| !v.is_null())))
            .collect::<Result<_>>()?;
        // Every describeChunk in ONE owner hop (rows the file left the graph for are skipped).
        let live: Vec<usize> = (0..ranked.len()).filter(|i| rows[*i].is_some()).collect();
        let calls: Vec<crate::db::BatchCall> = live
            .iter()
            .map(|&i| {
                let (file, chunk_hash, _) = &ranked[i];
                crate::db::BatchCall {
                    scope: "embeddings".into(),
                    env: None,
                    method: "describeChunk".into(),
                    args: vec![json!(scoped), json!(file), json!(chunk_hash), if o.text { rows[i].clone().unwrap() } else { Value::Null }],
                }
            })
            .collect();
        let metas: Vec<Option<Value>> = match self.db.call_batch(false, calls) {
            Ok(rs) => rs.into_iter().map(|r| r.ok().filter(|m| !m.is_null())).collect(),
            Err(_) => vec![None; live.len()],
        };
        let mut metas = metas.into_iter();
        let mut out = Vec::new();
        for ((file, chunk_hash, score), row) in ranked.into_iter().zip(rows) {
            let Some(row) = row else { continue }; // the file left the graph since it was embedded
            let meta = metas.next().flatten();
            // No chunk record: the vector is orphaned (the file was re-chunked since). Drop it.
            let Some(meta) = meta else { continue };
            let off = chunkmod::mark_length(&file) as f64;
            let rel_off = |k: &str| match meta.get(k).and_then(Value::as_f64) {
                Some(n) => json!((n - off).max(0.0)),
                None => Value::Null,
            };
            let mut hit = Map::new();
            hit.insert("file".into(), json!(file));
            hit.insert("hash".into(), row.get("hash").cloned().unwrap_or(Value::Null));
            hit.insert("score".into(), json!(score));
            hit.insert("chunkHash".into(), json!(chunk_hash));
            hit.insert("start".into(), rel_off("start"));
            hit.insert("end".into(), rel_off("end"));
            if o.text {
                if let Some(t) = meta.get("text").filter(|t| t.is_string()) {
                    hit.insert("text".into(), t.clone());
                }
            }
            out.push(Value::Object(hit));
        }
        Ok(Value::Array(out))
    }

    /// drop(): removeEnvironment(envName) — rows, full-text indexes, pipelines and their vectors.
    /// The store is unusable afterwards.
    pub fn drop_env(&self) -> Result<()> {
        self.builder.stop();
        self.drop_env_result().map(|_| ())
    }

    fn drop_env_result(&self) -> Result<Value> {
        let r = self.db.call("db", None, "removeEnvironment", vec![json!(self.env_name)])?;
        remove_links_lock(&self.db, &self.env_name);
        Ok(r)
    }
}

// ── JS dispatch (the binding's store wrapper calls these) ─────────────────

impl Store {
    /// Every store.js API method by name with JSON args → JSON result (load/saveFiles/… shapes as
    /// in JS: load → `{ files: [[rel, record]…], packages: [[name, pkg]…] }`, the JS layer rebuilds Maps;
    /// search/searchContent/contentCandidates → an array or null; vectors travel as number arrays).
    pub fn call(&self, method: &str, args: &[Value]) -> Result<Value> {
        let a = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let limit = |i: usize, default: usize| match a(i) {
            Value::Null => default,
            v => clamp_count(js_to_number(v)),
        };
        match method {
            "load" => {
                let (files, packages) = self.load_raw()?;
                let files: Vec<Value> = files.into_iter().map(|(rel, row)| json!([rel, row])).collect();
                let packages: Vec<Value> = packages.into_iter().map(|(k, p)| json!([k, p])).collect();
                Ok(json!({ "files": files, "packages": packages }))
            }
            "saveFiles" => {
                let saves: &[Value] = a(0).as_array().map(Vec::as_slice).unwrap_or(&[]);
                let removals: Vec<String> = a(1).as_array().map(|r| r.iter().map(|x| js_string(Some(x))).collect()).unwrap_or_default();
                let out = self.save_files_json(saves, &removals)?;
                Ok(json!({
                    "written": out.written,
                    "failed": out.failed.iter().map(|(rel, error)| json!({"rel": rel, "error": error})).collect::<Vec<_>>(),
                }))
            }
            "savePackages" => {
                self.save_packages(a(0).as_array().map(Vec::as_slice).unwrap_or(&[]))?;
                Ok(Value::Null)
            }
            "search" => {
                let mode = a(2).as_str().unwrap_or("and").to_string();
                Ok(self.search_opt(&js_string(Some(a(0))), limit(1, 20), &mode).map_or(Value::Null, Value::Array))
            }
            "searchContent" => {
                let mode = a(2).get("mode").and_then(Value::as_str).unwrap_or("and").to_string();
                Ok(self.search_content_opt(&js_string(Some(a(0))), limit(1, 10), &mode).map_or(Value::Null, Value::Array))
            }
            "contentCandidates" => Ok(self.content_candidates_ordered(a(0).as_str().unwrap_or(""))?.map_or(Value::Null, |s| json!(s))),
            "hasProfiles" => Ok(json!(self.has_profiles())),
            // the last streamed symbol scan (find on a store whose symbol table is not in memory): did okdb filter it by text,
            // how many rows did okdb send, can this okdb filter at all
            "symbolStream" => {
                let (filtered, rows) = *self.last_stream.lock().unwrap_or_else(|e| e.into_inner());
                Ok(json!({ "rangeMatch": self.range_match, "filtered": filtered, "rows": rows }))
            }
            "addProfile" => self.add_profile(a(0).clone()),
            "profiles" => Ok(Value::Array(self.profiles()?)),
            "settle" => self.settle(a(0).get("profile").and_then(Value::as_str).filter(|p| !p.is_empty())),
            "settleAll" => self.settle_all(
                a(0).get("eachMs").and_then(Value::as_u64).unwrap_or(60_000),
                a(0).get("stallMs").and_then(Value::as_u64).unwrap_or(300_000),
                &|_, _, _| {},
            ),
            "ask" => {
                let q = as_query(a(0))?;
                let o = a(1);
                let opts = AskOptions {
                    profile: o.get("profile").and_then(Value::as_str).map(String::from),
                    limit: match o.get("limit") {
                        Some(v) if !v.is_null() => clamp_count(js_to_number(v)),
                        _ => 8,
                    },
                    text: truthy(o.get("text")),
                };
                self.ask(&q, &opts)
            }
            "drop" => self.drop_env_result(),
            "setTextSource" => Ok(Value::Null), // NOT PORTED: a JS-supplied text source cannot be called from the owner thread without blocking on JS; the native workspace binds its own text cache
            other => Err(Error::msg(format!("store has no method {other}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_names() {
        assert_eq!(env_name_for("abc").unwrap(), "okcode_abc");
        let n = env_name_for("App").unwrap();
        assert!(n.starts_with("okcode_app_") && n.len() == "okcode_app_".len() + 8, "{n}");
        assert_ne!(env_name_for("a.b").unwrap(), env_name_for("a_b").unwrap());
        assert!(env_name_for("").is_err());
        assert!(env_name_for("!!!").unwrap().starts_with("okcode_ws_"));
    }

    #[test]
    fn terms_and_quotes() {
        assert_eq!(query_terms("Where is the budget_computed? a"), vec!["budget_computed"]);
        let q = quote_lines("foo bar\n  nothing\nbar baz foo\n", "foo bar", 3);
        assert_eq!(q.iter().map(|x| (x.line, x.n)).collect::<Vec<_>>(), vec![(1, 2), (3, 2)]);
        assert_eq!(q[0].text, "foo bar");
    }

    #[test]
    fn queries() {
        assert!(as_query(&json!(5)).is_err());
        assert_eq!(as_query(&json!("hi")).unwrap().text.as_deref(), Some("hi"));
        assert!(as_query(&json!({"vector": []})).is_err());
        assert!(as_query(&json!({"text": "  "})).is_err());
        assert_eq!(as_query(&json!({"vector": [1, 2]})).unwrap().vector.unwrap(), vec![1.0, 2.0]);
        assert_eq!(as_query(&json!({"text": "x", "vector": 3})).unwrap_err().code.as_deref(), Some("OKCODE_BAD_QUERY"));
    }

    #[test]
    fn indexed() {
        assert_eq!(indexed_text(Some(&json!(12))), "12");
        assert_eq!(indexed_text(None), "");
        assert_eq!(indexed_text(Some(&json!({"$re": "a+", "flags": "g"}))), "/a+/g");
        assert_eq!(sym_key("a.js", "f", "3"), "a.js::f::3");
    }
}

#[cfg(test)]
mod owner_read_tests {
    use super::*;
    use okcode_analysis::access::fn_access::fn_access;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn ask_until(mut f: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// The error reaches okdb only after its record is committed; a record that blocks or fails leaves it pending.
    #[test]
    fn unreadable_is_published_after_its_record() {
        let good = b"text".to_vec();
        let h = crate::workspace::state::sha1_upper(&good);
        let g = good.clone();
        // `gone` is not returned, `other` has other bytes than recorded
        let acc: Arc<dyn Access> = Arc::new(fn_access(Box::new(|_| Ok(vec![])), Box::new(move |p| Ok(p.iter().filter(|p| *p != "gone").map(|p| (p.clone(), g.clone())).collect())), None));
        let items = || vec![("gone".to_string(), h.clone()), ("other".to_string(), "0".repeat(40))];
        let (tx, rx) = mpsc::channel::<bool>();
        let (rx, calls) = (Mutex::new(rx), Arc::new(Mutex::new(Vec::new())));
        let c = calls.clone();
        let record: Record = Arc::new(move |i| {
            c.lock().unwrap().push(i.to_vec());
            rx.lock().unwrap().recv().unwrap()
        });
        let pending = |v: &[Got]| v.iter().all(|g| *g == Got::Pending);
        assert!(pending(&owner_read(&acc, "s", &record, items())));
        assert!(ask_until(|| calls.lock().unwrap().len() == 1), "the record is asked for");
        // committing: the owner is answered at once, and pending (no lock is held, nothing published)
        for _ in 0..20 {
            let t = Instant::now();
            assert!(pending(&owner_read(&acc, "s", &record, items())));
            assert!(t.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
        tx.send(false).unwrap(); // the commit failed: still pending, asked again after the pause
        assert!(ask_until(|| {
            assert!(pending(&owner_read(&acc, "s", &record, items())));
            calls.lock().unwrap().len() == 2
        }));
        tx.send(true).unwrap();
        let mut got = vec![];
        assert!(ask_until(|| {
            got = owner_read(&acc, "s", &record, items());
            !pending(&got)
        }));
        assert_eq!(got, vec![Got::Unreadable(None), Got::Unreadable(Some(good.clone()))]);
        // another store over the same facade has its own answer, and its own record
        assert!(pending(&owner_read(&acc, "t", &record, items())));
        assert!(ask_until(|| calls.lock().unwrap().len() == 3));
        // purged while committing (stop, close): the answer is dropped
        purge_reads(&acc);
        tx.send(true).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(READS.lock().unwrap().as_ref().unwrap().keys().all(|k| !k.contains("\0t\0")));
        // a readable file needs no record
        let ok = || vec![("fine".to_string(), h.clone())];
        let mut got = vec![];
        assert!(ask_until(|| {
            got = owner_read(&acc, "s", &record, ok());
            !pending(&got)
        }));
        assert_eq!((got, calls.lock().unwrap().len()), (vec![Got::Text(good)], 3));
    }
}

/// `stage_record` (rows written straight from the record) against `stage(to_json).encoded()` (the Value path, still
/// live for `save_files_json` and the fallbacks): the same bytes for edge records and seeded random ones.
#[cfg(test)]
mod stage_record_tests {
    use super::*;

    fn store() -> Option<(Store, std::path::PathBuf)> {
        let dir = std::env::temp_dir().join(format!("okcode-stagerec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = match DbHost::new(&dir.join("db"), crate::db::DbOptions { raw: json!({ "auth": { "open": true }, "log": { "console": "off" } }) }) {
            Ok(db) => db,
            Err(e) => {
                eprintln!("\n*** SKIPPED stage_record_tests: no okdb ({e:?}) ***\n");
                return None;
            }
        };
        db.open().unwrap();
        let access: Arc<dyn Access> = Arc::new(okcode_analysis::access::local_fs::LocalFs::new(&dir).unwrap());
        let st = Store::open(db, access, StoreOptions { id: "default".into(), profiles: vec![], fts: FtsMode::Symbols, log: None, defer_content: true, trigram: TriPolicy::default() }).unwrap();
        Some((st, dir))
    }

    fn same(st: &Store, f: &FileRecord, what: &str) {
        let _ = st.assign_ids(std::slice::from_ref(&f.rel));
        let t = st.stage_record(f);
        let v = st.stage(f.to_json(false)).encoded();
        assert_eq!((t.n_puts, t.indexed, &t.hash, &t.warnings, &t.bad, t.logged), (v.n_puts, v.indexed, &v.hash, &v.warnings, &v.bad, v.logged), "{what}");
        if t.puts != v.puts {
            let at = t.puts.iter().zip(&v.puts).position(|(a, b)| a != b).unwrap_or(t.puts.len().min(v.puts.len()));
            panic!("{what}: puts differ at byte {at} of {} / {}", t.puts.len(), v.puts.len());
        }
    }

    const ODD: &[&str] = &["null", "\"\"", "\"x\"", "0", "5", "-1", "1.5", "4294967295", "4294967296", "true", "false", "[1]", "{\"a\":1}"];

    fn base_sym(i: usize) -> Value {
        json!({ "name": format!("s{i}"), "kind": "function", "path": format!("C.s{i}"), "parent": "C", "lineStart": i + 1, "lineEnd": i + 2,
                "start": 3 * i, "end": 3 * i + 2, "signature": "def s()", "doc": "d", "exported": true })
    }

    fn rec(rel: &str, v: Value) -> FileRecord {
        FileRecord::from_value(rel, v)
    }

    #[test]
    fn stage_record_is_the_value_path() {
        let Some((st, dir)) = store() else { return };
        let base = json!({ "lang": "python", "lines": 10, "size": 120, "mtime": 1796160308.606981, "hash": "ABC", "parsed": true, "indexed": true,
            "reason": "", "analyzerVersion": "py-3", "imports": [{"from": "x", "line": 1}], "exports": [],
            "references": [{"kind": "call", "name": "f", "line": 2}, {"kind": "bind", "name": "x", "line": 3, "of": "=new:C"}, {"kind": "extends", "name": "B", "line": 4, "of": "A", "recv": "m"}],
            "symbols": [base_sym(0), base_sym(1)] });
        let mut n = 0;
        let mut check = |f: &FileRecord, what: &str| {
            same(&st, f, what);
            n += 1;
        };
        check(&rec("a.py", base.clone()), "base");
        // every symbol field absent, null, empty, mistyped, at the u32 edges
        for k in ["name", "kind", "path", "parent", "signature", "doc", "lineStart", "lineEnd", "start", "end", "exported", "file", "extra"] {
            let mut v = base.clone();
            v["symbols"][0].as_object_mut().unwrap().remove(k);
            check(&rec("a.py", v), &format!("symbol without {k}"));
            for o in ODD {
                let mut v = base.clone();
                v["symbols"][0][k] = serde_json::from_str(o).unwrap();
                check(&rec("a.py", v), &format!("symbol {k} = {o}"));
            }
        }
        // references of every shape
        for r in [
            "null", "{}", "\"x\"", "7", "[]", "[1,\"x\",null,[1],{}]", r#"[{"kind":"call","kind":"bind","name":"a","name":"b","line":1,"line":2.5,"of":"=x"}]"#,
            r#"[{"kind":"call"},{"kind":"bind"},{"kind":"extends"},{"kind":"other","name":"z","line":1},{"name":"nokind","line":1},{"kind":7,"name":"n"}]"#,
            r#"[{"kind":"call","name":1,"line":"2","recv":null},{"kind":"bind","name":{"a":[1]},"line":18446744073709551615,"of":1e300},{"kind":"extends","name":"B","line":-3,"of":[],"recv":false}]"#,
            r#"[{"kind":"call","name":"é😀","line":0,"recv":"$x","of":"ignored","zz":1}]"#,
        ] {
            let mut v = base.clone();
            v["references"] = serde_json::from_str(r).unwrap();
            check(&rec("a.py", v), &format!("references {r}"));
        }
        let mut v = base.clone();
        v.as_object_mut().unwrap().remove("references");
        check(&rec("a.py", v), "no references");
        // syntaxErrors
        for e in ["[]", "[3,4]", "{\"a\":1}", "\"x\"", "null", "[[1,{\"b\":2}]]"] {
            let mut v = base.clone();
            v["syntaxErrors"] = serde_json::from_str(e).unwrap();
            check(&rec("a.py", v), &format!("syntaxErrors {e}"));
        }
        // the record's own fields
        let mut f = rec("a.py", base.clone());
        f.deps_pending = true;
        check(&f, "deps pending");
        for m in [None, Some(f64::NAN), Some(5.0), Some(-0.0), Some(1.5), Some(f64::INFINITY)] {
            let mut f = rec("a.py", base.clone());
            f.mtime = m;
            check(&f, &format!("mtime {m:?}"));
        }
        for h in [None, Some(String::new()), Some("X".repeat(70_000))] {
            let mut f = rec("a.py", base.clone());
            f.hash = h;
            check(&f, "hash");
        }
        for (size, lines) in [(0u64, 0u64), (15, 16), (1 << 53, (1 << 53) + 1), (u64::MAX, u64::MAX), (i64::MAX as u64 + 1, 3)] {
            let mut f = rec("a.py", base.clone());
            f.size = size;
            f.lines = lines;
            check(&f, &format!("size {size} lines {lines}"));
        }
        for (r, a) in [(None, None), (Some(String::new()), Some(String::new())), (Some("why".to_string()), Some("v".to_string()))] {
            let mut f = rec("a.py", base.clone());
            f.reason = r;
            f.analyzer_version = a;
            f.parsed = false;
            f.indexed = false;
            f.lossless = false;
            check(&f, "reason / flags");
        }
        check(&rec("dir/é 😀\u{2028}.py", base.clone()), "non-ASCII rel");
        // extra holding what only the Value path handles, or a typed field (to_json lets it override)
        for x in [
            r#"{"hash":"OTHER","references":[]}"#, r#"{"size":3}"#, r#"{"symbols":[{"name":"q"}]}"#, r#"{"lossless":false}"#, r#"{"rel":"b"}"#,
            r#"{"__unencodable":"cycle","__logged":true}"#, r#"{"__unencodable":"cycle"}"#, r#"{"__logged":true,"references":[{"kind":"call","name":"f","line":1}]}"#,
            r#"[1]"#, r#"{"references":[1]"#, r#"{"references":[{"kind":"call","name":"f","line":1e999}]}"#, r#"{"references":[{"kind":"call","name":"\uD800","line":1}]}"#,
        ] {
            let mut f = rec("a.py", base.clone());
            f.extra = crate::record::Json::from_text(x.to_string());
            check(&f, &format!("extra {x}"));
        }
        // nesting around serde_json's limit, in a field of its own and inside a reference
        for d in [126usize, 127, 128, 129, 130] {
            let deep = format!("{}{}", "[".repeat(d), "]".repeat(d));
            for x in [format!(r#"{{"references":[{{"kind":"call","name":"f","line":1}}],"deep":{deep}}}"#), format!(r#"{{"references":[{{"kind":"call","name":{deep},"line":1}}]}}"#)] {
                let mut f = rec("a.py", base.clone());
                f.extra = crate::record::Json::from_text(x);
                check(&f, &format!("nesting {d}"));
            }
        }
        // sizes: >15 and >65,535 symbols and references, strings over 64 KiB, lines at u32::MAX
        for count in [15usize, 16, 65_536] {
            let mut v = base.clone();
            v["symbols"] = Value::Array((0..count).map(base_sym).collect());
            v["references"] = Value::Array((0..count).map(|i| json!({ "kind": "call", "name": format!("f{i}"), "line": i })).collect());
            check(&rec("big.py", v), &format!("{count} symbols and references"));
        }
        let long = "é".repeat(40_000);
        let mut v = base.clone();
        v["symbols"][0]["doc"] = json!(long);
        v["symbols"][0]["signature"] = json!(long);
        v["symbols"][1]["name"] = json!(long);
        v["symbols"][1]["lineStart"] = json!(u32::MAX);
        v["symbols"][1]["lineEnd"] = json!(u32::MAX);
        v["symbols"][1]["end"] = json!(u32::MAX);
        v["references"][0]["name"] = json!(long);
        v["syntaxErrors"] = json!([long]);
        check(&rec("long.py", v), "strings over 64 KiB, u32::MAX lines");
        // seeded random records
        let mut seed = 0x9E3779B97F4A7C15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for i in 0..3000 {
            let mut v = base.clone();
            let syms: Vec<Value> = (0..rnd(5))
                .map(|j| {
                    let mut s = base_sym(j as usize);
                    for k in ["name", "kind", "path", "parent", "signature", "doc", "lineStart", "lineEnd", "start", "end", "exported"] {
                        match rnd(6) {
                            0 => {
                                s.as_object_mut().unwrap().remove(k);
                            }
                            1 => s[k] = serde_json::from_str(ODD[rnd(ODD.len() as u64) as usize]).unwrap(),
                            _ => {}
                        }
                    }
                    s
                })
                .collect();
            v["symbols"] = Value::Array(syms);
            let refs: Vec<Value> = (0..rnd(6))
                .map(|j| {
                    let kind = ["call", "bind", "extends", "other"][rnd(4) as usize];
                    let mut r = json!({ "kind": kind, "name": format!("n{j}"), "line": j, "recv": "r", "of": "=o" });
                    for k in ["kind", "name", "line", "recv", "of"] {
                        match rnd(5) {
                            0 => {
                                r.as_object_mut().unwrap().remove(k);
                            }
                            1 => r[k] = serde_json::from_str(ODD[rnd(ODD.len() as u64) as usize]).unwrap(),
                            _ => {}
                        }
                    }
                    if rnd(10) == 0 { json!(j) } else { r }
                })
                .collect();
            match rnd(8) {
                0 => {
                    v.as_object_mut().unwrap().remove("references");
                }
                1 => v["references"] = serde_json::from_str(ODD[rnd(ODD.len() as u64) as usize]).unwrap(),
                _ => v["references"] = Value::Array(refs),
            }
            if rnd(3) == 0 {
                v["syntaxErrors"] = if rnd(2) == 0 { json!([i]) } else { serde_json::from_str(ODD[rnd(ODD.len() as u64) as usize]).unwrap() };
            }
            let mut f = rec(&format!("r{}.py", i % 50), v);
            f.deps_pending = rnd(4) == 0;
            f.mtime = [None, Some(f64::NAN), Some(7.0), Some(2.25)][rnd(4) as usize];
            f.hash = [None, Some(String::new()), Some("H".into())][rnd(3) as usize].clone();
            check(&f, &format!("random {i}"));
        }
        drop(check);
        assert!(n > 3200, "{n} records");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
