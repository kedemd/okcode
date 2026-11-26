//! The caller index: who calls what, resolved per call site and kept in okdb.
//!
//! Each stored call site (`references` rows: name, line, receiver) is resolved against the file's own
//! symbols, its resolved imports (the edge index) and a few receiver shapes, and written as one row of
//! the `calls` type: `{ file, line, name, caller, target, status, via }`, indexed on `target`, `file`
//! and `name`. Nothing of it is held in memory: a query reads the rows it needs.
//!
//! Resolution, in order (no type inference):
//!   - `foo()`: a top-level `foo` of this file (`local`); else an import binding `foo`, followed to the
//!     file that defines it (one re-export hop) (`import`); an import from an unresolved module is
//!     `external`; anything else is `ambiguous`.
//!   - `this.foo()` / `self.foo()`: `foo` of the enclosing class in this file (`this`).
//!   - `m.foo()`, `m` a module or namespace import (Python `import m`, `import * as m`, Go `pkg`):
//!     `foo` defined by that module (`module`).
//!   - `C.foo()`, `C` a class (local or imported): `C.foo` (`static`).
//!   - `x.foo()`, `x` bound in the same function by `x = new C()` / `x = C()`: `C.foo` (`new`).
//!   - any other receiver: `ambiguous`; its candidates are the symbols of that name (read on demand).
//!
//! Freshness: `callfiles` keeps, per file, the hash and symbol signature its rows came from. Before a
//! query (and after a sync) the files whose hash moved are resolved again, plus every file that called
//! into or imports a file whose symbols moved, added or removed.
use super::docs_links::{self, is_doc};
use super::lookup::owner_of;
use super::Workspace;
use crate::error::{Error, Result};
use crate::record::{FileRecord, Sym};
use crate::workspace::graph::EdgeAccess;
use okcode_analysis::edges::edges::{Edge, EdgeIndex, EdgeResolver, FileRow};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Default)]
pub struct CallsState {
    /// serialises `calls_sync`
    sync: std::sync::Mutex<()>,
}

/// Files resolved and written per round (bounds the rows alive at once).
const SYNC_CHUNK: usize = 64;
/// Ambiguous candidates listed (the total is still counted up to `CANDIDATES_COUNT`).
const CANDIDATES_SHOWN: usize = 8;
const CANDIDATES_COUNT: usize = 200;
const MAX_DEPTH: usize = 5;

fn js_truthy(v: &Value) -> bool {
    crate::record::truthy(v)
}
fn de_depth<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<usize, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(v.as_f64().filter(|f| *f >= 1.0).map_or(1, |f| (f as usize).min(MAX_DEPTH)))
}
fn de_cap<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<usize, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(v.as_f64().filter(|f| *f >= 1.0).map_or(500, |f| (f as usize).min(10_000)))
}
fn de_bool<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    Ok(js_truthy(&Value::deserialize(d)?))
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CallersOpts {
    /// hops (1 = direct callers); at most 5
    #[serde(deserialize_with = "de_depth")]
    pub depth: usize,
    /// follow ambiguous (name-only) call sites past the first hop too
    #[serde(deserialize_with = "de_bool")]
    pub include_ambiguous: bool,
    /// most distinct callers collected before the walk stops (reported as capped / atLeast)
    #[serde(deserialize_with = "de_cap")]
    pub limit: usize,
}
impl Default for CallersOpts {
    fn default() -> Self {
        CallersOpts { depth: 1, include_ambiguous: false, limit: 500 }
    }
}

// ── resolution ───────────────────────────────────────────────────────────

/// A call's resolution: (status, via, target `rel#path`).
type Resolved = (&'static str, &'static str, Option<String>);

/// The forward edges a resolution reads: the whole index (`EdgeIndex`) or just the files at hand.
trait Imports {
    fn imports_of(&self, rel: &str) -> &[Edge];
}
impl Imports for EdgeIndex<EdgeAccess> {
    fn imports_of(&self, rel: &str) -> &[Edge] {
        EdgeIndex::imports_of(self, rel)
    }
}
impl Imports for HashMap<String, Vec<Edge>> {
    fn imports_of(&self, rel: &str) -> &[Edge] {
        self.get(rel).map(Vec::as_slice).unwrap_or(&[])
    }
}

struct Ctx<'a> {
    files: &'a indexmap::IndexMap<String, FileRecord>,
    edges: &'a dyn Imports,
}

fn is_top(s: &Sym) -> bool {
    s.parent().map_or(true, str::is_empty)
}
fn sym_path(s: &Sym) -> String {
    s.path().filter(|p| !p.is_empty()).or(s.name()).unwrap_or("").to_string()
}

