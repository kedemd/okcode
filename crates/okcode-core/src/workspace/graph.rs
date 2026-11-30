//! ask / refs / importers / mentions / packages.
//!
//! cappedList, the edge index (okcode-edges `EdgeIndex`, keyed by `generation`), mentionsOf; api
//! packages, package, ask, mentions, refs, importers. Package surfaces: okcode-edges `packages`
//! (scan_packages/read_packages, with okcode_analysis::extract for exports).
use super::lookup::{owner_of, FindOpts};
use super::Workspace;
use crate::error::{Error, Result};
use crate::record::JsObj;
use crate::store::{as_query, AskOptions};
use okcode_analysis::access::Access as FsAccess;
use okcode_analysis::edges::edges::{EdgeIndex, FileRow, Import, Name, Symbol};
use okcode_analysis::edges::packages::{read_packages, scan_packages, Access as EdgeFs, Package};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

/// Bridges the okcode Access facade to the edges crate's read-only Access trait. A failed read
/// answers "nothing there", same as a missing file.
#[derive(Clone)]
pub struct EdgeAccess(pub Arc<dyn FsAccess>);

impl EdgeFs for EdgeAccess {
    fn read(&self, paths: &[String]) -> HashMap<String, Vec<u8>> {
        self.0.read(paths).map(|v| v.into_iter().collect()).unwrap_or_default()
    }
}

/// The edge index and the generation it was built for, behind its own mutex.
#[derive(Default)]
pub struct GraphState {
    edges: Mutex<Option<EdgeCache>>,
}

/// The built edge index, the rows it was built from and each file's hash then: the next build
/// re-resolves only the files whose hash moved (`EdgeIndex::update`).
#[derive(Clone)]
struct EdgeCache {
    idx: std::sync::Arc<EdgeIndex<EdgeAccess>>,
    gen: u64,
    rows: std::sync::Arc<Vec<FileRow>>,
    hashes: std::sync::Arc<HashMap<String, Option<String>>>,
}


fn js_ws(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// JS `Number(x)` over a JSON value (NaN for anything not number-like).
fn js_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => *b as u8 as f64,
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => {
            let t = s.trim_matches(js_ws);
            if t.is_empty() { 0.0 } else { t.parse::<f64>().unwrap_or(f64::NAN) }
        }
        _ => f64::NAN,
    }
}

/// `Number(x) > 0 ? Math.floor(Number(x)) : fallback`, never failing.
fn lenient(v: &Value, fallback: usize) -> usize {
    let n = js_number(v);
    if n > 0.0 {
        n.floor().min((usize::MAX / 4) as f64) as usize
    } else {
        fallback
    }
}