impl<'a> Ctx<'a> {
    fn top_def(&self, rel: &str, name: &str) -> Option<&'a Sym> {
        self.files.get(rel)?.symbols.iter().find(|s| is_top(s) && s.name() == Some(name))
    }
    /// `class.name` in `rel` (a method or static member).
    fn member(&self, rel: &str, class: &str, name: &str) -> Option<String> {
        let want = format!("{class}.{name}");
        self.files.get(rel)?.symbols.iter().find(|s| sym_path(s) == want).map(|_| want)
    }

    /// What the local name `local` is bound to by this file's imports: Some((target rel or "" when the
    /// module did not resolve, the imported name)). `*` / module imports give the imported name `*`.
    fn binding(&self, rel: &str, local: &str) -> Option<(String, String)> {
        for e in self.edges.imports_of(rel) {
            if let Some(n) = e.names.iter().flatten().find(|n| n.local.as_deref() == Some(local)) {
                let imported = n.imported.clone().unwrap_or_else(|| local.to_string());
                return Some((e.to.clone(), imported));
            }
            if e.name.as_deref() == Some(local) {
                return Some((e.to.clone(), local.to_string()));
            }
            // a module bound by its own name: Go `import "x/pkg"` → pkg, Python `import mod`
            let from = e.from.as_deref().unwrap_or("");
            let base = from.rsplit(['/', '.']).next().unwrap_or("");
            let module_kind = matches!(e.kind.as_deref(), Some("import") | Some("modimport"));
            if module_kind && e.names.as_ref().map_or(true, |n| n.is_empty()) && !base.is_empty() && base == local {
                return Some((e.to.clone(), "*".to_string()));
            }
        }
        None
    }

    /// The definition `name` exported by `rel`, one re-export hop deep: (rel, path).
    fn exported(&self, rel: &str, name: &str) -> Option<(String, String)> {
        if let Some(s) = self.top_def(rel, name) {
            return Some((rel.to_string(), sym_path(s)));
        }
        for e in self.edges.imports_of(rel) {
            if !e.reexport || e.to.is_empty() {
                continue;
            }
            let pair = e.names.iter().flatten().find(|n| n.local.as_deref() == Some(name) || n.imported.as_deref() == Some(name));
            if pair.is_some() || e.names.is_none() || e.name.as_deref() == Some(name) {
                let inner = pair.and_then(|p| p.imported.clone()).unwrap_or_else(|| name.to_string());
                if let Some(s) = self.top_def(&e.to, &inner) {
                    return Some((e.to.clone(), sym_path(s)));
                }
            }
        }
        None
    }

    /// A class named `class` as seen from `rel` (local, else imported): (rel, path).
    fn class_seen_from(&self, rel: &str, class: &str) -> Option<(String, String)> {
        if let Some(s) = self.top_def(rel, class) {
            return Some((rel.to_string(), sym_path(s)));
        }
        let (to, imported) = self.binding(rel, class)?;
        if to.is_empty() || imported == "*" {
            return None;
        }
        self.exported(&to, &imported)
    }

    fn resolve(&self, f: &FileRecord, name: &str, line: i64, recv: Option<&str>, binds: &[(String, i64, String)]) -> Resolved {
        let owner = owner_of(f, line);
        match recv {
            None => {
                if let Some(s) = self.top_def(&f.rel, name) {
                    return ("resolved", "local", Some(format!("{}#{}", f.rel, sym_path(s))));
                }
                match self.binding(&f.rel, name) {
                    Some((to, _)) if to.is_empty() => ("external", "import", None),
                    Some((to, imported)) => match self.exported(&to, if imported == "default" || imported == "*" { name } else { &imported }) {
                        Some((r, p)) => ("resolved", "import", Some(format!("{r}#{p}"))),
                        None => ("ambiguous", "import", None),
                    },
                    None => ("ambiguous", "name", None),
                }
            }
            Some("this") | Some("self") => {
                // the enclosing class: the owner's parent, or the owner itself when it is the class
                let class = owner.and_then(|o| {
                    if o.kind() == Some("class") {
                        Some(sym_path(o))
                    } else {
                        o.parent().filter(|p| !p.is_empty()).map(String::from)
                    }
                });
                match class.and_then(|c| self.member(&f.rel, &c, name)) {
                    Some(p) => ("resolved", "this", Some(format!("{}#{p}", f.rel))),
                    None => ("ambiguous", "this", None),
                }
            }
            Some("?") => ("ambiguous", "receiver", None),
            Some(r) => {
                // a module / namespace / imported class
                if let Some((to, imported)) = self.binding(&f.rel, r) {
                    if to.is_empty() {
                        return ("external", "module", None);
                    }
                    if imported == "*" {
                        // Go: a package is several files — any edge bound to `r` whose file defines it
                        for e in self.edges.imports_of(&f.rel) {
                            if e.to.is_empty() {
                                continue;
                            }
                            if let Some((tr, tp)) = self.exported(&e.to, name).filter(|_| self.binding_is(e, r)) {
                                return ("resolved", "module", Some(format!("{tr}#{tp}")));
                            }
                        }
                        return ("ambiguous", "module", None);
                    }
                    if let Some((cr, cp)) = self.exported(&to, &imported) {
                        if let Some(p) = self.member(&cr, &cp, name) {
                            return ("resolved", "static", Some(format!("{cr}#{p}")));
                        }
                    }
                    return ("ambiguous", "static", None);
                }
                // a class of this file
                if let Some(s) = self.top_def(&f.rel, r).filter(|s| s.kind() == Some("class")) {
                    if let Some(p) = self.member(&f.rel, &sym_path(s), name) {
                        return ("resolved", "static", Some(format!("{}#{p}", f.rel)));
                    }
                }
                // a local bound by `x = new C()` / `x = C()` earlier in the same function
                let (lo, hi) = owner.map_or((1, line), |o| (o.line_start().unwrap_or(1.0) as i64, line));
                let bound = binds.iter().filter(|(n, l, _)| n == r && *l >= lo && *l <= hi).max_by_key(|(_, l, _)| *l);
                if let Some((_, _, class)) = bound {
                    if let Some((cr, cp)) = self.class_seen_from(&f.rel, class) {
                        if let Some(p) = self.member(&cr, &cp, name) {
                            return ("resolved", "new", Some(format!("{cr}#{p}")));
                        }
                    }
                }
                ("ambiguous", "receiver", None)
            }
        }
    }

    fn binding_is(&self, e: &Edge, local: &str) -> bool {
        if let Some(n) = e.names.as_ref().and_then(|n| n.first()) {
            if n.local.as_deref() == Some(local) {
                return true;
            }
        }
        let from = e.from.as_deref().unwrap_or("");
        from.rsplit(['/', '.']).next() == Some(local)
    }

    /// Every call row of one file.
    /// Every link row of one file, from its call sites (`refs`: the record's own when freshly parsed,
    /// else the stored ones).
    fn rows_of(&self, f: &FileRecord, refs: Vec<Value>) -> Vec<Value> {
        let binds: Vec<(String, i64, String)> = refs
            .iter()
            .filter(|r| r.get("kind").and_then(Value::as_str) == Some("bind"))
            .filter_map(|r| Some((r.get("name")?.as_str()?.to_string(), r.get("line")?.as_i64()?, r.get("of")?.as_str()?.to_string())))
            .collect();
        // One row per (caller, name, target, status, via, receiver), its call lines listed: a function
        // that calls the same thing many times is one row (sites = lines.len()).
        let mut groups: indexmap::IndexMap<(Option<String>, String, Option<String>, &'static str, &'static str, Option<String>), Vec<i64>> = indexmap::IndexMap::new();
        for r in &refs {
            let kind = r.get("kind").and_then(Value::as_str);
            if kind.is_some_and(|k| k != "call") {
                continue;
            }
            let (Some(name), Some(line)) = (r.get("name").and_then(Value::as_str), r.get("line").and_then(Value::as_i64)) else { continue };
            let recv = r.get("recv").and_then(Value::as_str);
            let (status, via, target) = self.resolve(f, name, line, recv, &binds);
            let caller = owner_of(f, line).map(sym_path);
            groups.entry((caller, name.to_string(), target, status, via, recv.map(String::from))).or_default().push(line);
        }
        // Sites that did not resolve are the bulk (method calls on unknown receivers): one row per
        // (name, status), every site kept inside it as [line, caller, recv, via].
        let mut loose: indexmap::IndexMap<(String, &'static str), Vec<Value>> = indexmap::IndexMap::new();
        let mut bound = Vec::new();
        for (k, lines) in groups {
            if k.3 == "resolved" {
                bound.push((k, lines));
            } else {
                let at = loose.entry((k.1.clone(), k.3)).or_default();
                for l in lines {
                    at.push(json!([l, k.0, k.5, k.4]));
                }
            }
        }
        let mut out: Vec<Value> = loose
            .into_iter()
            .map(|((name, status), mut at)| {
                at.sort_by_key(|x| x[0].as_i64().unwrap_or(0));
                json!({ "kind": "call", "file": f.rel, "line": at[0][0], "name": name, "status": status, "at": at })
            })
            .collect();
        out.extend(bound
            .into_iter()
            .map(|((caller, name, target, status, via, recv), lines)| {
                let mut m = Map::new();
                m.insert("kind".into(), json!("call"));
                m.insert("file".into(), json!(f.rel));
                m.insert("line".into(), json!(lines[0]));
                if lines.len() > 1 {
                    m.insert("lines".into(), json!(lines));
                }
                m.insert("name".into(), json!(name));
                if let Some(c) = caller {
                    m.insert("caller".into(), json!(c));
                }
                if let Some(t) = target {
                    m.insert("target".into(), json!(t));
                }
                m.insert("status".into(), json!(status));
                m.insert("via".into(), json!(via));
                if let Some(rv) = recv {
                    m.insert("recv".into(), json!(rv));
                }
                Value::Object(m)
            }));
        out
    }
}

/// A stored row as its call sites, one record each: `{ file, line, name, caller, target, status, via, recv }`.
fn expand(r: &Value) -> Vec<Value> {
    let file = r.get("file").cloned().unwrap_or(Value::Null);
    let name = r.get("name").cloned().unwrap_or(Value::Null);
    let status = r.get("status").cloned().unwrap_or(Value::Null);
    if let Some(at) = r.get("at").and_then(Value::as_array) {
        return at
            .iter()
            .map(|x| json!({ "file": file, "line": x[0], "name": name, "caller": x[1], "target": Value::Null, "status": status, "via": x[3], "recv": x[2] }))
            .collect();
    }
    let lines: Vec<Value> = r.get("lines").and_then(Value::as_array).cloned().unwrap_or_else(|| vec![r.get("line").cloned().unwrap_or(Value::Null)]);
    lines
        .into_iter()
        .map(|l| {
            json!({
                "file": file, "line": l, "name": name,
                "caller": r.get("caller").cloned().unwrap_or(Value::Null),
                "target": r.get("target").cloned().unwrap_or(Value::Null),
                "status": status,
                "via": r.get("via").cloned().unwrap_or(Value::Null),
                "recv": r.get("recv").cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

/// The call rows among `rows`, as call sites (doc mentions left out).
fn expand_all(rows: Vec<Value>) -> Vec<Value> {
    rows.iter().filter(|r| !is_mention(r)).flat_map(expand).collect()
}

/// What a file's rows were resolved FROM: its bytes and the analyser that read them (an analyser
/// upgrade re-parses without changing the hash, and must re-resolve), plus this resolver's version.
<<<<<<< HEAD
const RESOLVER_VERSION: &str = "r6";
=======
const RESOLVER_VERSION: &str = "r3";

/// A doc → code row (docs_links.rs), kept in the same table as the call rows.
pub(crate) fn is_mention(r: &Value) -> bool {
    r.get("kind").and_then(Value::as_str) == Some("mentions")
}

/// The doc → code rows of every doc of `chunk`: each doc's text read in bounded batches (each_text),
/// its mentions resolved against the index's files and the store's symbol names.
impl Workspace {
    fn doc_rows(&self, store: &crate::store::Store, chunk: &[String], cur: &HashMap<String, (String, String)>) -> Result<Vec<(String, Vec<Value>, (String, String))>> {
        let docs: Vec<String> = chunk.iter().filter(|r| is_doc(r)).cloned().collect();
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        let mut raws: Vec<(String, Vec<docs_links::Raw>)> = Vec::new();
        self.each_text(&docs, false, &mut |rec, text| {
            raws.push((rec.rel.clone(), docs_links::extract(&rec.rel, text)));
            true
        })?;
        let mut out = Vec::new();
        let ix = self.read_ix();
        let has = |r: &str| ix.files.get(r).is_some_and(|f| f.indexed);
        let mut look = docs_links::StoreLookup { files: &has, store, cache: HashMap::new() };
        // a doc whose text could not be read is left out: its callfiles row is not written, so it is
        // resolved again next time
        for (rel, raw) in raws {
            let rows = docs_links::rows_of(&rel, raw, &mut look)?;
            let v = cur.get(&rel).cloned().unwrap_or_default();
            out.push((rel, rows, v));
        }
        Ok(out)
    }
}
>>>>>>> feat-mentions
fn version_of(f: &FileRecord) -> String {
    format!("{}|{}|{RESOLVER_VERSION}", f.hash.as_deref().unwrap_or(""), f.analyzer_version.as_deref().unwrap_or(""))
}

/// One caller found by the walk.
pub(crate) struct Node {
    pub depth: usize,
    pub file: String,
    pub caller: Option<String>,
    pub line: i64,
    pub sites: usize,
    pub via: String,
    /// the definition it calls (`rel#path`)
    pub calls: String,
}

pub(crate) struct Walk {
    /// caller key `rel#path` (or `rel#` at top level) → node, in discovery order (breadth first)
    pub nodes: indexmap::IndexMap<String, Node>,
    pub capped: bool,
    /// call sites at depth 1
    pub sites: usize,
}

/// Breadth-first over the stored call graph from `seeds` ((`rel#path`, name)): resolved call sites
/// only, unless `include_ambiguous` (then name-only sites too, past the first hop). At most `limit`
/// distinct callers (then `capped`).
pub(crate) fn walk_callers(store: &crate::store::Store, seeds: &[(String, String)], max_depth: usize, include_ambiguous: bool, limit: usize) -> Result<Walk> {
    let mut nodes: indexmap::IndexMap<String, Node> = indexmap::IndexMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, String, usize)> = VecDeque::new();
    for (k, name) in seeds {
        seen.insert(k.clone());
        queue.push_back((k.clone(), name.clone(), 1));
    }
    let o_depth = max_depth;
    let mut capped = false;
    let mut sites_total = 0usize;
        while let Some((key, name, depth)) = queue.pop_front() {
            if depth > o_depth {
                continue;
            }
            let mut rows = expand_all(store.calls_where("target", &key, None)?.0);
            if depth > 1 && include_ambiguous {
                rows.extend(expand_all(store.calls_where("name", &name, Some(CANDIDATES_COUNT))?.0).into_iter().filter(|r| r.get("status").and_then(Value::as_str) == Some("ambiguous")));
            }
            for r in rows {
                let n_sites = 1usize;
                let file = r.get("file").and_then(Value::as_str).unwrap_or("").to_string();
                let caller = r.get("caller").and_then(Value::as_str).map(String::from);
                let ck = format!("{file}#{}", caller.as_deref().unwrap_or(""));
                if depth == 1 {
                    sites_total += n_sites;
                }
                if let Some(n) = nodes.get_mut(&ck) {
                    if n.depth == depth {
                        n.sites += n_sites;
                    }
                    continue;
                }
                if nodes.len() >= limit {
                    capped = true;
                    continue;
                }
                nodes.insert(
                    ck.clone(),
                    Node {
                        depth,
                        file: file.clone(),
                        caller: caller.clone(),
                        line: r.get("line").and_then(Value::as_i64).unwrap_or(0),
                        sites: n_sites,
                        via: r.get("via").and_then(Value::as_str).unwrap_or("").to_string(),
                        calls: key.clone(),
                    },
                );
                if let Some(c) = &caller {
                    if seen.insert(ck.clone()) {
                        let cname = c.rsplit('.').next().unwrap_or(c).to_string();
                        queue.push_back((ck, cname, depth + 1));
                    }
                }
            }
        }
    Ok(Walk { nodes, capped, sites: sites_total })
}

/// The part of a file other files' resolution reads: its symbols' paths and kinds.
fn sig_of(f: &FileRecord) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    for s in f.symbols.iter() {
        h.update(sym_path(s).as_bytes());
        h.update([0]);
        h.update(s.kind().unwrap_or("").as_bytes());
        h.update([1]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

impl Workspace {
    /// Bring the `calls` rows up to date with the index (resolve what moved, see the module doc).
    pub fn calls_sync(&self) -> Result<Value> {
        let Some(store) = self.store.clone() else { return Ok(json!({ "resolved": 0 })) };
        let _one = self.calls.sync.lock().unwrap_or_else(|e| e.into_inner());
        let done = store.callfiles()?;
        let (cur, mut dirty, removed, moved): (HashMap<String, (String, String)>, Vec<String>, Vec<String>, Vec<String>) = {
            let ix = self.read_ix();
            // A record whose symbols are not loaded is as it was stored: its signature is the stored one.
            let cur: HashMap<String, (String, String)> = ix
                .files
                .values()
                .filter(|f| f.indexed)
                .map(|f| {
                    let sig = if f.syms_pending { done.get(&f.rel).map(|d| d.1.clone()).unwrap_or_default() } else { sig_of(f) };
                    (f.rel.clone(), (version_of(f), sig))
                })
                .collect();
            let mut dirty = Vec::new();
            let mut moved = Vec::new();
            for f in ix.files.values().filter(|f| f.indexed) {
                let now = &cur[&f.rel];
                match done.get(&f.rel) {
                    Some(was) if was == now => {}
                    Some(was) => {
                        dirty.push(f.rel.clone());
                        if was.1 != now.1 {
                            moved.push(f.rel.clone());
                        }
                    }
                    None => {
                        dirty.push(f.rel.clone());
                        moved.push(f.rel.clone());
                    }
                }
            }
            let removed: Vec<String> = done.keys().filter(|r| !cur.contains_key(*r)).cloned().collect();
            (cur, dirty, removed, moved)
        };
        if dirty.is_empty() && removed.is_empty() {
            return Ok(json!({ "resolved": 0 }));
        }
        // Files whose resolution may read what moved: those that called into it, and its importers.
        // A first build (nothing done yet) resolves everything anyway.
        if !done.is_empty() {
            let mut extra: HashSet<String> = HashSet::new();
            for rel in moved.iter().chain(removed.iter()) {
                let (rows, _) = store.calls_where_prefix("target", &format!("{rel}#"))?;
                extra.extend(rows.iter().filter_map(|r| r.get("file").and_then(Value::as_str).map(String::from)));
                // docs linking to the file itself (resolved: target; broken until it appeared: name)
                for field in ["target", "name"] {
                    let (rows, _) = store.calls_where(field, rel, None)?;
                    extra.extend(rows.iter().filter(|r| is_mention(r)).filter_map(|r| r.get("file").and_then(Value::as_str).map(String::from)));
                }
            }
            if !moved.is_empty() || !removed.is_empty() {
                self.with_edges(|edges| {
                    for rel in moved.iter().chain(removed.iter()) {
                        extra.extend(edges.importers_of(rel).iter().map(|i| i.file.clone()));
                    }
                });
            }
            let have: HashSet<String> = dirty.iter().cloned().collect();
            dirty.extend(extra.into_iter().filter(|r| !have.contains(r) && cur.contains_key(r)));
        }
        let total = dirty.len();
        // Resolving reads every file's symbols (definitions, classes, re-exports): only now are they needed.
        self.ensure_symbols()?;
        // The workspace's resolution context, once; edges are then resolved per chunk (never all held).
        let lite: Vec<FileRow> = self.read_ix().files.values().map(super::graph::file_row_lite).collect();
        let resolver = EdgeResolver::new(&lite, &EdgeAccess(self.access.clone()));
        for chunk in dirty.chunks(SYNC_CHUNK) {
            // Call sites: a freshly parsed record carries its own; the rest are read from the store.
            let need: Vec<String> = {
                let ix = self.read_ix();
                chunk.iter().filter(|r| ix.files.get(*r).is_some_and(|f| f.extra_get("references").is_none())).cloned().collect()
            };
            let need: Vec<String> = need.into_iter().filter(|r| !is_doc(r)).collect();
            let mut stored = store.references_of(&need)?;
<<<<<<< HEAD
            let batch: Vec<(String, Vec<Value>, (String, String))> = {
=======
            let mut batch: Vec<(String, Vec<Value>, (String, String))> = self.with_edges(|edges| {
>>>>>>> feat-mentions
                let ix = self.read_ix();
                // This chunk's edges, plus one hop of their targets (re-exports are followed one hop).
                let mut edges: HashMap<String, Vec<Edge>> = HashMap::new();
                for rel in chunk {
                    if let Some(f) = ix.files.get(rel) {
                        edges.insert(rel.clone(), resolver.resolve(&super::graph::file_row(f), &lite));
                    }
                }
                let hop: Vec<String> = edges.values().flatten().map(|e| e.to.clone()).filter(|t| !t.is_empty() && !edges.contains_key(t)).collect();
                for t in hop {
                    if edges.contains_key(&t) {
                        continue;
                    }
                    if let Some(f) = ix.files.get(&t) {
                        let e = resolver.resolve(&super::graph::file_row(f), &lite);
                        edges.insert(t, e);
                    }
                }
                let ctx = Ctx { files: &ix.files, edges: &edges };
                chunk
                    .iter()
                    .filter(|rel| !is_doc(rel))
                    .filter_map(|rel| {
                        let f = ix.files.get(rel)?;
                        let refs = match f.extra_get("references") {
                            Some(Value::Array(a)) => a,
                            _ => stored.remove(rel).unwrap_or_default(),
                        };
                        Some((rel.clone(), ctx.rows_of(f, refs), cur.get(rel).cloned().unwrap_or_default()))
                    })
                    .collect()
<<<<<<< HEAD
            };
=======
            });
            batch.extend(self.doc_rows(&store, chunk, &cur)?);
>>>>>>> feat-mentions
            store.calls_replace(&batch, &[])?;
        }
        store.calls_replace(&[], &removed)?;
        Ok(json!({ "resolved": total, "removed": removed.len() }))
    }

    /// The definitions a query names: `file#path`, a path, a `Class.member` suffix, or a bare name —
    /// read from the store's symbol `name` index (no symbols need to be in memory). Deduplicated
    /// (overload signatures share one `rel#path`).
    fn call_targets(&self, store: &crate::store::Store, query: &str) -> Result<Vec<(String, String, String)>> {
        let (file_hint, path) = match query.split_once('#') {
            Some((f, n)) => (Some(f).filter(|f| !f.is_empty()), n),
            None => (None, query),
        };
        let name = path.rsplit('.').next().unwrap_or(path);
        let (rows, _) = store.symbols_named(name, 5000)?;
        let all: Vec<(String, String, String)> = rows
            .iter()
            .filter_map(|r| {
                let file = r.get("file")?.as_str()?.to_string();
                let p = r.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()).or(r.get("name").and_then(Value::as_str))?.to_string();
                Some((file, p, name.to_string()))
            })
            .filter(|(f, _, _)| file_hint.map_or(true, |h| f.contains(h)))
            .collect();
        let pick = |pred: &dyn Fn(&str) -> bool| -> Vec<(String, String, String)> { all.iter().filter(|t| pred(&t.1)).cloned().collect() };
        let mut hits = pick(&|p| p == path);
        if hits.is_empty() && path.contains('.') {
            hits = pick(&|p| p.ends_with(&format!(".{path}")));
        }
        if hits.is_empty() && !path.contains('.') {
            hits = all.clone();
        }
        let mut seen = HashSet::new();
        hits.retain(|t| seen.insert(format!("{}#{}", t.0, t.1)));
        Ok(hits)
    }

    /// callers(query, { depth, includeAmbiguous, limit }): who calls the named definition(s).
    pub fn callers(&self, query: &str, o: CallersOpts) -> Result<Value> {
        if self.unindexed {
            return Err(Error::code("OKCODE_NOT_INDEXED", format!("workspace \"{}\" is not indexed — callers needs an index", self.id)));
        }
        self.ensure_open_files()?;
        let store = self.store.clone().ok_or_else(|| Error::msg("callers needs a store"))?;
        self.calls_sync()?;
        let targets = self.call_targets(&store, query)?;
        if targets.is_empty() {
            return Ok(json!({ "ok": false, "reason": format!("no symbol named \"{query}\" in this workspace") }));
        }
        let seeds: Vec<(String, String)> = targets.iter().map(|(rel, path, name)| (format!("{rel}#{path}"), name.clone())).collect();
        let w = walk_callers(&store, &seeds, o.depth, o.include_ambiguous, o.limit)?;
        let (nodes, capped, sites_total) = (w.nodes, w.capped, w.sites);
        // Name-only call sites of the target's name that could not be bound: reported, never counted as callers.
        let mut ambiguous: Vec<Value> = Vec::new();
        let mut amb_total = 0usize;
        let mut amb_cut = false;
        let mut cand_total = 0usize;
        let mut cand_cut = false;
        let mut candidates: Vec<Value> = Vec::new();
        let names: Vec<String> = {
            let mut v: Vec<String> = targets.iter().map(|t| t.2.clone()).collect();
            v.dedup();
            v
        };
        for n in &names {
            let (rows, cut) = store.calls_where("name", n, Some(CANDIDATES_COUNT))?;
            amb_cut |= cut;
            for r in expand_all(rows).into_iter().filter(|r| r.get("status").and_then(Value::as_str) == Some("ambiguous")) {
                amb_total += 1;
                if ambiguous.len() < CANDIDATES_SHOWN {
                    ambiguous.push(json!({ "file": r["file"], "line": r["line"], "caller": r["caller"], "recv": r.get("recv").cloned().unwrap_or(Value::Null) }));
                }
            }
            let (defs, cut) = store.symbols_named(n, CANDIDATES_COUNT)?;
            cand_cut |= cut;
            cand_total += defs.len();
            for d in defs.into_iter().take(CANDIDATES_SHOWN.saturating_sub(candidates.len())) {
                candidates.push(json!(format!("{}#{}", d.get("file").and_then(Value::as_str).unwrap_or(""), d.get("path").and_then(Value::as_str).or(d.get("name").and_then(Value::as_str)).unwrap_or(""))));
            }
        }
        let direct = nodes.values().filter(|n| n.depth == 1).count();
        let list: Vec<Value> = nodes
            .values()
            .map(|n| {
                json!({
                    "caller": n.caller.as_ref().map(|c| format!("{}#{c}", n.file)).unwrap_or_else(|| format!("{}#(top level)", n.file)),
                    "file": n.file,
                    "line": n.line,
                    "sites": n.sites,
                    "depth": n.depth,
                    "via": n.via,
                    "calls": n.calls,
                })
            })
            .collect();
        Ok(json!({
            "ok": true,
            "targets": targets.iter().map(|(r, p, _)| format!("{r}#{p}")).collect::<Vec<_>>(),
            "depth": o.depth,
            "total": list.len(),
            "direct": direct,
            "sites": sites_total,
            "capped": capped,
            "atLeast": if capped { json!(list.len()) } else { Value::Null },
            "callers": list,
            "ambiguous": {
                "sites": amb_total,
                "atLeast": amb_cut,
                "shown": ambiguous,
                "candidates": cand_total,
                "candidatesAtLeast": cand_cut,
                "candidatesShown": candidates,
            },
        }))
    }

    /// callees(query): what the named definition(s) call, one row per call site.
    pub fn callees(&self, query: &str) -> Result<Value> {
        if self.unindexed {
            return Err(Error::code("OKCODE_NOT_INDEXED", format!("workspace \"{}\" is not indexed — callees needs an index", self.id)));
        }
        self.ensure_open_files()?;
        let store = self.store.clone().ok_or_else(|| Error::msg("callees needs a store"))?;
        self.calls_sync()?;
        let targets = self.call_targets(&store, query)?;
        if targets.is_empty() {
            return Ok(json!({ "ok": false, "reason": format!("no symbol named \"{query}\" in this workspace") }));
        }
        let mut out: Vec<Value> = Vec::new();
        let mut by_file: HashMap<String, Vec<Value>> = HashMap::new();
        for (rel, path, _) in &targets {
            if !by_file.contains_key(rel) {
                let (rows, _) = store.calls_where("file", rel, None)?;
                by_file.insert(rel.clone(), expand_all(rows));
            }
            for r in &by_file[rel] {
                if r.get("caller").and_then(Value::as_str) != Some(path.as_str()) {
                    continue;
                }
                {
                let line = r["line"].clone();
                out.push(json!({
                    "from": format!("{rel}#{path}"),
                    "line": line,
                    "name": r["name"],
                    "recv": r.get("recv").cloned().unwrap_or(Value::Null),
                    "target": r.get("target").cloned().unwrap_or(Value::Null),
                    "status": r["status"],
                    "via": r["via"],
                }));
                }
            }
        }
        // A name nothing in the workspace defines (a builtin, a global, a library) is external, not ambiguous.
        let mut defined: HashMap<String, bool> = HashMap::new();
        for v in out.iter_mut() {
            if v["status"] != "ambiguous" {
                continue;
            }
            let n = v["name"].as_str().unwrap_or("").to_string();
            let has = match defined.get(&n) {
                Some(h) => *h,
                None => {
                    let h = !store.symbols_named(&n, 1)?.0.is_empty();
                    defined.insert(n, h);
                    h
                }
            };
            if !has {
                v["status"] = json!("external");
            }
        }
        out.sort_by_key(|v| v["line"].as_i64().unwrap_or(0));
        let resolved = out.iter().filter(|v| v["status"] == "resolved").count();
        Ok(json!({
            "ok": true,
            "targets": targets.iter().map(|(r, p, _)| format!("{r}#{p}")).collect::<Vec<_>>(),
            "total": out.len(),
            "resolved": resolved,
            "callees": out,
        }))
    }
}

/// A mention row as the answer lists it.
fn mention_out(r: &Value) -> Value {
    json!({
        "file": r["file"], "line": r["line"],
        "section": r.get("caller").cloned().unwrap_or(Value::Null),
        "text": r.get("text").cloned().unwrap_or(Value::Null),
        "target": r.get("target").cloned().unwrap_or(Value::Null),
        "via": r.get("via").cloned().unwrap_or(Value::Null),
    })
}

/// The mention rows pointing at each of `targets` (exact `target` match), deduplicated, in doc/line order.
fn mentions_of(store: &crate::store::Store, targets: &[String]) -> Result<Vec<Value>> {
    let mut seen = HashSet::new();
    let mut out: Vec<Value> = Vec::new();
    for t in targets {
        for r in store.calls_where("target", t, None)?.0.into_iter().filter(is_mention) {
            if seen.insert(format!("{}:{}:{}:{}", r["file"], r["line"], r["text"], r["via"])) {
                out.push(mention_out(&r));
            }
        }
    }
    out.sort_by(|a, b| (a["file"].as_str(), a["line"].as_i64()).cmp(&(b["file"].as_str(), b["line"].as_i64())));
    Ok(out)
}

impl Workspace {
    /// docs(query): the docs that mention a symbol (`name`, `Class.member`, `file#path`) or a file (a
    /// link or code span naming it, or a mention of any symbol in it) — with section and line.
    pub fn docs(&self, query: &str) -> Result<Value> {
        if self.unindexed {
            return Err(Error::code("OKCODE_NOT_INDEXED", format!("workspace \"{}\" is not indexed — docs needs an index", self.id)));
        }
        self.ensure_open_files()?;
        let store = self.store.clone().ok_or_else(|| Error::msg("docs needs a store"))?;
        self.calls_sync()?;
        let q = query.trim().trim_start_matches("./").to_string();
        let is_file = self.read_ix().files.get(&q).is_some_and(|f| f.indexed);
        if is_file {
            let mut list = mentions_of(&store, std::slice::from_ref(&q))?;
            let (inner, _) = store.calls_where_prefix("target", &format!("{q}#"))?;
            let mut seen: HashSet<String> = list.iter().map(|r| format!("{}:{}:{}:{}", r["file"], r["line"], r["text"], r["via"])).collect();
            list.extend(inner.iter().filter(|r| is_mention(r)).filter(|r| seen.insert(format!("{}:{}:{}:{}", r["file"], r["line"], r["text"], r["via"]))).map(mention_out));
            list.sort_by(|a, b| (a["file"].as_str(), a["line"].as_i64()).cmp(&(b["file"].as_str(), b["line"].as_i64())));
            let files: indexmap::IndexSet<&str> = list.iter().filter_map(|r| r["file"].as_str()).collect();
            return Ok(json!({ "ok": true, "targets": [q], "file": true, "total": list.len(), "files": files.len(), "docs": list, "ambiguous": [] }));
        }
        let targets = self.call_targets(&store, &q)?;
        if targets.is_empty() {
            return Ok(json!({ "ok": false, "reason": format!("no symbol or file named \"{query}\" in this workspace") }));
        }
        let keys: Vec<String> = targets.iter().map(|(r, p, _)| format!("{r}#{p}")).collect();
        let list = mentions_of(&store, &keys)?;
        // spans naming it that several definitions share: listed apart, never counted
        let mut names: Vec<String> = targets.iter().map(|t| t.2.clone()).collect();
        names.dedup();
        let mut ambiguous = Vec::new();
        for n in &names {
            let (rows, _) = store.calls_where("name", n, Some(CANDIDATES_COUNT))?;
            ambiguous.extend(rows.iter().filter(|r| is_mention(r) && r["status"] == "ambiguous").take(CANDIDATES_SHOWN).map(mention_out));
        }
        let files: indexmap::IndexSet<&str> = list.iter().filter_map(|r| r["file"].as_str()).collect();
        Ok(json!({ "ok": true, "targets": keys, "file": false, "total": list.len(), "files": files.len(), "docs": list, "ambiguous": ambiguous }))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ImpactOpts {
    /// what the changes are measured against (a git ref); default HEAD = the uncommitted changes
    pub since: Option<String>,
    /// caller hops (default 2, at most 5)
    #[serde(deserialize_with = "de_depth")]
    pub depth: usize,
    #[serde(deserialize_with = "de_cap")]
    pub limit: usize,
    /// a unified diff given directly (instead of running git)
    pub diff: Option<String>,
}
impl Default for ImpactOpts {
    fn default() -> Self {
        ImpactOpts { since: None, depth: 2, limit: 500, diff: None }
    }
}

/// A test file by the conventions of the languages okcode reads.
pub fn is_test_file(rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    let in_dir = rel.split('/').any(|d| matches!(d, "test" | "tests" | "__tests__" | "spec" | "specs" | "e2e"));
    in_dir
        || base.starts_with("test_")
        || base.ends_with("_test.go")
        || base.ends_with("_test.py")
        || [".test.", ".spec.", "_spec."].iter().any(|m| base.contains(m))
        || base.ends_with("Test.java")
        || base.ends_with("Tests.cs")
}

/// Changed line ranges per file (new-side numbering) from a unified diff with or without context.
/// A pure deletion is the line it happened at.
pub fn diff_ranges(diff: &str) -> indexmap::IndexMap<String, Vec<(i64, i64)>> {
    let mut out: indexmap::IndexMap<String, Vec<(i64, i64)>> = indexmap::IndexMap::new();
    let mut file: Option<String> = None;
    for line in diff.lines() {
        if let Some(p) = line.strip_prefix("+++ ") {
            let p = p.trim();
            file = if p == "/dev/null" { None } else { Some(p.strip_prefix("b/").unwrap_or(p).to_string()) };
            continue;
        }
        let Some(h) = line.strip_prefix("@@ ") else { continue };
        let Some(f) = &file else { continue };
        // @@ -a,b +c,d @@
        let Some(plus) = h.split_whitespace().find(|t| t.starts_with('+')) else { continue };
        let mut it = plus[1..].split(',');
        let c: i64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        let d: i64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(1);
        let (a, b) = if d == 0 { (c.max(1), c.max(1)) } else { (c, c + d - 1) };
        out.entry(f.clone()).or_default().push((a, b));
    }
    out
}

impl Workspace {
    /// impact({ since, depth, diff }): what a change touches — the symbols its changed lines are in,
    /// their callers (depth hops), and the test files among both.
    pub fn impact(&self, o: ImpactOpts) -> Result<Value> {
        if self.unindexed {
            return Err(Error::code("OKCODE_NOT_INDEXED", format!("workspace \"{}\" is not indexed — impact needs an index", self.id)));
        }
        self.ensure_open()?;
        let store = self.store.clone().ok_or_else(|| Error::msg("impact needs a store"))?;
        let since = o.since.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "HEAD".to_string());
        let diff = match &o.diff {
            Some(d) => d.clone(),
            None => {
                if !since.chars().all(|c| c.is_ascii_alphanumeric() || "-_./~^@{}".contains(c)) {
                    return Ok(json!({ "ok": false, "reason": format!("since: not a git ref: {since}") }));
                }
                let r = self.access.exec(&format!("git diff --no-color --unified=0 {since} --"));
                match r {
                    Ok(x) if x.ok => x.out,
                    Ok(x) => return Ok(json!({ "ok": false, "reason": format!("git diff {since} failed: {}", x.out.trim()) })),
                    Err(e) => return Ok(json!({ "ok": false, "reason": format!("impact needs git on the workspace (exec): {e}") })),
                }
            }
        };
        let ranges = diff_ranges(&diff);
        if ranges.is_empty() {
            return Ok(json!({ "ok": true, "since": since, "files": [], "changed": [], "impacted": [], "tests": [], "docs": [], "docFiles": [], "note": "no changes" }));
        }
        // The changed files as they are now (re-ingested if they moved), then their call rows.
        let rels: Vec<String> = ranges.keys().cloned().collect();
        self.verify(&rels, false)?;
        self.calls_sync()?;
        let mut changed: Vec<Value> = Vec::new();
        let mut seeds: Vec<(String, String)> = Vec::new();
        let mut seen_seed: HashSet<String> = HashSet::new();
        let mut files_out: Vec<Value> = Vec::new();
        {
            let ix = self.read_ix();
            for (rel, rs) in &ranges {
                let Some(f) = ix.files.get(rel) else {
                    files_out.push(json!({ "file": rel, "indexed": false }));
                    continue;
                };
                files_out.push(json!({ "file": rel, "hunks": rs.len(), "test": is_test_file(rel) }));
                for &(a, b) in rs {
                    // every symbol whose range holds a changed line: the innermost per line
                    for line in a..=b.min(a + 2000) {
                        let Some(s) = owner_of(f, line) else { continue };
                        let key = format!("{rel}#{}", sym_path(s));
                        if seen_seed.insert(key.clone()) {
                            changed.push(json!({ "symbol": key, "kind": s.kind(), "lines": format!("{}-{}", s.line_start().unwrap_or(0.0), s.line_end().unwrap_or(0.0)) }));
                            seeds.push((key, s.name().unwrap_or("").to_string()));
                        }
                    }
                }
            }
        }
        let w = walk_callers(&store, &seeds, o.depth, false, o.limit)?;
        let mut tests: indexmap::IndexSet<String> = indexmap::IndexSet::new();
        for f in &files_out {
            if f["test"] == json!(true) {
                tests.insert(f["file"].as_str().unwrap_or("").to_string());
            }
        }
        let impacted: Vec<Value> = w
            .nodes
            .values()
            .map(|n| {
                if is_test_file(&n.file) {
                    tests.insert(n.file.clone());
                }
                json!({
                    "caller": n.caller.as_ref().map(|c| format!("{}#{c}", n.file)).unwrap_or_else(|| format!("{}#(top level)", n.file)),
                    "file": n.file, "line": n.line, "depth": n.depth, "via": n.via, "calls": n.calls,
                    "test": is_test_file(&n.file),
                })
            })
            .collect();
        // docs to update: those naming a changed symbol, or linking to a changed file
        let mut doc_keys: Vec<String> = seeds.iter().map(|s| s.0.clone()).collect();
        doc_keys.extend(ranges.keys().cloned());
        let docs = mentions_of(&store, &doc_keys)?;
        let doc_files: indexmap::IndexSet<String> = docs.iter().filter_map(|r| r["file"].as_str().map(String::from)).collect();
        Ok(json!({
            "ok": true,
            "since": since,
            "docs": docs,
            "docFiles": doc_files.into_iter().collect::<Vec<_>>(),
            "depth": o.depth,
            "files": files_out,
            "changed": changed,
            "impacted": impacted,
            "tests": tests.into_iter().collect::<Vec<_>>(),
            "capped": w.capped,
            "atLeast": if w.capped { json!(w.nodes.len()) } else { Value::Null },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_hunks() {
        let d = "diff --git a/x.py b/x.py\n--- a/x.py\n+++ b/x.py\n@@ -3,0 +4,2 @@\n+a\n+b\n@@ -10 +12 @@\n-c\n+d\n@@ -20,2 +22,0 @@\n-e\n-f\n--- a/gone.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-z\n";
        let r = diff_ranges(d);
        assert_eq!(r["x.py"], vec![(4, 5), (12, 12), (22, 22)]);
        assert!(!r.contains_key("gone.py"));
    }

    #[test]
    fn test_files() {
        for t in ["tests/a.py", "a/__tests__/b.tsx", "x.test.ts", "pkg/a_test.go", "test_x.py", "FooTest.java"] {
            assert!(is_test_file(t), "{t}");
        }
        for t in ["src/a.py", "contest.py", "latest/x.ts"] {
            assert!(!is_test_file(t), "{t}");
        }
    }
}