fn de_lim5<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<usize, D::Error> {
    Ok(lenient(&Value::deserialize(d)?, 5))
}
fn de_lim12<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<usize, D::Error> {
    // JS ask: plain destructuring default (missing only); the caller's number passes through.
    let n = js_number(&Value::deserialize(d)?);
    Ok(if n.is_nan() || n <= 0.0 { 0 } else { n.floor().min((usize::MAX / 4) as f64) as usize })
}
fn de_lim40<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<usize, D::Error> {
    Ok(lenient(&Value::deserialize(d)?, 40))
}
fn de_off<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<usize, D::Error> {
    Ok(lenient(&Value::deserialize(d)?, 0))
}
fn de_bool<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    Ok(truthy(&Value::deserialize(d)?))
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PackagesOpts {
    #[serde(deserialize_with = "de_bool")]
    pub refresh: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AskOpts {
    #[serde(deserialize_with = "de_lim12")]
    pub limit: usize,
    pub profile: Option<String>,
    pub path: Option<Value>,
}
impl Default for AskOpts {
    fn default() -> Self {
        AskOpts { limit: 12, profile: None, path: None }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MentionsOpts {
    #[serde(deserialize_with = "de_lim5")]
    pub limit: usize,
    #[serde(deserialize_with = "de_off")]
    pub offset: usize,
}
impl Default for MentionsOpts {
    fn default() -> Self {
        MentionsOpts { limit: 5, offset: 0 }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RefsOpts {
    #[serde(deserialize_with = "de_lim40")]
    pub limit: usize,
    #[serde(deserialize_with = "de_off")]
    pub offset: usize,
    #[serde(deserialize_with = "de_bool")]
    pub include_self: bool,
    /// match `q` inside longer identifiers too (`URI` in `toURI`); default: whole identifiers only
    #[serde(deserialize_with = "de_bool")]
    pub substring: bool,
}
impl Default for RefsOpts {
    fn default() -> Self {
        RefsOpts { limit: 40, offset: 0, include_self: false, substring: false }
    }
}

fn ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// Whether `line` holds `q` — as a whole identifier unless `substring`.
fn line_has(line: &str, q: &str, substring: bool) -> bool {
    if substring || q.is_empty() {
        return line.contains(q);
    }
    let b = line.as_bytes();
    let qb = q.as_bytes();
    let (q_head, q_tail) = (ident_char(qb[0]), ident_char(qb[qb.len() - 1]));
    let mut from = 0;
    while let Some(i) = line[from..].find(q) {
        let a = from + i;
        let z = a + q.len();
        let left_ok = !q_head || a == 0 || !ident_char(b[a - 1]);
        let right_ok = !q_tail || z == b.len() || !ident_char(b[z]);
        if left_ok && right_ok {
            return true;
        }
        from = a + 1;
        while from < line.len() && !line.is_char_boundary(from) {
            from += 1;
        }
    }
    false
}

fn owner_in(syms: &[crate::record::Sym], line: i64) -> Option<&crate::record::Sym> {
    let mut best: Option<&crate::record::Sym> = None;
    for s in syms {
        let (Some(a), Some(b)) = (s.line_start(), s.line_end()) else { continue };
        let (a, b) = (a as i64, b as i64);
        if line < a || line > b {
            continue;
        }
        let better = match best {
            None => true,
            Some(c) => b - a < c.line_end().unwrap_or(0.0) as i64 - c.line_start().unwrap_or(0.0) as i64,
        };
        if better {
            best = Some(s);
        }
    }
    best
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ImportersOpts {
    #[serde(deserialize_with = "de_lim40")]
    pub limit: usize,
    #[serde(deserialize_with = "de_off")]
    pub offset: usize,
}
impl Default for ImportersOpts {
    fn default() -> Self {
        ImportersOpts { limit: 40, offset: 0 }
    }
}

/// A JS array carrying extra properties (`total`, `offset`, `truncated`, `next`, …) cannot be JSON.
/// It travels as `{"$arr": [...], "$props": {...}}` and the JS layer rebuilds the array.
pub fn with_props(items: Vec<Value>, props: Value) -> Value {
    json!({ "$arr": items, "$props": props })
}

/// The items of an array result, whether plain or in the `with_props` envelope.
pub fn list_items(v: &Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a.clone(),
        Value::Object(o) => o.get("$arr").and_then(Value::as_array).cloned().unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// JS `s.slice(0, n)` on UTF-16 units, without splitting a char.
fn slice_utf16(s: &str, n: usize) -> String {
    let mut units = 0;
    s.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= n
        })
        .collect()
}

/// cappedList(items, { cap, moreHint }) → `{ shown, total, rest, more }`
pub fn capped_list(items: &[Value], cap: usize, more_hint: Option<&str>) -> Value {
    let shown: Vec<Value> = items.iter().take(cap).cloned().collect();
    let rest = items.len() - shown.len();
    let more = if rest > 0 {
        let hint = match more_hint {
            Some(h) if !h.is_empty() => format!("; {h}"),
            _ => String::new(),
        };
        format!(" (showing {} of {}{hint})", shown.len(), items.len())
    } else {
        String::new()
    };
    json!({ "shown": shown, "total": items.len(), "rest": rest, "more": more })
}

fn not_indexed(ws: &Workspace, what: &str) -> Error {
    Error::code(
        "OKCODE_NOT_INDEXED",
        format!("workspace \"{}\" is not indexed — {what} needs an index; grep it, outline a file, or read by path, range or heading", ws.id),
    )
}

fn str_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(String::from)
}

fn truthy_str(v: Option<&Value>) -> Option<String> {
    str_of(v).filter(|s| !s.is_empty())
}

fn name_of(v: &Value) -> Name {
    Name { local: str_of(v.get("local")), imported: str_of(v.get("imported")) }
}

fn names_of(v: Option<&Value>) -> Option<Vec<Name>> {
    v.and_then(Value::as_array).map(|a| a.iter().map(name_of).collect())
}

fn names_json(n: &Option<Vec<Name>>) -> Option<Value> {
    n.as_ref().map(|l| Value::Array(l.iter().map(|n| json!({ "local": n.local, "imported": n.imported })).collect()))
}

/// The edges crate's input row for a record.
pub(crate) fn file_row(f: &crate::record::FileRecord) -> FileRow {
    FileRow {
        rel: f.rel.clone(),
        lang: Some(f.lang.clone()),
        imports: f
            .imports
            .list()
            .iter()
            .map(|i| Import {
                from: str_of(i.get("from")),
                line: i.get("line").and_then(|l| l.as_i64().or_else(|| l.as_f64().map(|x| x as i64))),
                kind: truthy_str(i.get("kind")),
                reexport: i.get("reexport").map(truthy).unwrap_or(false),
                names: names_of(i.get("names")),
            })
            .collect(),
        symbols: f
            .symbols
            .iter()
            .filter(|s| okcode_analysis::edges::edges::symbol_feeds_edges(s.kind().unwrap_or("")))
            .map(|s| Symbol {
                kind: s.kind().unwrap_or_default().to_string(),
                name: s.name().unwrap_or_default().to_string(),
                parent: s.parent().filter(|p| !p.is_empty()).map(String::from),
            })
            .collect(),
    }
}

/// The forward edges a label reads: the whole edge index, or the link-table rows of the files at hand.
pub(crate) trait ImportsOf {
    fn imports_of(&self, rel: &str) -> &[okcode_analysis::edges::edges::Edge];
}
impl ImportsOf for EdgeIndex<EdgeAccess> {
    fn imports_of(&self, rel: &str) -> &[okcode_analysis::edges::edges::Edge] {
        EdgeIndex::imports_of(self, rel)
    }
}
impl ImportsOf for HashMap<String, Vec<okcode_analysis::edges::edges::Edge>> {
    fn imports_of(&self, rel: &str) -> &[okcode_analysis::edges::edges::Edge] {
        self.get(rel).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// `file_row` for an `EdgeResolver`'s context: imports only where module trees need them (Rust).
pub(crate) fn file_row_lite(f: &crate::record::FileRecord) -> FileRow {
    let mut r = file_row(f);
    if f.lang != "rust" {
        r.imports = Vec::new();
    }
    r
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// The 1-based line of the first case-insensitive occurrence of `needle` (already lowercase) in
/// `hay`. ASCII text is searched in place; anything else is lowercased first (as JS would).
fn first_line_ci(hay: &str, needle: &str) -> Option<usize> {
    let at = if hay.is_ascii() && needle.is_ascii() {
        let (h, n) = (hay.as_bytes(), needle.as_bytes());
        if n.is_empty() || n.len() > h.len() {
            return None;
        }
        let first = n[0];
        (0..=h.len() - n.len()).find(|&i| h[i].to_ascii_lowercase() == first && h[i..i + n.len()].eq_ignore_ascii_case(n))?
    } else {
        let lower = hay.to_lowercase();
        let at = lower.find(needle)?;
        return Some(lower[..at].matches('\n').count() + 1);
    };
    Some(hay[..at].matches('\n').count() + 1)
}

/// `extract(path, text).exports || []` — what packages.js needs from the analyser.
fn extract_exports(path: &str, text: &str) -> Vec<String> {
    crate::host_analysis::extract(path, Some(text))
        .get("exports")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

fn package_json(p: &Package) -> Value {
    let mut m = Map::new();
    m.insert("name".into(), json!(p.name));
    m.insert("version".into(), json!(p.version));
    m.insert("description".into(), json!(p.description));
    m.insert("main".into(), json!(p.main));
    m.insert("module".into(), json!(p.module));
    m.insert("types".into(), json!(p.types));
    m.insert("exportKeys".into(), json!(p.export_keys));
    m.insert("bin".into(), json!(p.bin));
    m.insert("source".into(), json!(p.source));
    m.insert("surface".into(), json!(p.surface));
    m.insert("surfaceFrom".into(), json!(p.surface_from));
    m.insert("members".into(), json!(p.members));
    if let Some(f) = &p.surface_file {
        m.insert("surfaceFile".into(), json!(f));
    }
    if p.surface_truncated {
        m.insert("surfaceTruncated".into(), json!(true));
    }
    if p.members_truncated {
        m.insert("membersTruncated".into(), json!(true));
    }
    Value::Object(m)
}

/// Positive integer option the way JS reads it: `Number(x) > 0 ? floor : fallback`.
fn pos(n: usize, fallback: usize) -> usize {
    if n > 0 {
        n
    } else {
        fallback
    }
}

/// JS `String(v)` over a JSON value.
fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() && f.abs() >= 1e21 => {
                let t = format!("{:e}", f);
                let (m, e) = t.split_once('e').unwrap_or((&t, "0"));
                let e: i32 = e.parse().unwrap_or(0);
                format!("{m}e{}{}", if e < 0 { "-" } else { "+" }, e.abs())
            }
            Some(f) if n.is_f64() && f.fract() == 0.0 && f.abs() < 1e21 => format!("{}", f as i128),
            _ => n.to_string(),
        },
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { js_string(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

fn paging(total: usize, off: usize, shown: usize) -> (bool, Value) {
    let truncated = off + shown < total;
    (truncated, if truncated { json!(off + shown) } else { Value::Null })
}

impl Workspace {
    /// Run `f` with the edge index current for the present generation. The index is built from a
    /// row snapshot with NO lock held (ensure() reads config files through the JS-backed access
    /// bridge); the edges mutex is only taken briefly to read or install the finished index.
    /// Two racing callers may both build; the newest generation wins.
    pub(crate) fn with_edges<R>(&self, f: impl FnOnce(&EdgeIndex<EdgeAccess>) -> R) -> R {
        // The rows read symbols (types, packages, components): never build from unloaded records.
        let _ = self.ensure_symbols();
        let _ = self.ensure_all_deps();
        let gen = self.read_ix().generation;
        let prior = self.graph.edges.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(c) = prior.as_ref().filter(|c| c.gen == gen) {
            return f(&c.idx);
        }
        // Which files moved since the cached build (by hash); only their rows are rebuilt, and the
        // index re-resolves only them when that is provably equivalent to a full build.
        let (rows, hashes, changed, gen) = {
            let ix = self.read_ix();
            let hashes: HashMap<String, Option<String>> = ix.files.values().map(|f| (f.rel.clone(), f.hash.clone())).collect();
            let reuse = prior.as_ref().filter(|c| c.rows.len() == ix.files.len() && ix.files.keys().zip(c.rows.iter()).all(|(k, r)| *k == r.rel));
            match reuse {
                Some(c) => {
                    let mut rows: Vec<FileRow> = Vec::with_capacity(ix.files.len());
                    let mut changed: Vec<String> = Vec::new();
                    for (f, old) in ix.files.values().zip(c.rows.iter()) {
                        if c.hashes.get(&f.rel) == Some(&f.hash) && f.hash.is_some() {
                            rows.push(old.clone());
                        } else {
                            changed.push(f.rel.clone());
                            rows.push(file_row(f));
                        }
                    }
                    (rows, hashes, Some(changed), ix.generation)
                }
                None => (ix.files.values().map(file_row).collect::<Vec<_>>(), hashes, None, ix.generation),
            }
        };
        let idx = match (prior.as_ref(), changed) {
            (Some(c), Some(changed)) => {
                let mut next = (*c.idx).clone();
                next.update(&rows, &changed, gen as i64);
                next
            }
            _ => {
                let mut fresh = EdgeIndex::new(EdgeAccess(self.access.clone()));
                fresh.ensure(&rows, gen as i64);
                fresh
            }
        };
        let cache = EdgeCache { idx: std::sync::Arc::new(idx), gen, rows: std::sync::Arc::new(rows), hashes: std::sync::Arc::new(hashes) };
        {
            let mut slot = self.graph.edges.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(&*slot, Some(c) if c.gen > gen) {
                *slot = Some(cache.clone());
            }
        }
        f(&cache.idx)
    }

    /// `rels` narrowed to those the facade says may contain `text` (a superset), or all of them when it
    /// cannot answer. Keeps the order of `rels`.
    /// (the rels, whether the facade narrowed them).
    fn prefilter(&self, rels: Vec<String>, text: &str, ignore_case: bool) -> (Vec<String>, bool) {
        if rels.is_empty() || text.is_empty() {
            return (rels, false);
        }
        match self.access.files_containing(&rels, text, ignore_case) {
            Ok(Some(hit)) => (rels.into_iter().filter(|r| hit.contains(r)).collect(), true),
            _ => (rels, false),
        }
    }

    /// mentionsOf(text) → `[{ rel, line }]`, one hit per file (the first occurrence).
    pub fn mentions_of(&self, text: &str) -> Result<Value> {
        Ok(Value::Array(self.mention_hits(text)?.into_iter().map(|(rel, line)| json!({ "rel": rel, "line": line })).collect()))
    }

    fn mention_hits(&self, text: &str) -> Result<Vec<(String, usize)>> {
        let needle = text.to_lowercase();
        if needle.encode_utf16().count() < 2 {
            return Ok(Vec::new());
        }
        // Withheld files stay withheld: an address is a lead even without the bytes.
        let candidates: Vec<String> =
            self.read_ix().files.values().filter(|f| f.indexed && !okcode_analysis::is_secret(&f.rel)).map(|f| f.rel.clone()).collect();
        // A facade that can search on its own side narrows the candidates first (a superset).
        let (candidates, narrowed) = self.prefilter(candidates, &needle, true);
        let mut out = Vec::new();
        // The prefilter read the files as they are NOW: verify the narrowed set so the scan sees that
        // same text, not a stale cached copy.
        self.each_text(&candidates, narrowed, &mut |f, content| {
            if let Some(line) = first_line_ci(content, &needle) {
                out.push((f.rel.clone(), line));
            }
            true
        })?;
        Ok(out)
    }

    /// WHY a target did not resolve, in the caller's own terms (explainTarget).
    fn graph_explain_target(&self, target: &str) -> Result<String> {
        let cut = target.rfind([':', '#']);
        if let Some(cut) = cut.filter(|c| target[..*c].chars().count() > 1) {
            let head = &target[..cut];
            let tail = &target[cut + 1..];
            if let Some(rel) = self.file_of(head) {
                let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
                let range_tail = match tail.split_once('-') {
                    Some((a, b)) => digits(a) && digits(b),
                    None => digits(tail),
                };
                return Ok(if range_tail {
                    format!("{rel} IS indexed — \"{target}\" failed on the separator, not the file; address a line range as \"{rel}:{tail}\"")
                } else {
                    format!("{rel} IS indexed, but has no symbol \"{tail}\" — address a line range as \"{rel}:<from>-<to>\", or read {rel} to find the symbol's real name")
                });
            }
        }
        let r = self.resolve(target)?;
        if let Some(reason) = r.get("reason").and_then(Value::as_str) {
            if !reason.is_empty() && r.get("noSuchFile").map(truthy).unwrap_or(false) {
                return Ok(reason.to_string());
            }
            if !reason.is_empty() {
                return Ok(format!("no indexed file matching \"{target}\" — {reason}"));
            }
        }
        Ok(format!("no indexed file matching \"{target}\""))
    }

    fn changed(&self, rels: &[String]) -> Result<bool> {
        Ok(self.result_set_check(rels)?.get("changed").map(truthy).unwrap_or(false))
    }

    // ── api ─────────────────────────────────────────────────────────────

    /// What this project depends on, and what each exposes. Read lazily, kept until `refresh`.
    pub fn packages(&self, o: PackagesOpts) -> Result<Value> {
        if !o.refresh {
            let ix = self.read_ix();
            if !ix.packages.is_empty() {
                return Ok(Value::Array(ix.packages.values().cloned().collect()));
            }
        }
        let scan = scan_packages(&EdgeAccess(self.access.clone()), &extract_exports);
        if let (Some(reason), true) = (&scan.reason, scan.packages.is_empty()) {
            return Ok(json!({ "error": reason }));
        }
        let list: Vec<Value> = scan.packages.iter().map(package_json).collect();
        {
            let mut ix = self.write_ix();
            ix.packages = scan.packages.iter().zip(&list).map(|(p, v)| (p.name.clone(), v.clone())).collect();
            if self.store.is_some() {
                ix.pending_packages.extend(list.iter().cloned());
            }
        }
        if self.store.is_some() {
            self.schedule_flush();
        }
        Ok(Value::Array(list))
    }

    /// One dependency, by name — including one merely installed rather than declared.
    pub fn package(&self, name: &str) -> Result<Value> {
        if let Some(known) = self.read_ix().packages.get(name) {
            return Ok(known.clone());
        }
        let found = read_packages(&EdgeAccess(self.access.clone()), &[name.to_string()], &|_| "transitive".to_string(), &extract_exports);
        let Some(pkg) = found.into_iter().find(|p| p.name == name) else {
            return Ok(json!({ "error": format!("no package \"{name}\" under node_modules") }));
        };
        let v = package_json(&pkg);
        {
            let mut ix = self.write_ix();
            ix.packages.insert(pkg.name.clone(), v.clone());
            if self.store.is_some() {
                ix.pending_packages.push(v.clone());
            }
        }
        if self.store.is_some() {
            self.schedule_flush();
        }
        Ok(v)
    }

    /// ask(query, { limit, profile, path }) — query: a string or `{ text?, vector?, identity? }`.
    /// find() with the semantic eye attached; throws OKCODE_NO_EMBEDDINGS without a profile.
    pub fn ask(&self, query: &Value, o: AskOpts) -> Result<Value> {
        if self.unindexed {
            return Err(not_indexed(self, "searching by meaning"));
        }
        if let Some(Value::String(p)) = &o.path {
            if !p.is_empty() && self.library_path(p).is_some() {
                let np = self.norm_path(p);
                return Err(Error::code(
                    "OKCODE_LIBRARY_NOT_INDEXED",
                    format!("{np} is library code, which is never embedded — searching it by meaning is not supported; grep it (paths: [\"{np}\"]) or look a name up in it (find with path)"),
                ));
            }
        }
        let store = match &self.store {
            Some(s) if s.has_profiles() => s.clone(),
            _ => {
                return Err(Error::code("OKCODE_NO_EMBEDDINGS", format!("workspace \"{}\" has no embedding profile — ask() is unavailable", self.id)));
            }
        };
        let q = as_query(query)?;
        let limit = o.limit;
        // A FULL set from the semantic eye, so a phrase missed by both lexical eyes is not dropped.
        let semantic_v = store.ask(&q, &AskOptions { profile: o.profile.clone(), limit: limit.max(8), text: false })?;
        let semantic = list_items(&semantic_v);
        let lexical: Vec<Value> = match &q.text {
            Some(t) if !t.is_empty() => list_items(&self.find(&json!(t), FindOpts { limit, ..FindOpts::default() })?),
            _ => {
                self.ensure_open()?;
                Vec::new()
            }
        };
        let key_of = |h: &Value| {
            let p = truthy_str(h.get("path")).or_else(|| truthy_str(h.get("name"))).unwrap_or_default();
            format!("{}:{}", h.get("file").and_then(Value::as_str).unwrap_or(""), p)
        };
        let mut seen: HashSet<String> = lexical.iter().map(key_of).collect();
        // The chunk only says WHERE; every line number and character below comes from the verified record.
        let rels: Vec<String> = semantic.iter().filter_map(|s| str_of(s.get("file"))).collect();
        self.verify(&rels, false)?;
        let mut out = lexical;
        for s in &semantic {
            let Some(rel) = str_of(s.get("file")) else { continue };
            let Some(f) = self.read_ix().files.get(&rel).cloned() else { continue };
            let Some(content) = f.content.clone() else { continue };
            let score = s.get("score").and_then(Value::as_f64).unwrap_or(0.0);
            // start is a UTF-16 offset (JS string index); convert to a byte offset.
            let start = s.get("start").and_then(Value::as_f64).map(|x| x.max(0.0) as usize).unwrap_or(0);
            let off = utf16_to_byte(&content, start);
            let probe_end = off + slice_utf16(&content[off..], 400).len();
            let probe = &content[off..probe_end];
            let lead_len = probe.len() - probe.trim_start_matches(js_ws).len();
            let lead = &probe[..lead_len];
            let skip = lead.rfind('\n').map(|i| i + 1).unwrap_or(0);
            let at = off + skip;
            let line = content[..at].matches('\n').count() + 1;
            let owner = owner_of(&f, line as i64).cloned();
            let win = self.window_at(&f, line as i64, owner.as_ref(), Some(self.opts.window_lines));
            let owner_path = owner.as_ref().map(|ow| ow.path().filter(|p| !p.is_empty()).or(ow.name()).unwrap_or_default().to_string());
            let key = format!("{}:{}", f.rel, owner_path.clone().unwrap_or_else(|| f.rel.clone()));
            if !seen.insert(key) {
                continue;
            }
            let num = |v: &Value, k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0);
            let snum = |v: &crate::record::Sym, k: &str| v.field(k).and_then(|x| x.as_i64()).unwrap_or(0);
            let (lines, span) = match (&owner, &win) {
                (Some(ow), _) => (format!("{}-{}", snum(ow, "lineStart"), snum(ow, "lineEnd")), snum(ow, "lineEnd") - snum(ow, "lineStart") + 1),
                (None, Some(w)) => (format!("{}-{}", num(w, "lineStart"), num(w, "lineEnd")), num(w, "lineEnd") - num(w, "lineStart") + 1),
                (None, None) => (format!("{line}-{line}"), 1),
            };
            let src_line = content.split('\n').nth(line - 1).unwrap_or("").trim_matches(js_ws);
            out.push(json!({
                "name": owner.as_ref().map(|ow| ow.field("name").map(|v| v.into_owned()).unwrap_or(Value::Null)).unwrap_or_else(|| json!(f.rel)),
                "kind": owner.as_ref().map(|ow| ow.field("kind").map(|v| v.into_owned()).unwrap_or(Value::Null)).unwrap_or_else(|| json!(f.lang)),
                "file": f.rel,
                "path": owner_path.clone().unwrap_or_else(|| f.rel.clone()),
                "parent": owner.as_ref().and_then(|ow| ow.parent().filter(|p| !p.is_empty()).map(String::from)),
                "lines": lines,
                "span": span,
                "signature": owner.as_ref().and_then(|ow| ow.field_str("signature").filter(|p| !p.is_empty()).map(String::from)),
                "doc": owner.as_ref().and_then(|ow| ow.field_str("doc").filter(|p| !p.is_empty())).map(|d| slice_utf16(d, 160)).filter(|d| !d.is_empty()),
                "exported": owner.as_ref().map(|ow| ow.field_truthy("exported")).unwrap_or(false),
                "at": f.hash,
                "score": 20 + (20.0 * score + 0.5).floor() as i64,
                "via": "vector",
                "relevance": score,
                "quote": slice_utf16(&format!("{}:{}  {}", f.rel, line, src_line), 200),
                "line": line,
                "window": win,
            }));
        }
        // Lexical certainty first, then semantic proximity.
        let rank = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        out.sort_by(|a, b| {
            rank(b, "score").partial_cmp(&rank(a, "score")).unwrap_or(std::cmp::Ordering::Equal).then(
                rank(b, "relevance").partial_cmp(&rank(a, "relevance")).unwrap_or(std::cmp::Ordering::Equal),
            )
        });
        let total = out.len();
        out.truncate(limit);
        let mut props = Map::new();
        props.insert("topK".into(), json!(true));
        props.insert("truncated".into(), json!(total > limit));
        // fts: 'symbols' drops the content index, and it is not there until it is built: say so, not silently.
        if !store.content_fts() {
            props.insert("contentEyeSkipped".into(), json!(true));
        } else if !store.content_ready() {
            props.insert("contentEyeSkipped".into(), json!(true));
            props.insert("contentIndex".into(), json!("building"));
        }
        // Vectors are embedded in the background: a workspace asked before they caught up gets a
        // mostly (or wholly) lexical answer, and must be able to tell.
        if let Some(b) = store.building(o.profile.as_deref()) {
            props.insert("vectorsBuilding".into(), b);
        }
        Ok(with_props(out, Value::Object(props)))
    }

    /// Is this EXACT text anywhere in the workspace? Paged like refs().
    pub fn mentions(&self, text: &str, o: MentionsOpts) -> Result<Value> {
        self.mentions_inner(text, &o, false)
    }

    fn mentions_inner(&self, text: &str, o: &MentionsOpts, retried: bool) -> Result<Value> {
        if self.unindexed {
            return Err(not_indexed(self, "mentions()"));
        }
        self.ensure_open_files()?;
        let all = self.mention_hits(text)?;
        let off = o.offset;
        let n = pos(o.limit, 5);
        let hits: Vec<(String, usize)> = all.iter().skip(off).take(n).cloned().collect();
        if !retried && !hits.is_empty() {
            let rels: Vec<String> = hits.iter().map(|h| h.0.clone()).collect();
            if self.changed(&rels)? {
                return self.mentions_inner(text, o, true);
            }
        }
        let (truncated, next) = paging(all.len(), off, hits.len());
        let items = hits.into_iter().map(|(rel, line)| json!({ "rel": rel, "line": line })).collect();
        Ok(with_props(items, json!({ "total": all.len(), "offset": off, "truncated": truncated, "next": next })))
    }

    /// "Where is this USED?" — every text hit, attributed to its symbol, ranked and labelled
    /// (`local` / `imported` / `textual`) against the resolved edges.
    pub fn refs(&self, query: &Value, o: RefsOpts) -> Result<Value> {
        self.refs_inner(query, &o, false)
    }

    fn refs_inner(&self, query: &Value, o: &RefsOpts, retried: bool) -> Result<Value> {
        if self.unindexed {
            return Err(not_indexed(self, "finding uses"));
        }
        if let Some(st) = self.store.clone() {
            return self.refs_streamed(&st, query, o, retried);
        }
        self.ensure_open_files()?;
        // isSecret as well as the flag: a store written under older rules can still hold `indexed: true`.
        let want: Vec<String> =
            self.read_ix().files.values().filter(|f| f.indexed && !okcode_analysis::is_secret(&f.rel)).map(|f| f.rel.clone()).collect();
        let q = match query {
            Value::String(s) => s.clone(),
            other => js_string(other),
        };
        // The ranking needs the WHOLE universe before it can sort; only a pathological query needs a
        // floor under the raw scan, and that floor is reported (`capped`).
        const RAW_CAP: usize = 50000;
        struct Hit {
            rel: String,
            ln: usize,
            symbol: String,
            kind: Option<Value>,
            text: String,
        }
        let mut raw: Vec<Hit> = Vec::new();
        let mut scan_capped = false;
        // Only files that can contain `q` are read (a facade-side superset), then batch by batch.
        let (want, narrowed) = self.prefilter(want, &q, false);
        // The scan attributes each hit to its enclosing symbol: those files' symbols, or all when no
        // prefilter narrowed the universe.
        if narrowed {
            self.ensure_file_symbols(&want)?;
        } else {
            self.ensure_symbols()?;
        }
        self.each_text(&want, narrowed, &mut |f, content| {
            if !content.contains(q.as_str()) {
                return true;
            }
            {
                for (i, line) in content.split('\n').enumerate() {
                    if !line_has(line, &q, o.substring) {
                        continue;
                    }
                    let ln = i + 1;
                    let owner = owner_of(f, ln as i64);
                    // The declaration itself is not a use of itself.
                    if !o.include_self {
                        if let Some(ow) = owner {
                            if ow.name() == Some(q.as_str()) && ow.field("lineStart").and_then(|v| v.as_i64()) == Some(ln as i64) {
                                continue;
                            }
                        }
                    }
                    raw.push(Hit {
                        rel: f.rel.clone(),
                        ln,
                        symbol: owner
                            .map(|ow| ow.path().filter(|p| !p.is_empty()).or(ow.name()).unwrap_or_default().to_string())
                            .unwrap_or_else(|| "(top level)".to_string()),
                        kind: owner.map(|ow| ow.field("kind").map(|v| v.into_owned())).unwrap_or(Some(Value::Null)),
                        text: slice_utf16(line.trim_matches(js_ws), 160),
                    });
                    if raw.len() >= RAW_CAP {
                        scan_capped = true;
                        return false;
                    }
                }
            }
            true
        })?;
        let qual_re = {
            let src = format!(r"(^|[^A-Za-z0-9_.])([A-Za-z_$][A-Za-z0-9_$]*)\.{}(?-u:\b)", regex::escape(&q));
            regex::Regex::new(&src).ok()
        };
        // (label, call site?, the file's hash, index into raw): every hit is ranked; only the page is
        // turned into JSON.
        let mut out: Vec<(&'static str, bool, Option<String>, usize)> = Vec::with_capacity(raw.len());
        // labels per file are the expensive part: memoise the file-level facts.
        // Call sites of the files with hits, for the `call` flag: from the store (records keep none).
        let stored_lines: HashMap<String, HashSet<i64>> = match &self.store {
            Some(st) => {
                let mut rels: Vec<String> = raw.iter().map(|h| h.rel.clone()).collect();
                rels.dedup();
                let ix = self.read_ix();
                let rels: Vec<String> = rels.into_iter().filter(|r| ix.files.get(r).is_some_and(|f| f.extra_get("references").is_none())).collect();
                drop(ix);
                st.call_lines_of(&rels, &q)?
            }
            None => HashMap::new(),
        };
        // The labels read imports and definitions of the hit files and what they import: with a store,
        // those come from the link table for just those files; without one, from the edge index.
        let mut label_with = |edges: &dyn ImportsOf| {
            let ix = self.read_ix();
            let file_defines = |rel: &str, name: &str| ix.files.get(rel).map(|t| t.symbols.iter().any(|s| s.name() == Some(name))).unwrap_or(false);
            // `imported`: some resolved edge out of this file binds `q` to a name the TARGET defines;
            // one further re-export hop is followed on the target.
            let imported_from = |rel: &str| -> bool {
                for e in edges.imports_of(rel) {
                    if e.to.is_empty() {
                        continue;
                    }
                    let pair = e.names.iter().flatten().find(|n| n.local.as_deref() == Some(q.as_str()));
                    let name: Option<String> = match pair {
                        Some(p) => p.imported.clone(),
                        None if e.name.as_deref() == Some(q.as_str()) => Some(q.clone()),
                        None => None,
                    };
                    let Some(name) = name else { continue };
                    if file_defines(&e.to, &name) {
                        return true;
                    }
                    for e2 in edges.imports_of(&e.to) {
                        if !e2.reexport || e2.to.is_empty() {
                            continue;
                        }
                        let pair2 = e2.names.iter().flatten().find(|n| n.imported.as_deref() == Some(name.as_str()));
                        if pair2.is_some() || e2.names.is_none() {
                            let target = pair2.and_then(|p| p.imported.clone()).unwrap_or_else(|| name.clone());
                            if file_defines(&e2.to, &target) {
                                return true;
                            }
                        }
                    }
                }
                false
            };
            // A Go `pkg.Fn()` / Python `mod.fn()` qualifies its call with the package/module's bound name.
            let qualified_call = |rel: &str, lang: &str, text: &str| -> bool {
                if lang != "go" && lang != "python" {
                    return false;
                }
                let Some(m) = qual_re.as_ref().and_then(|re| re.captures(text)) else { return false };
                let alias = &m[2];
                for e in edges.imports_of(rel) {
                    if e.to.is_empty() {
                        continue;
                    }
                    let first_local = e.names.as_ref().and_then(|n| n.first()).and_then(|n| n.local.clone()).filter(|s| !s.is_empty());
                    let src = e.from.clone().unwrap_or_default();
                    if lang == "go" {
                        if e.kind.as_deref() != Some("import") {
                            continue;
                        }
                        let bound = first_local.unwrap_or_else(|| src.rsplit('/').next().unwrap_or("").to_string());
                        if bound == alias && file_defines(&e.to, &q) {
                            return true;
                        }
                    } else {
                        if e.kind.as_deref() != Some("modimport") {
                            continue;
                        }
                        let bound = first_local.or_else(|| if src.contains('.') { None } else { Some(src.clone()) });
                        if let Some(b) = bound.filter(|b| !b.is_empty()) {
                            if b == alias && file_defines(&e.to, &q) {
                                return true;
                            }
                        }
                    }
                }
                false
            };
            // References are either freshly parsed (every kind) or loaded back already trimmed to calls.
            // The file-level facts, computed once per file (hits arrive grouped by file): does it define
            // `q`, does it import it, and the lines of its call sites of `q`.
            struct FileFacts {
                rel: String,
                local: bool,
                imported: bool,
                call_lines: HashSet<i64>,
            }
            let call_lines_of = |f: &crate::record::FileRecord| -> HashSet<i64> {
                let rs = match f.extra_get("references") {
                    Some(Value::Array(a)) => a,
                    _ => return stored_lines.get(&f.rel).cloned().unwrap_or_default(),
                };
                rs.iter()
                    .filter(|r| {
                        r.get("name").and_then(Value::as_str) == Some(q.as_str())
                            && (!r.get("kind").map(truthy).unwrap_or(false) || r.get("kind").and_then(Value::as_str) == Some("call"))
                    })
                    .filter_map(|r| r.get("line").and_then(Value::as_i64))
                    .collect()
            };
            let mut facts: Option<FileFacts> = None;
            for (hi, h) in raw.iter().enumerate() {
                let Some(f) = ix.files.get(&h.rel) else { continue };
                if facts.as_ref().map_or(true, |x| x.rel != f.rel) {
                    let local = f.symbols.iter().any(|s| s.name() == Some(q.as_str()));
                    facts = Some(FileFacts { rel: f.rel.clone(), local, imported: !local && imported_from(&f.rel), call_lines: call_lines_of(f) });
                }
                let Some(ff) = facts.as_ref() else { continue };
                let label = if ff.local {
                    "local"
                } else if ff.imported || qualified_call(&f.rel, &f.lang, &h.text) {
                    "imported"
                } else {
                    "textual"
                };
                // the hash only changes per file: shared with the previous hit when it is the same file
                let at = match out.last() {
                    Some((_, _, at, prev)) if raw[*prev].rel == h.rel => at.clone(),
                    _ => f.hash.clone(),
                };
                out.push((label, ff.call_lines.contains(&(h.ln as i64)), at, hi));
            }
        };
        match self.store.clone() {
            Some(st) => {
                self.calls_sync()?;
                let mut rels: Vec<String> = raw.iter().map(|h| h.rel.clone()).collect();
                rels.dedup();
                // The hit files' own imports (one batched read). Beyond them the labels follow only
                // imports that BIND `q` (to see whether the target defines it, or re-exports it one hop).
                let mut map = self.imports_from_links(&st, &rels)?;
                let binds_q = |e: &okcode_analysis::edges::edges::Edge| {
                    !e.to.is_empty() && (e.name.as_deref() == Some(q.as_str()) || e.names.iter().flatten().any(|n| n.local.as_deref() == Some(q.as_str())))
                };
                let targets: Vec<String> = map.values().flatten().filter(|e| binds_q(e)).map(|e| e.to.clone()).filter(|t| !map.contains_key(t)).collect();
                map.extend(self.imports_from_links(&st, &targets)?);
                let mut need: Vec<String> = rels.clone();
                need.extend(targets.iter().cloned());
                need.extend(targets.iter().filter_map(|t| map.get(t)).flatten().filter(|e| e.reexport && !e.to.is_empty()).map(|e| e.to.clone()));
                // Go `pkg.Fn()` / Python `mod.fn()`: a module import's target is checked for `q` too.
                need.extend(
                    rels.iter()
                        .filter_map(|r| map.get(r))
                        .flatten()
                        .filter(|e| !e.to.is_empty() && matches!(e.kind.as_deref(), Some("import") | Some("modimport")) && e.names.as_ref().map_or(true, |n| n.len() <= 1))
                        .map(|e| e.to.clone()),
                );
                self.ensure_file_symbols(&need)?;
                label_with(&map);
            }
            None => self.with_edges(|e| label_with(e)),
        }
        // Definitions' own files and importers first: a STABLE sort, ties keep file/line order.
        let rank = |v: &(&'static str, bool, Option<String>, usize)| match v.0 {
            "local" => 0,
            "imported" => 1,
            _ => 2,
        };
        out.sort_by_key(rank);
        let off = o.offset;
        let n = pos(o.limit, 40);
        let page: Vec<Value> = out
            .iter()
            .skip(off)
            .take(n)
            .map(|(label, call, at, hi)| {
                let h = &raw[*hi];
                let mut m = Map::new();
                m.insert("file".into(), json!(h.rel));
                m.insert("line".into(), json!(h.ln));
                m.insert("symbol".into(), json!(h.symbol));
                if let Some(k) = &h.kind {
                    m.insert("kind".into(), k.clone());
                }
                m.insert("text".into(), json!(h.text));
                m.insert("confidence".into(), json!(label));
                m.insert("label".into(), json!(label));
                m.insert("call".into(), json!(call));
                m.insert("at".into(), json!(at));
                Value::Object(m)
            })
            .collect();
        if !retried && !page.is_empty() {
            let rels: Vec<String> = page.iter().filter_map(|h| str_of(h.get("file"))).collect();
            if self.changed(&rels)? {
                return self.refs_inner(query, o, true);
            }
        }
        // `total` is exact unless the raw scan hit its cap: then it is "at least", never a fake total.
        let truncated = scan_capped || off + page.len() < out.len();
        let mut props = Map::new();
        props.insert("offset".into(), json!(off));
        props.insert("capped".into(), json!(scan_capped));
        if scan_capped {
            props.insert("total".into(), Value::Null);
            props.insert("atLeast".into(), json!(out.len()));
        } else {
            props.insert("total".into(), json!(out.len()));
        }
        props.insert("truncated".into(), json!(truncated));
        props.insert("next".into(), if truncated { json!(off + page.len()) } else { Value::Null });
        Ok(with_props(page, Value::Object(props)))
    }

    /// refs with a store, in two passes so memory follows the PAGE, not the hits:
    /// 1. stream every candidate file's text, keeping one compact record per hit (file, line, the
    ///    alias a `mod.q` qualifies it with) — no symbols, no line text;
    /// 2. label the hit files a chunk at a time (definitions from the symbol `name` index, imports and
    ///    call lines from the store, all released per chunk), then sort and build only the page.
    fn refs_streamed(&self, st: &Arc<crate::store::Store>, query: &Value, o: &RefsOpts, retried: bool) -> Result<Value> {
        let trace = std::env::var("OKCODE_TRACE_REFS").is_ok();
        let mem = |what: &str| {
            if trace {
                let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
                let g = |k: &str| s.lines().find(|l| l.starts_with(k)).map(|l| l.split_whitespace().nth(1).unwrap_or("0").to_string()).unwrap_or_default();
                eprintln!("TRACE refs {what}: RssAnon={}KB HWM={}KB", g("RssAnon:"), g("VmHWM:"));
            }
        };
        mem("start");
        self.ensure_open_files()?;
        mem("opened");
        let q = match query {
            Value::String(s) => s.clone(),
            other => js_string(other),
        };
        const RAW_CAP: usize = 50000;
        const CHUNK: usize = 256;
        let want: Vec<String> =
            self.read_ix().files.values().filter(|f| f.indexed && !okcode_analysis::is_secret(&f.rel)).map(|f| f.rel.clone()).collect();
        let (want, narrowed) = self.prefilter(want, &q, false);
        mem(&format!("prefilter ({} files, narrowed={narrowed})", want.len()));
        let qual_re = regex::Regex::new(&format!(r"(^|[^A-Za-z0-9_.])([A-Za-z_$][A-Za-z0-9_$]*)\.{}(?-u:\b)", regex::escape(&q))).ok();
        // pass 1
        struct H {
            file: u32,
            line: u32,
            alias: u32, // 0 = none, else index+1 into `aliases`
            rank: u8,
            call: bool,
        }
        let mut files: Vec<String> = Vec::new();
        let mut aliases: Vec<String> = Vec::new();
        let mut alias_ix: HashMap<String, u32> = HashMap::new();
        let mut hits: Vec<H> = Vec::new();
        let mut capped = false;
        self.each_text(&want, narrowed, &mut |f, content| {
            if !content.contains(q.as_str()) {
                return true;
            }
            let fi = files.len() as u32;
            let mut any = false;
            for (i, line) in content.split('\n').enumerate() {
                if !line_has(line, &q, o.substring) {
                    continue;
                }
                any = true;
                let alias = match qual_re.as_ref().and_then(|re| re.captures(line)) {
                    Some(m) => {
                        let a = m[2].to_string();
                        let n = aliases.len() as u32 + 1;
                        *alias_ix.entry(a.clone()).or_insert_with(|| {
                            aliases.push(a);
                            n
                        })
                    }
                    None => 0,
                };
                hits.push(H { file: fi, line: (i + 1) as u32, alias, rank: 2, call: false });
                if hits.len() >= RAW_CAP {
                    capped = true;
                    break;
                }
            }
            if any {
                files.push(f.rel.clone());
            }
            !capped
        })?;
        crate::release_free_memory();
        mem(&format!("scanned ({} hits in {} files)", hits.len(), files.len()));
        // definitions of a name, by file (the symbol `name` index), and their declaration lines
        let mut defs: HashMap<String, HashSet<String>> = HashMap::new();
        let mut decl_lines: HashSet<(String, i64)> = HashSet::new();
        let mut defines = |name: &str, defs: &mut HashMap<String, HashSet<String>>, decl: Option<&mut HashSet<(String, i64)>>| -> Result<()> {
            if defs.contains_key(name) {
                return Ok(());
            }
            let (rows, _) = st.symbols_named(name, 200_000)?;
            let mut set = HashSet::new();
            let mut decl = decl;
            for r in &rows {
                if let Some(f) = r.get("file").and_then(Value::as_str) {
                    set.insert(f.to_string());
                    if let (Some(d), Some(l)) = (decl.as_deref_mut(), r.get("lineStart").and_then(Value::as_f64)) {
                        d.insert((f.to_string(), l as i64));
                    }
                }
            }
            defs.insert(name.to_string(), set);
            Ok(())
        };
        defines(&q, &mut defs, Some(&mut decl_lines))?;
        if !o.include_self {
            hits.retain(|h| !decl_lines.contains(&(files[h.file as usize].clone(), h.line as i64)));
        }
        mem("defs");
        // pass 2: labels, a chunk of hit files at a time
        self.calls_sync()?;
        mem("calls_sync");
        let mut by_file: Vec<(usize, usize)> = Vec::new(); // hit ranges per file (hits are grouped by file)
        {
            let mut a = 0;
            while a < hits.len() {
                let mut z = a + 1;
                while z < hits.len() && hits[z].file == hits[a].file {
                    z += 1;
                }
                by_file.push((a, z));
                a = z;
            }
        }
        for (gi, group) in by_file.chunks(CHUNK).enumerate() {
            // Each chunk decodes large store replies and frees them; give that memory back, or the
            // allocator keeps it and the process grows with the number of hit files.
            if gi > 0 {
                crate::release_free_memory();
            }
            if gi % 4 == 0 {
                mem(&format!("label chunk {gi}"));
            }
            let rels: Vec<String> = group.iter().map(|(a, _)| files[hits[*a].file as usize].clone()).collect();
            let map = self.imports_from_links(st, &rels)?;
            let binds = |e: &okcode_analysis::edges::edges::Edge| -> Option<String> {
                if e.to.is_empty() {
                    return None;
                }
                match e.names.iter().flatten().find(|n| n.local.as_deref() == Some(q.as_str())) {
                    Some(p) => p.imported.clone(),
                    None if e.name.as_deref() == Some(q.as_str()) => Some(q.clone()),
                    None => None,
                }
            };
            let targets: Vec<String> = map.values().flatten().filter(|e| binds(e).is_some()).map(|e| e.to.clone()).collect();
            let tmap = self.imports_from_links(st, &targets)?;
            let mut names: Vec<String> = map.values().flatten().filter_map(|e| binds(e)).collect();
            names.sort();
            names.dedup();
            for n in &names {
                defines(n, &mut defs, None)?;
            }
            let fresh_refs: HashMap<String, HashSet<i64>> = {
                let ix = self.read_ix();
                rels.iter()
                    .filter_map(|r| {
                        let f = ix.files.get(r)?;
                        let Some(Value::Array(a)) = f.extra_get("references") else { return None };
                        let lines = a
                            .iter()
                            .filter(|x| x.get("name").and_then(Value::as_str) == Some(q.as_str()) && x.get("kind").and_then(Value::as_str).map_or(true, |k| k == "call"))
                            .filter_map(|x| x.get("line").and_then(Value::as_i64))
                            .collect();
                        Some((r.clone(), lines))
                    })
                    .collect()
            };
            let need: Vec<String> = rels.iter().filter(|r| !fresh_refs.contains_key(*r)).cloned().collect();
            let mut stored = st.call_lines_of(&need, &q)?;
            let langs: HashMap<String, String> = {
                let ix = self.read_ix();
                rels.iter().filter_map(|r| ix.files.get(r).map(|f| (r.clone(), f.lang.clone()))).collect()
            };
            let qdefs = defs.get(&q).cloned().unwrap_or_default();
            for (k, (a, z)) in group.iter().enumerate() {
                let rel = &rels[k];
                let edges: &[okcode_analysis::edges::edges::Edge] = map.get(rel).map(Vec::as_slice).unwrap_or(&[]);
                let local = qdefs.contains(rel);
                let imported = !local
                    && edges.iter().any(|e| {
                        let Some(name) = binds(e) else { return false };
                        if defs.get(&name).is_some_and(|d| d.contains(&e.to)) {
                            return true;
                        }
                        tmap.get(&e.to).into_iter().flatten().any(|e2| {
                            if !e2.reexport || e2.to.is_empty() {
                                return false;
                            }
                            let p2 = e2.names.iter().flatten().find(|n| n.imported.as_deref() == Some(name.as_str()));
                            (p2.is_some() || e2.names.is_none()) && defs.get(&name).is_some_and(|d| d.contains(&e2.to))
                        })
                    });
                let lang = langs.get(rel).map(String::as_str).unwrap_or("");
                let qualified = |alias: &str| -> bool {
                    if lang != "go" && lang != "python" {
                        return false;
                    }
                    edges.iter().any(|e| {
                        if e.to.is_empty() || !qdefs.contains(&e.to) {
                            return false;
                        }
                        let first = e.names.as_ref().and_then(|n| n.first()).and_then(|n| n.local.clone()).filter(|s| !s.is_empty());
                        let src = e.from.clone().unwrap_or_default();
                        if lang == "go" {
                            e.kind.as_deref() == Some("import") && first.unwrap_or_else(|| src.rsplit('/').next().unwrap_or("").to_string()) == alias
                        } else {
                            e.kind.as_deref() == Some("modimport") && first.or_else(|| (!src.contains('.')).then(|| src.clone())).is_some_and(|b| !b.is_empty() && b == alias)
                        }
                    })
                };
                let calls = fresh_refs.get(rel).cloned().or_else(|| stored.remove(rel)).unwrap_or_default();
                for h in &mut hits[*a..*z] {
                    h.rank = if local {
                        0
                    } else if imported || (h.alias > 0 && qualified(&aliases[h.alias as usize - 1])) {
                        1
                    } else {
                        2
                    };
                    h.call = calls.contains(&(h.line as i64));
                }
            }
        }
        crate::release_free_memory();
        mem("labelled");
        hits.sort_by_key(|h| h.rank);
        // the page: text, owner and hash for just these hits
        let off = o.offset;
        let n = pos(o.limit, 40);
        let page_hits: Vec<&H> = hits.iter().skip(off).take(n).collect();
        let mut page_rels: Vec<String> = page_hits.iter().map(|h| files[h.file as usize].clone()).collect();
        page_rels.sort();
        page_rels.dedup();
        let syms = st.symbols_of_files(&page_rels)?;
        let mut texts: HashMap<String, Arc<str>> = HashMap::new();
        for r in &page_rels {
            if let Some(t) = self.text_of_fresh(r)? {
                texts.insert(r.clone(), t);
            }
        }
        let label = |r: u8| match r {
            0 => "local",
            1 => "imported",
            _ => "textual",
        };
        let page: Vec<Value> = page_hits
            .iter()
            .map(|h| {
                let rel = &files[h.file as usize];
                let owner = syms.get(rel).and_then(|s| owner_in(s, h.line as i64));
                let text = texts.get(rel).and_then(|t| t.split('\n').nth(h.line as usize - 1)).map(|l| slice_utf16(l.trim_matches(js_ws), 160)).unwrap_or_default();
                let mut m = Map::new();
                m.insert("file".into(), json!(rel));
                m.insert("line".into(), json!(h.line));
                m.insert("symbol".into(), json!(owner.map(|ow| ow.path().filter(|p| !p.is_empty()).or(ow.name()).unwrap_or_default().to_string()).unwrap_or_else(|| "(top level)".to_string())));
                m.insert("kind".into(), owner.and_then(|ow| ow.field("kind").map(|v| v.into_owned())).unwrap_or(Value::Null));
                m.insert("text".into(), json!(text));
                m.insert("confidence".into(), json!(label(h.rank)));
                m.insert("label".into(), json!(label(h.rank)));
                m.insert("call".into(), json!(h.call));
                m.insert("at".into(), json!(self.read_ix().files.get(rel).and_then(|f| f.hash.clone())));
                Value::Object(m)
            })
            .collect();
        mem("page");
        if !retried && !page.is_empty() && self.changed(&page_rels)? {
            return self.refs_streamed(st, query, o, true);
        }
        let truncated = capped || off + page.len() < hits.len();
        let mut props = Map::new();
        props.insert("offset".into(), json!(off));
        props.insert("capped".into(), json!(capped));
        if capped {
            props.insert("total".into(), Value::Null);
            props.insert("atLeast".into(), json!(hits.len()));
        } else {
            props.insert("total".into(), json!(hits.len()));
        }
        props.insert("truncated".into(), json!(truncated));
        props.insert("next".into(), if truncated { json!(off + page.len()) } else { Value::Null });
        Ok(with_props(page, Value::Object(props)))
    }

    /// The reverse of `imports`: every file with a RESOLVED edge into `file` (one re-export hop;
    /// for okjs a component's tag counts).
    pub fn importers(&self, file: &str, o: ImportersOpts) -> Result<Value> {
        if self.unindexed {
            return Err(not_indexed(self, "finding importers"));
        }
        self.ensure_open_files()?;
        let Some(rel) = self.file_of(file) else {
            return Ok(json!({ "ok": false, "reason": self.graph_explain_target(file)? }));
        };
        // With a store, importers are rows of the link table (an index lookup); without one, the edge index.
        if let Some(st) = self.store.clone() {
            self.calls_sync()?;
            let hits: Vec<Value> = self
                .importers_from_links(&st, &rel)?
                .into_iter()
                .map(|(f, line, kind, names, via)| {
                    let mut m = Map::new();
                    m.insert("file".into(), json!(f));
                    m.insert("line".into(), json!(line));
                    m.insert("kind".into(), json!(kind));
                    if let Some(n) = names_json(&names) {
                        m.insert("names".into(), n);
                    }
                    m.insert("via".into(), json!(via));
                    Value::Object(m)
                })
                .collect();
            let off = o.offset;
            let n = pos(o.limit, 40);
            let page: Vec<Value> = hits.iter().skip(off).take(n).cloned().collect();
            let (truncated, next) = paging(hits.len(), off, page.len());
            return Ok(json!({ "ok": true, "file": rel, "total": hits.len(), "offset": off, "truncated": truncated, "next": next, "importers": page }));
        }
        self.ensure_symbols()?;
        let hits: Vec<Value> = self.with_edges(|edges| {
            edges
                .importers_of(&rel)
                .iter()
                .map(|e| {
                    let mut m = Map::new();
                    m.insert("file".into(), json!(e.file));
                    m.insert("line".into(), json!(e.line));
                    m.insert("kind".into(), json!(e.kind));
                    if let Some(n) = names_json(&e.names) {
                        m.insert("names".into(), n);
                    }
                    m.insert("via".into(), json!(e.via.clone().filter(|s| !s.is_empty())));
                    Value::Object(m)
                })
                .collect()
        });
        let off = o.offset;
        let n = pos(o.limit, 40);
        let page: Vec<Value> = hits.iter().skip(off).take(n).cloned().collect();
        let (truncated, next) = paging(hits.len(), off, page.len());
        Ok(json!({
            "ok": true,
            "file": rel,
            "total": hits.len(),
            "offset": off,
            "truncated": truncated,
            "next": next,
            "importers": page,
        }))
    }
}

/// JS string index (UTF-16 units) → byte offset, clamped to the end.
fn utf16_to_byte(s: &str, units: usize) -> usize {
    let mut u = 0;
    for (i, c) in s.char_indices() {
        if u >= units {
            return i;
        }
        u += c.len_utf16();
    }
    s.len()
}
