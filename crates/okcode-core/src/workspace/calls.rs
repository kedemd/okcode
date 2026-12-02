//! The caller index: who calls what, resolved per call site and kept in okdb.
//!
//! Each stored call site (`references` rows: name, line, receiver) is resolved against the file's own
//! symbols, its resolved imports (the edge index) and a few receiver shapes, and written as one row of
//! the `calls` type: `{ kind: "call", file, line, name, caller, target, status, via }`, indexed on
//! `target`, `file` and `name`. Nothing of it is held in memory: a query reads the rows it needs.
//! Supertypes (`class X extends Y`) share the table as `kind: "extends"` rows (caller = the subtype;
//! resolved by `resolve_type`, queried in calls_types.rs).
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
//!   - PHP `$g->run()`: `C.run` when the extractor proved `$g` still holds `new C()` there (`new`).
//!   - any other receiver: `ambiguous`; its candidates are the symbols of that name (read on demand).
//!
//! Functions passed as values (`apply(target)`) are `kind: "value"` rows: `target` like a call's, `name` =
//! `&name` (so the name index of calls is not diluted). They are never callers and never followed. Only
//! what the extractors proved by scope is bound (their facts are `bind` references whose `of` starts with
//! `=`: php.rs, pyvalues.rs, values.rs); one whose module resolves but does not prove the export is kept
//! unresolved as `target` = `rel#=name`, which nothing queries: it re-resolves this file when `rel` changes.
//!
//! Freshness: `callfiles` keeps, per file, the hash and symbol signature its rows came from. Before a
//! query (and after a sync) the files whose hash moved are resolved again, plus every file that called
//! into or imports a file whose symbols moved, added or removed.
use super::docs_links::{self, is_doc};
use super::lookup::owner_of;
use super::php_calls::{self, is_php, UNIQUE};
use super::refs::{self, Ref};
use super::Workspace;
use crate::error::{Error, Result};
use crate::record::{FileRecord, Sym};
use crate::workspace::graph::EdgeAccess;
use okcode_analysis::edges::edges::{Edge, EdgeIndex, EdgeResolver, FileRow};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub struct CallsState {
    /// serialises `calls_sync`
    sync: std::sync::Mutex<()>,
    /// the workspace itself, for the background sync
    pub(crate) me: std::sync::OnceLock<std::sync::Weak<Workspace>>,
    pub(crate) bg: Background,
}

/// Files resolved per round (a close stops a sync at a round's end).
const SYNC_CHUNK: usize = 64;
/// Rounds whose rows are written in one commit (bounds the rows alive at once: WRITE_CHUNKS × SYNC_CHUNK files).
const WRITE_CHUNKS: usize = 8;
/// Ambiguous candidates listed (the total is still counted up to `CANDIDATES_COUNT`).
const CANDIDATES_SHOWN: usize = 8;
const CANDIDATES_COUNT: usize = 200;
/// Most name-only sites one answer lists (`ambiguousLimit` above this is this).
pub(crate) const AMBIGUOUS_MAX: usize = 10_000;
pub(crate) const MAX_DEPTH: usize = 5;

fn js_truthy(v: &Value) -> bool {
    crate::record::truthy(v)
}
pub(crate) fn de_depth<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<usize, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(v.as_f64().filter(|f| *f >= 1.0).map_or(1, |f| (f as usize).min(MAX_DEPTH)))
}
pub(crate) fn de_cap<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<usize, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(v.as_f64().filter(|f| *f >= 1.0).map_or(500, |f| (f as usize).min(10_000)))
}
fn de_bool<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    Ok(js_truthy(&Value::deserialize(d)?))
}
/// How many name-only sites to list (`ambiguousLimit`): a whole number >= 0, at most `AMBIGUOUS_MAX`; anything else
/// is None (the caller's default).
fn de_amb_limit<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<usize>, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(v.as_f64().filter(|f| *f >= 0.0).map(|f| (f as usize).min(AMBIGUOUS_MAX)))
}
/// Where the listed name-only sites start (`ambiguousOffset`): a whole number >= 0, else 0.
pub(crate) fn de_offset<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<usize, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(v.as_f64().filter(|f| *f >= 0.0).map_or(0, |f| f as usize))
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
    /// name-only sites listed in `ambiguous.shown` (default 8); they are counted in `ambiguous.sites` either way
    #[serde(deserialize_with = "de_amb_limit")]
    pub ambiguous_limit: Option<usize>,
    /// the first name-only site listed (default 0): with `ambiguousLimit`, pages through them
    #[serde(deserialize_with = "de_offset")]
    pub ambiguous_offset: usize,
}
impl Default for CallersOpts {
    fn default() -> Self {
        CallersOpts { depth: 1, include_ambiguous: false, limit: 500, ambiguous_limit: None, ambiguous_offset: 0 }
    }
}

// ── resolution ───────────────────────────────────────────────────────────

/// A call's resolution: (status, via, target `rel#path`).
type Resolved = (&'static str, &'static str, Option<String>);

/// The forward edges a resolution reads: the whole index (`EdgeIndex`) or just the files at hand.
pub(crate) trait Imports {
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
    /// whether anything in the workspace defines a name (None: keep every site)
    defined: Option<&'a dyn Fn(&str) -> bool>,
    /// per file: exported name → the function it certainly is (see `exports_in`)
    exports: &'a HashMap<String, HashMap<String, String>>,
    /// per file, built when first asked: its symbols by path (`only`, `php_method`)
    index: std::cell::RefCell<HashMap<String, std::rc::Rc<PathIndex>>>,
    /// what every PHP file declares (php_calls.rs)
    php: &'a php_calls::Defs<'a>,
    /// per file, built when first asked: what each local name is bound to by its imports (`binding`)
    binds: std::cell::RefCell<HashMap<String, std::rc::Rc<Bindings>>>,
}

/// A file's import bindings: local name → (target rel or "", the imported name).
type Bindings = rustc_hash::FxHashMap<String, (String, String)>;

/// A file's symbols by path: how many share it and whether all are top-level, the first one's kind and position.
type PathIndex = rustc_hash::FxHashMap<String, (usize, bool, String, usize)>;

/// The innermost symbol on each line, for a file asked about many lines (`owner_of`, which scans).
struct Owners(Vec<usize>);
impl Owners {
    fn new(f: &FileRecord, last: i64) -> Owners {
        let mut at: Vec<(i64, usize, i64)> = Vec::new();
        for (i, s) in f.symbols.iter().enumerate() {
            if let (Some(a), Some(b)) = (s.line_start(), s.line_end()) {
                let (a, b) = (a as i64, b as i64);
                at.push((b - a, i, a));
            }
        }
        at.sort();
        let n = last.max(0) as usize + 1;
        let mut own = vec![usize::MAX; n];
        // next line not painted yet (path-compressed), so every line is painted once
        let mut next: Vec<usize> = (0..=n).collect();
        for (span, i, a) in at {
            let (lo, hi) = (a.max(0) as usize, (a + span).min(last));
            let mut l = lo.min(n);
            loop {
                let mut r = l;
                while next[r] != r {
                    next[r] = next[next[r]];
                    r = next[r];
                }
                if r >= n || r as i64 > hi {
                    break;
                }
                own[r] = i;
                next[r] = r + 1;
                l = r + 1;
            }
        }
        Owners(own)
    }
    fn of<'f>(&self, f: &'f FileRecord, line: i64) -> Option<&'f Sym> {
        let i = *self.0.get(usize::try_from(line).ok()?)?;
        f.symbols.get(i)
    }
}

/// A file's `bind` references by name.
#[derive(Default)]
struct Binds {
    /// `x = new C()`: name → (line, class)
    locals: rustc_hash::FxHashMap<String, Vec<(i64, String)>>,
    /// PHP: (`$g`, line of a `$g->…()`) → class key
    php: rustc_hash::FxHashMap<(String, i64), String>,
}

/// The `references` of one chunk file: the record's own when it carries them (read again when the record was
/// replaced since `text` was taken: a re-ingest between two index locks), else the stored ones.
fn chunk_refs<'a>(f: Option<&'a FileRecord>, text: Option<&crate::record::Json>, parsed: Option<&'a refs::Field<'a>>, stored: Option<&'a [Ref<'a>]>) -> std::borrow::Cow<'a, [Ref<'a>]> {
    use std::borrow::Cow;
    let stored = Cow::Borrowed(stored.unwrap_or(&[]));
    let Some(f) = f else { return stored };
    match (text, parsed) {
        (Some(t), Some(p)) if t.same(&f.extra) => p.as_list().map_or(stored, Cow::Borrowed),
        _ => refs::of_extra(&f.extra).list().map_or(stored, Cow::Owned),
    }
}

/// A `bind` reference that is an extractor's proven fact, not a local's class: its `of` without the `=`.
fn fact_of<'r>(r: &'r Ref) -> Option<&'r str> {
    if r.kind() != Some("bind") {
        return None;
    }
    r.of()?.strip_prefix('=')
}

/// The functions a file certainly exports, by exported name (one name exported twice is none).
fn exports_in(refs: &[Ref]) -> HashMap<String, String> {
    let mut out: HashMap<String, Option<String>> = HashMap::new();
    for r in refs {
        if let (Some(x), Some(n)) = (fact_of(r).and_then(|f| f.strip_prefix("export:")), r.name()) {
            out.entry(x.to_string()).and_modify(|e| *e = None).or_insert(Some(n.to_string()));
        }
    }
    out.into_iter().filter_map(|(k, v)| Some((k, v?))).collect()
}

fn is_top(s: &Sym) -> bool {
    s.parent().map_or(true, str::is_empty)
}
fn sym_path(s: &Sym) -> String {
    s.path().filter(|p| !p.is_empty()).or(s.name()).unwrap_or("").to_string()
}

impl<'a> Ctx<'a> {
    fn paths(&self, rel: &str) -> Option<std::rc::Rc<PathIndex>> {
        if let Some(x) = self.index.borrow().get(rel) {
            return Some(x.clone());
        }
        let mut m: PathIndex = PathIndex::default();
        for (i, s) in self.files.get(rel)?.symbols.iter().enumerate() {
            let e = m.entry(sym_path(s)).or_insert_with(|| (0, true, s.kind().unwrap_or("").to_string(), i));
            e.0 += 1;
            e.1 &= is_top(s);
        }
        let m = std::rc::Rc::new(m);
        self.index.borrow_mut().insert(rel.to_string(), m.clone());
        Some(m)
    }
    fn top_def(&self, rel: &str, name: &str) -> Option<&'a Sym> {
        let f = self.files.get(rel)?;
        // a top-level symbol's path is its name (any other shape is found by looking)
        match self.paths(rel)?.get(name) {
            Some(&(_, true, _, i)) if f.symbols[i].name() == Some(name) => Some(&f.symbols[i]),
            None if !name.contains('.') => None,
            _ => f.symbols.iter().find(|s| is_top(s) && s.name() == Some(name)),
        }
    }
    /// `class.name` in `rel` (a method or static member).
    fn member(&self, rel: &str, class: &str, name: &str) -> Option<String> {
        let want = format!("{class}.{name}");
        self.paths(rel)?.contains_key(&want).then_some(want)
    }

    /// What the local name `local` is bound to by this file's imports: Some((target rel or "" when the
    /// module did not resolve, the imported name)). `*` / module imports give the imported name `*`.
    fn binding(&self, rel: &str, local: &str) -> Option<(String, String)> {
        if let Some(b) = self.binds.borrow().get(rel) {
            return b.get(local).cloned();
        }
        let b = std::rc::Rc::new(self.bindings(rel));
        let got = b.get(local).cloned();
        self.binds.borrow_mut().insert(rel.to_string(), b);
        got
    }

    /// Every local name `binding` answers for `rel`: the first import that binds it (edges in order; within one,
    /// a named import, then the edge's own name, then a module by its base name).
    fn bindings(&self, rel: &str) -> Bindings {
        let mut m = Bindings::default();
        for e in self.edges.imports_of(rel) {
            for n in e.names.iter().flatten() {
                if let Some(l) = &n.local {
                    m.entry(l.clone()).or_insert_with(|| (e.to.clone(), n.imported.clone().unwrap_or_else(|| l.clone())));
                }
            }
            if let Some(name) = &e.name {
                m.entry(name.clone()).or_insert_with(|| (e.to.clone(), name.clone()));
            }
            // a module bound by its own name: Go `import "x/pkg"` → pkg, Python `import mod`
            let from = e.from.as_deref().unwrap_or("");
            let base = from.rsplit(['/', '.']).next().unwrap_or("");
            let module_kind = matches!(e.kind.as_deref(), Some("import") | Some("modimport"));
            if module_kind && e.names.as_ref().map_or(true, |n| n.is_empty()) && !base.is_empty() {
                m.entry(base.to_string()).or_insert_with(|| (e.to.clone(), "*".to_string()));
            }
        }
        m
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

    fn resolve(&self, f: &FileRecord, name: &str, line: i64, recv: Option<&str>, binds: &Binds, owner: Option<&Sym>) -> Resolved {
        match recv {
            Some(r) if f.lang == "php" && !r.starts_with('$') => ("ambiguous", "receiver", None),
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
                // PHP: the extractor decides per call site which class `$g` holds, or nothing does
                if f.lang == "php" {
                    let class = binds.php.get(&(r.to_string(), line));
                    return match class.and_then(|key| self.php_method(f, key, name)) {
                        Some(t) => ("resolved", "new", Some(t)),
                        None => ("ambiguous", "receiver", None),
                    };
                }
                // a class of this file
                if let Some(s) = self.top_def(&f.rel, r).filter(|s| s.kind() == Some("class")) {
                    if let Some(p) = self.member(&f.rel, &sym_path(s), name) {
                        return ("resolved", "static", Some(format!("{}#{p}", f.rel)));
                    }
                }
                // a local bound by `x = new C()` / `x = C()` earlier in the same function
                let (lo, hi) = owner.map_or((1, line), |o| (o.line_start().unwrap_or(1.0) as i64, line));
                let bound = binds.locals.get(r).into_iter().flatten().filter(|(l, _)| *l >= lo && *l <= hi).max_by_key(|(l, _)| *l);
                if let Some((_, class)) = bound {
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

    /// A supertype as written in `f` (`Base`, or `mod.Base` with `recv` = mod), resolved like a call
    /// target: a top-level type of this file (`local`), else an import binding followed to its
    /// defining file (`import`), or a module import's member (`module`).
    fn resolve_type(&self, f: &FileRecord, name: &str, recv: Option<&str>) -> Resolved {
        if let Some(m) = recv {
            return match self.binding(&f.rel, m) {
                Some((to, _)) if to.is_empty() => ("external", "module", None),
                Some((to, imported)) if imported == "*" => match self.exported(&to, name) {
                    Some((r, p)) => ("resolved", "module", Some(format!("{r}#{p}"))),
                    None => ("ambiguous", "module", None),
                },
                _ => ("ambiguous", "module", None),
            };
        }
        match self.class_seen_from(&f.rel, name) {
            Some((r, p)) => ("resolved", if r == f.rel { "local" } else { "import" }, Some(format!("{r}#{p}"))),
            None => match self.binding(&f.rel, name) {
                Some((to, _)) if to.is_empty() => ("external", "import", None),
                Some(_) => ("ambiguous", "import", None),
                None => ("ambiguous", "name", None),
            },
        }
    }

    /// The one top-level symbol `name` of `rel`, when it is a `kind`.
    fn only(&self, rel: &str, name: &str, kind: &str) -> Option<String> {
        let ix = self.paths(rel)?;
        let (n, top, k, _) = ix.get(name)?;
        (*n == 1 && *top && k == kind).then(|| name.to_string())
    }

    /// PHP: the method `name` the class itself declares; `key` = `local:C` (this file) or `use:C` (an alias).
    fn php_method(&self, f: &FileRecord, key: &str, name: &str) -> Option<String> {
        let (rel, class) = match key.split_once(':')? {
            ("local", c) => (f.rel.clone(), c.to_string()),
            ("use", alias) => {
                let mut hit: Option<(String, String)> = None;
                for e in self.edges.imports_of(&f.rel).iter().filter(|e| e.kind.as_deref() == Some("import")) {
                    for n in e.names.iter().flatten().filter(|n| n.local.as_deref() == Some(alias)) {
                        if n.imported.is_none() || e.name != n.imported {
                            continue;
                        }
                        let found = (e.to.clone(), n.imported.clone()?);
                        if hit.as_ref().is_some_and(|h| *h != found) {
                            return None;
                        }
                        hit = Some(found);
                    }
                }
                hit?
            }
            _ => return None,
        };
        let class = self.only(&rel, &class, "class")?;
        let want = format!("{class}.{name}");
        let ix = self.paths(&rel)?;
        let (n, _, k, _) = ix.get(&want)?;
        (*n == 1 && k == "method").then(|| format!("{rel}#{want}"))
    }

    /// A function passed as a value (`fact` as the extractor wrote it): (status, via, target), or None
    /// when nothing here can ever be it.
    fn resolve_value(&self, f: &FileRecord, name: &str, fact: &str, by_from: &rustc_hash::FxHashMap<&str, Vec<&Edge>>) -> Option<Resolved> {
        if fact == "fn" {
            return Some(("resolved", "local", Some(format!("{}#{}", f.rel, self.only(&f.rel, name, "function")?))));
        }
        let (via, imported, from) = match fact.strip_prefix("use:") {
            Some(x) => {
                let (i, m) = x.split_once(':')?;
                ("import", i, m)
            }
            None => ("module", name, fact.strip_prefix("mod:")?),
        };
        let mut to: Option<&str> = None;
        for e in by_from.get(from).into_iter().flatten() {
            // Python: `from pkg import name` may name a submodule (no edge name); `import m` is its own kind
            if f.lang == "python" && (via == "module") != (e.kind.as_deref() == Some("modimport")) {
                continue;
            }
            if f.lang == "python" && via == "import" && e.name.as_deref() != Some(imported) {
                continue;
            }
            if to.is_some_and(|t| t != e.to) {
                return None;
            }
            to = Some(&e.to);
        }
        let to = to?;
        let def = self.exports.get(to).and_then(|x| x.get(imported)).and_then(|d| self.only(to, d, "function"));
        Some(match def {
            Some(p) => ("resolved", via, Some(format!("{to}#{p}"))),
            None => ("unresolved", via, Some(format!("{to}#={imported}"))),
        })
    }

    /// Every link row of one file, from its call sites and supertypes (`refs`: the record's own when
    /// freshly parsed, else the stored ones).
    fn rows_of(&self, f: &FileRecord, refs: &[Ref]) -> Vec<Value> {
        let mut binds = Binds::default();
        for r in refs.iter().filter(|r| r.kind() == Some("bind")) {
            let (Some(n), Some(l), Some(of)) = (r.name(), r.line, r.of()) else { continue };
            match of.strip_prefix('=') {
                None => binds.locals.entry(n.to_string()).or_default().push((l, of.to_string())),
                Some(x) => {
                    if let Some(key) = x.strip_prefix("new:") {
                        binds.php.entry((n.to_string(), l)).or_insert_with(|| key.to_string());
                    }
                }
            }
        }
        let last = refs.iter().filter_map(|r| r.line).max().unwrap_or(0).min(10_000_000);
        let owners = Owners::new(f, last);
        // edges by specifier, for the value references
        let mut by_from: rustc_hash::FxHashMap<&str, Vec<&Edge>> = Default::default();
        for e in self.edges.imports_of(&f.rel).iter().filter(|e| !e.reexport && !e.to.is_empty()) {
            by_from.entry(e.from.as_deref().unwrap_or("")).or_default().push(e);
        }
        // One row per (kind, caller, name, target, status, via, receiver), its lines listed: a function
        // that calls the same thing many times is one row (sites = lines.len()). An `extends` row's
        // caller is the subtype.
        type Key = (&'static str, Option<String>, String, Option<String>, &'static str, &'static str, Option<String>);
        let php = (f.lang == "php").then(|| php_calls::File::new(&f.rel, refs, self.php, self.edges));
        // (insertion-ordered: the hasher decides nothing about the rows)
        let mut groups: indexmap::IndexMap<Key, Vec<i64>, rustc_hash::FxBuildHasher> = Default::default();
        for r in refs {
            let fact = fact_of(r);
            let kind = match r.kind() {
                None | Some("call") => "call",
                Some("bind") if fact.is_some_and(|x| !["new:", "export:", "in:", "q:", "php:"].iter().any(|p| x.starts_with(p))) => "value",
                Some("extends") => "extends",
                Some(_) => continue,
            };
            let (Some(name), Some(line)) = (r.name(), r.line) else { continue };
            let recv = r.recv();
            if kind == "value" {
                let fact = fact.unwrap_or("");
                let got = match &php {
                    Some(p) if fact.starts_with('g') => p.value(name, fact),
                    _ => self.resolve_value(f, name, fact, &by_from),
                };
                if let Some((st, via, t)) = got {
                    let caller = owners.of(f, line).map(sym_path);
                    groups.entry((kind, caller, format!("&{name}"), t, st, via, None)).or_default().push(line);
                }
                continue;
            }
            let (status, via, target, caller) = if kind == "extends" {
                let (st, via, t) = match &php {
                    Some(p) => p.supertype(name, r.of().unwrap_or("")),
                    None => self.resolve_type(f, name, recv),
                };
                (st, via, t, r.of().map(|of| subtype_path(f, of, line)))
            } else {
                let owner = owners.of(f, line);
                let ((st, via, t), known) = match &php {
                    // `$g->m()`: the extractor's own proof
                    Some(_) if recv.is_some_and(|r| r.starts_with('$') && r != "$this") => (self.resolve(f, name, line, recv, &binds, owner), None),
                    Some(p) => p.call(name, recv, line),
                    None => (self.resolve(f, name, line, recv, &binds, owner), None),
                };
                (st, via, t, known.or_else(|| owner.map(sym_path)))
            };
            groups.entry((kind, caller, name.to_string(), target, status, via, recv.map(String::from))).or_default().push(line);
        }
        // Sites that did not resolve are the bulk (method calls on unknown receivers): one row per
        // (kind, name, status), every site kept inside it as [line, caller, recv, via].
        let mut loose: indexmap::IndexMap<(&'static str, String, &'static str), Vec<Value>, rustc_hash::FxBuildHasher> = Default::default();
        let mut bound = Vec::new();
        for (k, lines) in groups {
            if k.4 == "resolved" || k.4 == UNIQUE || k.0 == "value" {
                bound.push((k, lines));
            } else {
                let at = loose.entry((k.0, k.2.clone(), k.4)).or_default();
                for l in lines {
                    at.push(json!([l, k.1, k.6, k.5]));
                }
            }
        }
        // A name-only site whose name NOTHING in the workspace defines (a builtin, a library method:
        // `isinstance`, `assertEqual`, `console.log`) is not stored, and is not stored later either when
        // such a name gets its first definition, until the calling file is resolved again (a known gap: the
        // name-only list of `callers` misses it). Import-bound externals are kept, and PHP functions that are
        // no builtin: a definition added later is found through the row.
        let php_fn = |name: &str, at: &[Value]| php.is_some() && !name.starts_with('$') && !php_calls::is_builtin(&name.to_ascii_lowercase()) && at.iter().any(|x| x[2].is_null());
        let mut out: Vec<Value> = loose
            .into_iter()
            .filter(|((kind, name, status), at)| *kind != "call" || *status != "ambiguous" || php_fn(name, at) || self.defined.map_or(true, |d| d(name)))
            .map(|((kind, name, status), mut at)| {
                at.sort_by_key(|x| x[0].as_i64().unwrap_or(0));
                // (built by hand: `json!` would serialize a copy of `at`)
                let mut m = Map::with_capacity(6);
                m.insert("kind".into(), json!(kind));
                m.insert("file".into(), json!(f.rel));
                m.insert("line".into(), at[0][0].clone());
                m.insert("name".into(), Value::String(name));
                m.insert("status".into(), json!(status));
                m.insert("at".into(), Value::Array(at));
                Value::Object(m)
            })
            .collect();
        out.extend(bound
            .into_iter()
            .map(|((kind, caller, name, target, status, via, recv), lines)| {
                let mut m = Map::new();
                m.insert("kind".into(), json!(kind));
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
        if let Some(p) = &php {
            out.extend(p.rows());
        }
        out
    }
}

/// The path of the type `of` declared in `f` at `line` (the innermost of that name holding the line;
/// a nested class keeps its `Outer.Inner` path).
fn subtype_path(f: &FileRecord, of: &str, line: i64) -> String {
    let holds = |s: &Sym| s.line_start().unwrap_or(0.0) as i64 <= line && line <= s.line_end().unwrap_or(f64::MAX) as i64;
    let named: Vec<&Sym> = f.symbols.iter().filter(|s| s.name() == Some(of)).collect();
    let inner = named.iter().copied().filter(|s| holds(s)).max_by_key(|s| s.line_start().unwrap_or(0.0) as i64);
    inner.or(named.first().copied()).map_or_else(|| of.to_string(), sym_path)
}

/// Whether a stored row is of `kind` (rows from before kinds existed are calls).
pub(crate) fn is_kind(r: &Value, kind: &str) -> bool {
    r.get("kind").and_then(Value::as_str).unwrap_or("call") == kind
}

/// A stored row as its sites, one record each: `{ kind, file, line, name, caller, target, status, via, recv }`.
fn expand(r: &Value) -> Vec<Value> {
    let kind = r.get("kind").cloned().unwrap_or(json!("call"));
    let file = r.get("file").cloned().unwrap_or(Value::Null);
    let name = r.get("name").cloned().unwrap_or(Value::Null);
    let status = r.get("status").cloned().unwrap_or(Value::Null);
    if let Some(at) = r.get("at").and_then(Value::as_array) {
        return at
            .iter()
            .map(|x| json!({ "kind": kind, "file": file, "line": x[0], "name": name, "caller": x[1], "target": Value::Null, "status": status, "via": x[3], "recv": x[2] }))
            .collect();
    }
    let lines: Vec<Value> = r.get("lines").and_then(Value::as_array).cloned().unwrap_or_else(|| vec![r.get("line").cloned().unwrap_or(Value::Null)]);
    lines
        .into_iter()
        .map(|l| {
            json!({
                "kind": kind, "file": file, "line": l, "name": name,
                "caller": r.get("caller").cloned().unwrap_or(Value::Null),
                "target": r.get("target").cloned().unwrap_or(Value::Null),
                "status": status,
                "via": r.get("via").cloned().unwrap_or(Value::Null),
                "recv": r.get("recv").cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

pub(crate) fn expand_all(rows: Vec<Value>) -> Vec<Value> {
    rows.iter().filter(|r| !is_mention(r)).flat_map(expand).collect()
}

/// The call sites among stored rows (the `links` table holds `extends` rows too).
pub(crate) fn expand_calls(rows: Vec<Value>) -> Vec<Value> {
    rows.iter().filter(|r| is_kind(r, "call")).flat_map(expand).collect()
}

/// A file's resolved imports as `import` rows of the link table (`target` = the imported FILE), so
/// importers and import-based labels are index lookups, never a whole-workspace edge build.
fn import_rows(rel: &str, edges: &[Edge]) -> Vec<Value> {
    // An import that resolved to no file (a package, an unresolved module) feeds neither importers
    // nor labels: not stored.
    edges
        .iter()
        .filter(|e| !e.to.is_empty())
        .map(|e| {
            let mut m = Map::new();
            m.insert("kind".into(), json!("import"));
            m.insert("file".into(), json!(rel));
            m.insert("line".into(), json!(e.line));
            if let Some(n) = e.name.as_deref().filter(|n| !n.is_empty()) {
                m.insert("name".into(), json!(n));
            }
            if !e.to.is_empty() {
                m.insert("target".into(), json!(e.to));
            }
            m.insert("status".into(), json!(if e.to.is_empty() { "external" } else { "resolved" }));
            m.insert("via".into(), json!(e.kind));
            if let Some(f) = &e.from {
                m.insert("from".into(), json!(f));
            }
            if e.reexport {
                m.insert("reexport".into(), json!(true));
            }
            if let Some(ns) = &e.names {
                m.insert("names".into(), Value::Array(ns.iter().map(|n| json!([n.local, n.imported])).collect()));
            }
            Value::Object(m)
        })
        .collect()
}

// ── what a file's imports could name ─────────────────────────────────────
//
// An import is resolved against the files there are; when one appears or goes, the importers whose
// resolution could pick it must be found without reading every file. The edge resolver records every path
// a file's resolution probes, found or not (`EdgeResolver::resolve_probed`): those are the only files whose
// coming or going can change that file's edges (configs apart, see `config_of`). Each is stored as a `want`
// row (`name` = `\\w:KEY`), KEY = `key_of_path`: the path without a source extension and without a last
// `index` / `__init__` / `mod` (so the several spellings one specifier probes are one row), or `d:DIR` for a
// Go package directory. A file is found by the same key of its own path.

// A Java / C# import probes the type, package or namespace it names (`ty:`), an okjs tag its component (`tag:`).

const JS_EXT: &[&str] = &[".d.ts", ".d.mts", ".d.cts", ".ts", ".tsx", ".mts", ".cts", ".js", ".mjs", ".cjs", ".jsx"];

fn norm_rel(dir: &str, spec: &str) -> String {
    let joined = match spec.strip_prefix('/') {
        Some(s) => s.to_string(),
        None if dir.is_empty() => spec.to_string(),
        None => format!("{dir}/{spec}"),
    };
    let mut out: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            x => out.push(x),
        }
    }
    out.join("/")
}

fn key_of_path(p: &str) -> String {
    if let Some(d) = p.strip_prefix("dir:") {
        return format!("d:{d}");
    }
    if p.starts_with("ty:") || p.starts_with("tag:") || p.starts_with("seg:") {
        return p.to_string();
    }
    let mut s = p;
    for e in JS_EXT.iter().chain(&[".py", ".php", ".phtml", ".rs"]) {
        if let Some(x) = s.strip_suffix(e) {
            s = x;
            break;
        }
    }
    for last in ["index", "__init__", "mod"] {
        if s == last {
            s = "";
        } else if let Some(x) = s.strip_suffix(last).and_then(|x| x.strip_suffix('/')) {
            s = x;
        }
    }
    let mut k = String::with_capacity(2 + s.len());
    k.push_str("p:");
    k.push_str(s);
    k
}

fn want_rows(rel: &str, probes: &[String]) -> Vec<Value> {
    let keys: std::collections::BTreeSet<String> = probes.iter().map(|p| key_of_path(p)).collect();
    keys.into_iter().map(|k| json!({ "kind": "want", "file": rel, "line": 0, "name": format!("\\w:{k}") })).collect()
}

/// The keys under which the files whose resolution probed `rel` are found.
fn keys_of_file(rel: &str) -> Vec<String> {
    let mut out = vec![key_of_path(rel)];
    if rel.ends_with(".go") {
        out.push(format!("d:{}", rel.rsplit_once('/').map_or(".", |x| x.0)));
    }
    out
}

/// Languages whose resolution has no `want` rows: a name added to a file is looked for among their calls.
const NAMED: &[&str] = &["go", "rust", "java", "csharp", "c", "cpp"];

/// A project config, by its file name: (the languages whose resolution reads it, whether only the files
/// under its own directory do).
fn config_of(rel: &str) -> Option<(&'static [&'static str], bool)> {
    match rel.rsplit('/').next().unwrap_or(rel) {
        "tsconfig.json" => Some((&["javascript", "typescript"], true)),
        "pyproject.toml" | "setup.py" => Some((&["python"], false)),
        "composer.json" => Some((&["php"], false)),
        _ => None,
    }
}

fn tsconfig(text: &str) -> Option<Value> {
    serde_json::from_str(&okcode_analysis::edges::edges::strip_jsonc(text)).ok()
}

/// What the resolver reads of a config file (an edit to anything else changes nothing).
fn config_digest(rel: &str, text: &str) -> String {
    match rel.rsplit('/').next().unwrap_or(rel) {
        "tsconfig.json" => tsconfig(text).map_or_else(String::new, |v| json!([v["compilerOptions"]["baseUrl"], v["compilerOptions"]["paths"], v["extends"]]).to_string()),
        "pyproject.toml" => String::from(if okcode_analysis::edges::edges::has_project_table(text) { "project" } else { "-" }),
        "composer.json" => serde_json::from_str::<Value>(text).map_or_else(|_| String::new(), |v| json!([v["autoload"]["psr-4"], v["autoload-dev"]["psr-4"]]).to_string()),
        _ => "present".to_string(),
    }
}

/// A Rust file's `mod x;` lines, as they are kept in its `names` row.
fn rust_mods(f: &FileRecord) -> std::collections::BTreeSet<String> {
    let row = super::graph::file_row(f);
    row.imports.iter().filter(|i| i.kind.as_deref() == Some("modpath")).flat_map(|i| i.names.iter().flatten()).filter_map(|n| n.local.as_ref()).map(|n| format!("mod {n}")).collect()
}

/// The sync's own row: what the link table can be trusted for.
#[derive(Default)]
struct State {
    /// `ok`: nothing is pending
    ok: bool,
    /// `p:*`: nothing can be trusted
    all: bool,
    /// `p:[…]`: resolved again before anything is answered
    now: HashSet<String>,
    /// `q:{p}`: resolved in the background, or by the next question that reads link rows
    later: Vec<String>,
}
impl State {
    fn of(done: &HashMap<String, (String, String)>) -> State {
        let s = done.get(SYNC_ROW).map(|d| d.0.as_str());
        match s {
            Some("ok") => State { ok: true, ..Default::default() },
            Some(x) if x.starts_with("q:") => {
                let v: Value = serde_json::from_str(&x[2..]).unwrap_or(Value::Null);
                let list = |k: &str| v[k].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect::<Vec<_>>();
                State { later: list("p"), ..Default::default() }
            }
            Some(x) => match x.strip_prefix("p:").and_then(|l| serde_json::from_str::<HashSet<String>>(l).ok()) {
                Some(now) => State { now, ..Default::default() },
                None => State { all: true, ..Default::default() },
            },
            // an unfinished first build, or an older okcode wrote here
            None => State { all: !done.is_empty(), ..Default::default() },
        }
    }
    fn write(later: &[String]) -> String {
        if later.is_empty() { "ok".into() } else { format!("q:{}", json!({ "p": later })) }
    }
}

/// How many files one step of the background relink resolves (a question waits for one step at most
/// before it takes the rest over).
fn sync_budget() -> usize {
    std::env::var("OKCODE_TEST_SYNC_BUDGET").ok().and_then(|v| v.parse().ok()).unwrap_or(500)
}

/// How much of the work one sync does.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// everything, pending work included: what a question that reads link rows needs
    All,
    /// at most this many files (a step of the background relink); the rest stays pending
    Step(usize),
}

/// The background relink: one thread at a time, stopped at a step boundary by `close`.
#[derive(Default)]
pub(crate) struct Background {
    st: std::sync::Mutex<BgState>,
}
#[derive(Default)]
struct BgState {
    handle: Option<std::thread::JoinHandle<()>>,
    /// a change came while it ran: look again before stopping
    again: bool,
    stopped: bool,
    /// this process has answered a question that reads link rows: only then is the table kept up to date
    asked: bool,
}

/// An `import` row back as the edge it was written from.
pub(crate) fn edge_of_row(r: &Value) -> Edge {
    let s = |k: &str| r.get(k).and_then(Value::as_str).map(String::from);
    Edge {
        from: s("from"),
        to: s("target").unwrap_or_default(),
        name: s("name").filter(|n| !n.is_empty()),
        line: r.get("line").and_then(Value::as_i64),
        kind: s("via"),
        reexport: r.get("reexport").and_then(Value::as_bool).unwrap_or(false),
        names: r.get("names").and_then(Value::as_array).map(|a| {
            a.iter()
                .map(|p| okcode_analysis::edges::edges::Name { local: p[0].as_str().map(String::from), imported: p[1].as_str().map(String::from) })
                .collect()
        }),
    }
}

impl Workspace {
    /// The resolved imports of `rels` from the link table (rows kept current by `calls_sync`).
    pub(crate) fn imports_from_links(&self, store: &crate::store::Store, rels: &[String]) -> Result<HashMap<String, Vec<Edge>>> {
        let mut want: Vec<String> = rels.to_vec();
        want.sort();
        want.dedup();
        Ok(store
            .import_rows_of(&want)?
            .into_iter()
            .map(|(rel, rows)| (rel, rows.iter().filter(|r| is_kind(r, "import")).map(edge_of_row).collect()))
            .collect())
    }

    /// importers(rel) from the link table: (file, line, kind, names, via) — direct importers, then one
    /// re-export hop (an importer of a file that re-exports `rel`, for that name), as the edge index does.
    pub(crate) fn importers_from_links(&self, store: &crate::store::Store, rel: &str) -> Result<Vec<(String, Option<i64>, Option<String>, Option<Vec<okcode_analysis::edges::edges::Name>>, Option<String>)>> {
        let order: HashMap<String, usize> = self.read_ix().files.keys().enumerate().map(|(i, k)| (k.clone(), i)).collect();
        let direct = |target: &str| -> Result<Vec<(String, Edge)>> {
            let (rows, _) = store.calls_where("target", target, None)?;
            let mut v: Vec<(String, Edge)> = rows
                .iter()
                .filter(|r| is_kind(r, "import"))
                .map(|r| (r.get("file").and_then(Value::as_str).unwrap_or("").to_string(), edge_of_row(r)))
                .collect();
            v.sort_by_key(|(f, e)| (order.get(f).copied().unwrap_or(usize::MAX), e.line.unwrap_or(0)));
            Ok(v)
        };
        let mut out = Vec::new();
        let mut seen: HashSet<(String, Option<i64>, Option<String>)> = HashSet::new();
        let first = direct(rel)?;
        for (f, e) in &first {
            if seen.insert((f.clone(), e.line, None)) {
                out.push((f.clone(), e.line, e.kind.clone(), e.names.clone(), None));
            }
        }
        for (f, e) in &first {
            if !e.reexport {
                continue;
            }
            for (g, imp) in direct(f)? {
                if let (Some(en), Some(names)) = (&e.name, &imp.names) {
                    if !en.is_empty() && !names.iter().any(|n| n.imported.as_deref() == Some(en)) {
                        continue;
                    }
                }
                if seen.insert((g.clone(), imp.line, Some(f.clone()))) {
                    out.push((g, imp.line, imp.kind.clone(), imp.names.clone(), Some(f.clone())));
                }
            }
        }
        Ok(out)
    }
}

/// What a file's rows were resolved FROM: its bytes and the analyser that read them (an analyser
/// upgrade re-parses without changing the hash, and must re-resolve), plus this resolver's version.
const RESOLVER_VERSION: &str = "r14";

/// A doc → code row (docs_links.rs), kept in the same table as the call rows.
pub(crate) fn is_mention(r: &Value) -> bool {
    r.get("kind").and_then(Value::as_str) == Some("mentions")
}

/// The doc → code rows of every doc of `chunk`: each doc's text read in bounded batches (each_text),
/// its mentions resolved against the index's files and the store's symbol names.
impl Workspace {
    fn doc_rows(&self, store: &crate::store::Store, chunk: &[String], cur: &HashMap<String, (String, String)>, indexed: &HashSet<String>) -> Result<Vec<(String, Vec<Value>, (String, String))>> {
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
        let has = |r: &str| indexed.contains(r);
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
fn version_of(f: &FileRecord) -> String {
    format!("{}|{}|{RESOLVER_VERSION}", f.hash.as_deref().unwrap_or(""), f.analyzer_version.as_deref().unwrap_or(""))
}

/// `version_of(f) == v`, without building the string.
fn is_version_of(v: &str, f: &FileRecord) -> bool {
    let (h, a) = (f.hash.as_deref().unwrap_or(""), f.analyzer_version.as_deref().unwrap_or(""));
    v.len() == h.len() + a.len() + RESOLVER_VERSION.len() + 2
        && v.as_bytes().starts_with(h.as_bytes())
        && v.as_bytes()[h.len()] == b'|'
        && v.as_bytes()[h.len() + 1..].starts_with(a.as_bytes())
        && v.as_bytes()[h.len() + 1 + a.len()] == b'|'
        && v.as_bytes().ends_with(RESOLVER_VERSION.as_bytes())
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
impl Node {
    fn json(&self) -> Value {
        json!({
            "caller": self.caller.as_ref().map(|c| format!("{}#{c}", self.file)).unwrap_or_else(|| format!("{}#(top level)", self.file)),
            "file": self.file, "line": self.line, "sites": self.sites, "depth": self.depth, "via": self.via, "calls": self.calls,
        })
    }
}

/// One tier of callers: key `rel#path` (`rel#` at top level) → node, breadth first.
#[derive(Default)]
pub(crate) struct Tier {
    pub nodes: indexmap::IndexMap<String, Node>,
    pub capped: bool,
    /// call sites at depth 1
    pub sites: usize,
}
impl Tier {
    fn json(&self) -> Value {
        json!({
            "total": self.nodes.len(),
            "direct": self.nodes.values().filter(|n| n.depth == 1).count(),
            "sites": self.sites,
            "capped": self.capped,
            "atLeast": if self.capped { json!(self.nodes.len()) } else { Value::Null },
            "callers": self.nodes.values().map(Node::json).collect::<Vec<_>>(),
        })
    }
}

/// The callers of some definitions, by how sure each chain of calls is. A caller is in the surest tier that
/// reaches it, and only there: `sure` (every call resolved), `unique` (at least one call bound because the
/// workspace has one definition of the name), `names` (at least one call bound by name alone; only on request).
pub(crate) struct Walk {
    pub sure: Tier,
    pub unique: Tier,
    pub names: Tier,
}

/// A call with no receiver cannot be a method's, nor one with a receiver a function's (PHP has no imports
/// that would turn one into the other).
pub(crate) fn php_mismatch(r: &Value, path: &str) -> bool {
    r["file"].as_str().is_some_and(is_php) && r["recv"].is_null() == path.contains('.')
}

/// Breadth-first over the stored call graph from `seeds` ((`rel#path`, name)). Each tier is at most `limit`
/// distinct callers; cycles end at a caller already in this or a surer tier.
pub(crate) fn walk_callers(store: &crate::store::Store, seeds: &[(String, String)], max_depth: usize, include_ambiguous: bool, limit: usize) -> Result<Walk> {
    let mut seen: HashSet<String> = seeds.iter().map(|s| s.0.clone()).collect();
    let starts = seen.clone();
    // what the next tier starts from: everything the surer ones reached, nearest first
    let mut from: Vec<(String, String, usize)> = seeds.iter().map(|(k, n)| (k.clone(), n.clone(), 0)).collect();
    let mut tiers: Vec<Tier> = Vec::new();
    // the rows into each target, read once for the three tiers (this walk only: nothing outlives it)
    let mut into: HashMap<String, Vec<Value>> = HashMap::new();
    for tier in 0..3usize {
        let mut t = Tier::default();
        if tier < 2 || include_ambiguous {
            // (key, name, depth, reached in this tier)
            from.sort_by_key(|x| x.2);
            let mut waves: Vec<Vec<(String, String, bool)>> = vec![Vec::new(); max_depth + 1];
            for (k, n, d) in &from {
                waves[(*d).min(max_depth)].push((k.clone(), n.clone(), false));
            }
            for depth in 1..=max_depth {
                let mut next: Vec<(String, String, bool)> = Vec::new();
                // the rows into the whole wave, read at once
                let mut want: Vec<String> = waves[depth - 1].iter().map(|w| w.0.clone()).filter(|k| !into.contains_key(k)).collect();
                want.sort();
                want.dedup();
                if !want.is_empty() {
                    into.extend(store.calls_into_many(&want)?);
                }
                for (key, name, own) in std::mem::take(&mut waves[depth - 1]) {
                    let path = key.split_once('#').map_or("", |x| x.1).to_string();
                    let got = match into.get(&key) {
                        Some(r) => r.clone(),
                        None => {
                            let r = store.calls_where("target", &key, None)?.0;
                            into.insert(key.clone(), r.clone());
                            r
                        }
                    };
                    let mut rows = expand_calls(got);
                    // a surer caller only brings what its own tier could not follow
                    rows.retain(|r| match r["status"].as_str() {
                        Some("resolved") => own || tier == 0,
                        Some(UNIQUE) => tier == 1 || (tier == 2 && own),
                        _ => false,
                    });
                    if tier == 2 {
                        let (named, cut) = store.calls_where("name", &name, Some(CANDIDATES_COUNT))?;
                        t.capped |= cut;
                        rows.extend(expand_calls(named).into_iter().filter(|r| r["status"] == "ambiguous" && !php_mismatch(r, &path)).map(|mut r| {
                            r["via"] = json!("name-only");
                            r
                        }));
                    }
                    for r in rows {
                        let file = r["file"].as_str().unwrap_or("").to_string();
                        let caller = r["caller"].as_str().map(String::from);
                        let ck = format!("{file}#{}", caller.as_deref().unwrap_or(""));
                        if depth == 1 {
                            t.sites += 1;
                        }
                        if let Some(n) = t.nodes.get_mut(&ck) {
                            if n.depth == depth {
                                n.sites += 1;
                            }
                            continue;
                        }
                        // in a surer tier, or where the question started (recursion is a direct call of it)
                        let start = starts.contains(&ck);
                        if tiers.iter().any(|x: &Tier| x.nodes.contains_key(&ck)) || (start && tier > 0) {
                            continue;
                        }
                        if t.nodes.len() >= limit {
                            t.capped = true;
                            continue;
                        }
                        let line = r["line"].as_i64().unwrap_or(0);
                        t.nodes.insert(ck.clone(), Node { depth, file, caller: caller.clone(), line, sites: 1, via: r["via"].as_str().unwrap_or("").to_string(), calls: key.clone() });
                        if let Some(c) = caller {
                            if seen.insert(ck.clone()) {
                                let cname = c.rsplit('.').next().unwrap_or(&c).to_string();
                                next.push((ck, cname, true));
                            }
                        }
                    }
                }
                waves[depth].extend(next);
            }
        }
        from.extend(t.nodes.iter().filter_map(|(k, n)| Some((k.clone(), n.caller.as_ref()?.rsplit('.').next()?.to_string(), n.depth))));
        tiers.push(t);
    }
    let names = tiers.pop().unwrap_or_default();
    let unique = tiers.pop().unwrap_or_default();
    let sure = tiers.pop().unwrap_or_default();
    Ok(Walk { sure, unique, names })
}

// ── a sync that survives being killed ────────────────────────────────────
//
// A relink writes many files' rows, one commit each, and each file's version says "these rows are current".
// Killed half way, some files would claim to be current against definitions that were never recorded (or,
// worse, were changed back since). So what is being relinked is written down FIRST, in one row no file can
// have (`//sync`), and that row is what says the table can be trusted:
//   `ok`        the last sync finished
//   `p:[rels]`  these files were being resolved (`p:*`: all of them): they are resolved again
//   no row      a first build that did not finish, or an okcode without this row wrote here (it drops the
//               row as a file that is gone): everything is resolved again (from the store, no file is re-read)
// One process at a time (a lock file beside the database, freed by the kernel when its holder dies).
const SYNC_ROW: &str = "//sync";
const PENDING_MAX: usize = 5000;

// The `go.mod` files the rows were resolved with: they are not indexed (no row of their own), but the
// resolver reads their module lines. `{ path: [file hash, module] }`, in a row no file can have either.
const MODS_ROW: &str = "//mods";
type Mods = std::collections::BTreeMap<String, (String, String)>;

fn mods_of(done: &HashMap<String, (String, String)>) -> Mods {
    done.get(MODS_ROW).and_then(|d| serde_json::from_str(&d.0).ok()).unwrap_or_default()
}

fn sync_state(store: &crate::store::Store, state: &str) -> Result<()> {
    store.calls_replace(&[(SYNC_ROW.to_string(), Vec::new(), (state.to_string(), String::new()))], &[], true)
}

/// Test hook: OKCODE_TEST_KILL_SYNC=n kills this process (SIGKILL) at the n-th write step of a sync. Each sync counts its
/// own steps from 0 (its state rows, the module-lines row, every written batch of rows — one per round under
/// OKCODE_TEST_SYNC_CHUNK, WRITE_CHUNKS rounds otherwise — and the removals): the first sync that reaches n dies there.
fn kill_point(n: &mut usize) {
    *n += 1;
    if std::env::var("OKCODE_TEST_KILL_SYNC").ok().and_then(|v| v.parse::<usize>().ok()) == Some(*n) {
        let _ = std::process::Command::new("kill").args(["-9", &std::process::id().to_string()]).status();
        std::process::abort();
    }
}
fn sync_chunk() -> usize {
    std::env::var("OKCODE_TEST_SYNC_CHUNK").ok().and_then(|v| v.parse().ok()).filter(|n| *n > 0).unwrap_or(SYNC_CHUNK)
}

/// Held while the link table is written. None: no lock file can be made there (then only this process's own
/// lock holds).
fn sync_lock(store: &crate::store::Store, what: &str, closing: &dyn Fn() -> bool) -> Result<Option<std::fs::File>> {
    use std::io::{Read, Seek, Write};
    let path = store.db_path().join(format!("{}.links.lock", store.env_name));
    let Ok(mut f) = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&path) else { return Ok(None) };
    let max = std::env::var("OKCODE_TEST_LOCK_WAIT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000u128);
    let t = std::time::Instant::now();
    loop {
        match f.try_lock() {
            Ok(()) => {
                // who holds it and for what, for the one that waits (best effort)
                let _ = f.set_len(0).and_then(|_| f.rewind()).and_then(|_| f.write_all(format!("process {}: {what}", std::process::id()).as_bytes()));
                return Ok(Some(f));
            }
            Err(std::fs::TryLockError::WouldBlock) if closing() => return Err(Error::code("OKCODE_CLOSED", "the workspace was closed while it waited for another process to finish its call graph")),
            // a wait on another process, not work: counted as parked on okcode's worker threads
            Err(std::fs::TryLockError::WouldBlock) if t.elapsed().as_millis() < max => crate::db::parked_sleep(std::time::Duration::from_millis(20)),
            Err(std::fs::TryLockError::WouldBlock) => {
                let mut who = String::new();
                let _ = f.rewind().and_then(|_| f.read_to_string(&mut who));
                let who = if who.is_empty() { "another process".to_string() } else { who };
                return Err(Error::code("OKCODE_BUSY", format!("the call graph of this workspace is being brought up to date by another process ({who}); waited {:.0} s for it, try again", max as f64 / 1000.0)));
            }
            Err(_) => return Ok(None),
        }
    }
}

/// The part of a file other files' resolution reads: its symbols' paths and kinds.
fn sig_of(f: &FileRecord) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    // what it re-exports is part of what it offers
    for i in f.imports.list().iter().filter(|i| i.get("reexport").and_then(Value::as_bool) == Some(true)) {
        h.update(i.get("from").and_then(Value::as_str).unwrap_or("").as_bytes());
        h.update([2]);
        h.update(i.get("names").map(Value::to_string).unwrap_or_default().as_bytes());
        h.update([3]);
    }
    if f.lang == "rust" {
        for m in rust_mods(f) {
            h.update(m.as_bytes());
            h.update([4]);
        }
    }
    for s in f.symbols.iter() {
        h.update(sym_path(s).as_bytes());
        h.update([0]);
        h.update(s.kind().unwrap_or("").as_bytes());
        h.update([1]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

impl Workspace {
    /// The `go.mod` files there are, and the hash of each as last scanned.
    fn go_mods(&self) -> std::collections::BTreeMap<String, String> {
        let ix = self.read_ix();
        ix.files
            .values()
            .filter(|f| f.rel == "go.mod" || f.rel.ends_with("/go.mod"))
            .map(|f| (f.rel.clone(), f.hash.clone().unwrap_or_else(|| format!("{}:{:?}", f.size, f.mtime))))
            .collect()
    }

    /// The files to resolve and those gone, by what the link table says it holds (`later` ones apart).
    fn sync_needed(&self, done: &HashMap<String, (String, String)>, st: &State) -> (bool, Vec<String>, Vec<String>) {
        let ix = self.read_ix();
        let stale = |f: &FileRecord| st.all || st.now.contains(&f.rel) || done.get(&f.rel).map_or(true, |d| !is_version_of(&d.0, f));
        let dirty: Vec<String> = ix.files.values().filter(|f| f.indexed && stale(f)).map(|f| f.rel.clone()).collect();
        let removed: Vec<String> = done.keys().filter(|r| *r != SYNC_ROW && *r != MODS_ROW && !ix.files.get(*r).is_some_and(|f| f.indexed)).cloned().collect();
        drop(ix);
        let mods = mods_of(done);
        let mods_moved = !mods.iter().map(|(r, m)| (r, &m.0)).eq(self.go_mods().iter());
        (!dirty.is_empty() || !removed.is_empty() || (mods_moved && !done.is_empty()) || (!st.ok && st.later.is_empty() && !done.is_empty()), dirty, removed)
    }

    /// Bring the link table fully up to date, work left pending by a background step or by another
    /// process included: every question that reads link rows calls this first. A background step running
    /// now finishes its step; this then takes the rest over.
    pub fn calls_sync(&self) -> Result<Value> {
        let r = self.sync_inner(Mode::All)?;
        self.calls.bg.st.lock().unwrap_or_else(|e| e.into_inner()).asked = true;
        Ok(r)
    }

    /// A background step runs only while it holds a guard of the close gate (None once closing); `close`
    /// waits for it, and `stop_relink` runs in `close_now`, after the gate has let the running step finish.
    fn admit(&self) -> Option<super::GateGuard<'_>> {
        if self.closing() {
            return None;
        }
        self.gate.enter()
    }

    /// `close()` has begun (a sync stops at its next chunk): set by `halt_relink` before the gate waits for
    /// the calls in flight, so a question settling the call graph ends within a chunk.
    fn closing(&self) -> bool {
        self.calls.bg.st.lock().unwrap_or_else(|e| e.into_inner()).stopped || self.gate.is_closed()
    }

    /// `close()`'s first act: no new background step, and a sync running stops at its next chunk.
    pub(crate) fn halt_relink(&self) {
        self.calls.bg.st.lock().unwrap_or_else(|e| e.into_inner()).stopped = true;
    }

    /// Relink what a change reaches, in steps, on a thread of its own (one at a time). Called after a
    /// refresh or an edit, once this process has answered a question that reads link rows (before that,
    /// and for a table that cannot be trusted or is not built, the first such question does the work).
    pub(crate) fn relink_soon(&self) {
        if self.store.is_none() || std::env::var("OKCODE_TEST_NO_BACKGROUND").is_ok() {
            return;
        }
        // test hook: exactly this many steps, here and now, leaving the rest pending
        if !self.calls.bg.st.lock().unwrap_or_else(|e| e.into_inner()).asked {
            return;
        }
        if let Some(k) = std::env::var("OKCODE_TEST_SYNC_STEPS").ok().and_then(|v| v.parse::<usize>().ok()) {
            for _ in 0..k {
                let _ = self.sync_inner(Mode::Step(sync_budget()));
            }
            return;
        }
        let Some(me) = self.calls.me.get().cloned() else { return };
        let mut g = self.calls.bg.st.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped || !g.asked {
            return;
        }
        if g.handle.as_ref().is_some_and(|h| !h.is_finished()) {
            g.again = true;
            return;
        }
        if let Some(h) = g.handle.take() {
            let _ = h.join();
        }
        g.again = false;
        let h = std::thread::Builder::new().name("okcode-relink".into()).spawn(move || loop {
            let Some(ws) = me.upgrade() else { return };
            let Some(_in) = ws.admit() else { return };
            let fresh = ws.store.as_ref().map_or(true, |st| st.callfiles().map_or(true, |d| d.is_empty()));
            // a step that resolved nothing ends it (what is left stays pending for the next question)
            let more = !fresh && ws.sync_inner(Mode::Step(sync_budget())).map_or(false, |r| r["resolved"].as_u64().unwrap_or(0) > 0);
            if !more {
                let mut g = ws.calls.bg.st.lock().unwrap_or_else(|e| e.into_inner());
                if !std::mem::take(&mut g.again) {
                    return;
                }
            }
        });
        g.handle = h.ok();
    }

    /// After a scan: a call graph never built is built whole, now, on the background thread (`call_graph_at_scan`), so
    /// the first call-graph question finds it done; one arriving meanwhile waits on the sync lock and does the rest.
    /// `close()` stops it at its next chunk (`halt_relink`); the next question does what it had not (a table that
    /// cannot be trusted at all, as an interrupted first build or an older okcode leaves it, stays the first
    /// question's). Once built, later changes are relinked in the background (as after a question).
    pub(crate) fn build_calls_soon(&self) {
        if !self.opts.call_graph_at_scan || std::env::var("OKCODE_TEST_NO_BACKGROUND").is_ok() {
            return;
        }
        let Some(store) = self.store.as_ref() else { return };
        let never_built = store.callfiles_empty().unwrap_or(false);
        if !never_built || !self.read_ix().files.values().any(|f| f.indexed) {
            return;
        }
        let Some(me) = self.calls.me.get().cloned() else { return };
        let mut g = self.calls.bg.st.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped || g.handle.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        if let Some(h) = g.handle.take() {
            let _ = h.join();
        }
        let h = std::thread::Builder::new().name("okcode-callgraph".into()).spawn(move || {
            let Some(ws) = me.upgrade() else { return };
            let Some(_in) = ws.admit() else { return };
            if ws.sync_inner(Mode::All).is_ok() {
                ws.calls.bg.st.lock().unwrap_or_else(|e| e.into_inner()).asked = true;
            }
        });
        g.handle = h.ok();
    }

    /// Stop the background relink at its next step boundary and wait for it (`close`). What it had not
    /// done stays pending in the link table's own row, for the next question or the next process.
    pub(crate) fn stop_relink(&self) {
        let h = {
            let mut g = self.calls.bg.st.lock().unwrap_or_else(|e| e.into_inner());
            g.stopped = true;
            g.handle.take()
        };
        if let Some(h) = h {
            let _ = h.join();
        }
    }

    /// One sync, of everything or of one step.
    fn sync_inner(&self, mode: Mode) -> Result<Value> {
        let later = mode == Mode::All;
        let Some(store) = self.store.clone() else { return Ok(json!({ "resolved": 0 })) };
        // (another thread's sync, which waits on the db: parked while waiting for it)
        let _one = crate::db::parked(|| self.calls.sync.lock().unwrap_or_else(|e| e.into_inner()));
        {
            let done = store.callfiles()?;
            crate::trace_mark("calls: callfiles read");
            let st = State::of(&done);
            // (a step also takes pending work over; nothing else is pending-only work)
            if !self.sync_needed(&done, &st).0 && st.later.is_empty() {
                return Ok(json!({ "resolved": 0, "pending": 0 }));
            }
        }
        let what = if store.callfiles()?.is_empty() { "first build of the call graph" } else { "updating the call graph" };
        let _all = sync_lock(&store, what, &|| self.closing())?;
        let mut done = store.callfiles()?;
        let st = State::of(&done);
        // what every PHP file being resolved declares (filled below, before any is resolved)
        let mut php = php_calls::Defs::default();
        // What needs resolving is decided by VERSION alone (bytes, analyser, resolver): no symbols are
        // needed for that, and a store whose rows were written before its symbols were loaded is not
        // mistaken for a store whose every file moved.
        // (what an unfinished sync was resolving is dirty whatever its versions say)
        let (mut needed, mut dirty, removed) = self.sync_needed(&done, &st);
        let mut pending: Vec<String> = st.later.clone();
        // A step takes a share of what changed (the rest is still out of date by its version, found
        // again by the next step), and of what is pending. One that cannot be trusted at all is done whole.
        let mut cap = usize::MAX;
        if let Mode::Step(n) = mode {
            // A table that cannot be trusted at all (no row of its own, `p:*`), a first build, or a change
            // too large to list: not for the background. The first question that needs it does it whole.
            if st.all || done.is_empty() || dirty.len() >= PENDING_MAX {
                return Ok(json!({ "resolved": 0, "pending": st.later.len() }));
            }
            {
                cap = n.max(1);
                dirty.truncate(cap);
                if dirty.is_empty() && removed.is_empty() && !pending.is_empty() {
                    let take = pending.len().min(cap);
                    let ix = self.read_ix();
                    let now: Vec<String> = pending.drain(..take).filter(|r| ix.files.get(r).is_some_and(|f| f.indexed)).collect();
                    drop(ix);
                    dirty.extend(now);
                    needed = true;
                }
            }
        }
        if !needed && (!later || st.later.is_empty()) {
            return Ok(json!({ "resolved": 0, "pending": st.later.len() }));
        }
        let mut step = 0usize;
        done.remove(SYNC_ROW);
        // the module lines as they are now (read only when a go.mod changed)
        let mods_was = mods_of(&done);
        done.remove(MODS_ROW);
        let mods_seen = self.go_mods();
        let mods_moved = !mods_was.iter().map(|(r, m)| (r, &m.0)).eq(mods_seen.iter());
        let mods_now: Mods = if mods_moved {
            use okcode_analysis::edges::packages::Access as _;
            let got = EdgeAccess(self.access.clone()).read(&mods_seen.keys().cloned().collect::<Vec<_>>());
            mods_seen.iter().map(|(r, h)| (r.clone(), (h.clone(), got.get(r).and_then(|b| okcode_analysis::edges::edges::go_module_name(&String::from_utf8_lossy(b))).unwrap_or_default()))).collect()
        } else {
            mods_was.clone()
        };
        // Until this says otherwise the table is not to be trusted at all, even by what follows here.
        if dirty.len() >= PENDING_MAX || done.is_empty() {
            sync_state(&store, "p:*")?;
            kill_point(&mut step);
        }
        let trace = std::env::var("OKCODE_TRACE_SYNC").is_ok();
        let t0 = std::time::Instant::now();
        let mut ph: Vec<(&str, f64)> = Vec::new();
        let mut lap = { let mut last = std::time::Instant::now(); move || { let d = last.elapsed().as_secs_f64(); last = std::time::Instant::now(); d } };
        // The files being resolved need their symbols (signatures, definitions) and imports: just theirs.
        self.ensure_file_symbols(&dirty)?;
        self.ensure_file_deps(&dirty)?;
        ph.push(("symbols", lap()));
        // The signature of each file being resolved, now that its symbols are here. A file "moved" when
        // its symbols differ from what its rows were resolved against (new files too; an unknown stored
        // signature — rows written by an older okcode — counts as unchanged: the version decides those).
        let mut cur: HashMap<String, (String, String)> = HashMap::new();
        let mut moved: Vec<String> = Vec::new();
        {
            let ix = self.read_ix();
            for rel in &dirty {
                let Some(f) = ix.files.get(rel) else { continue };
                let sig = sig_of(f);
                match done.get(rel) {
                    None => moved.push(rel.clone()),
                    Some(d) if !d.1.is_empty() && d.1 != sig => moved.push(rel.clone()),
                    _ => {}
                }
                cur.insert(rel.clone(), (version_of(f), sig));
            }
        }
        // What the PHP files being resolved declare: known before any call is bound (a later file may hold
        // the second definition of a name an earlier one calls).
        let php_dirty: Vec<String> = {
            let ix = self.read_ix();
            dirty.iter().filter(|r| ix.files.get(*r).is_some_and(|f| f.lang == "php")).cloned().collect()
        };
        let mut php_tables: Vec<(String, std::collections::BTreeMap<String, Vec<String>>)> = Vec::new();
        for chunk in php_dirty.chunks(SYNC_CHUNK) {
            let texts: Vec<(&String, crate::record::Json)> = {
                let ix = self.read_ix();
                chunk.iter().filter_map(|r| Some((r, ix.files.get(r)?.extra.clone()))).collect()
            };
            let fresh: HashMap<&str, Vec<Ref>> = texts.iter().filter_map(|(r, t)| Some((r.as_str(), refs::of_extra(t).list()?))).collect();
            let need: Vec<String> = chunk.iter().filter(|r| !fresh.contains_key(r.as_str())).cloned().collect();
            let got = store.references_of(&need)?;
            for rel in chunk {
                let stored;
                let refs = match fresh.get(rel.as_str()) {
                    Some(l) => l.as_slice(),
                    None => {
                        stored = got.get(rel).map(|v| refs::of_values(v)).unwrap_or_default();
                        stored.as_slice()
                    }
                };
                let t = php_calls::Table::of(rel, refs);
                php.add(&t);
                if !done.is_empty() {
                    php_tables.push((rel.clone(), t.content()));
                }
            }
        }
        php.fresh_files = php_dirty.iter().cloned().chain(removed.iter().cloned()).collect();
        php.store = (!done.is_empty()).then_some(&*store);
        // Files whose resolution may read what changed, found through the link table's indexes (no edge
        // index is built). Not when everything is being resolved anyway (a first build, an upgrade).
        let n_indexed = self.read_ix().files.values().filter(|f| f.indexed).count();
        if !done.is_empty() && dirty.len() < n_indexed {
            let mut extra: indexmap::IndexSet<String> = indexmap::IndexSet::new();
            let files_of = |rows: &[Value], kind: Option<&str>| -> Vec<String> {
                rows.iter().filter(|r| kind.map_or(true, |k| is_kind(r, k))).filter_map(|r| r["file"].as_str().map(String::from)).collect()
            };
            // A file can stop (or start) proving an export while its symbols stay the same: files holding a
            // value reference into a file whose bytes changed resolve again. (An analyser upgrade brings
            // every file of the language here by itself.)
            let analyser = |v: &str| v.split_once('|').map(|x| x.1.to_string());
            let moved_set: HashSet<&String> = moved.iter().collect();
            let edited: Vec<&String> = dirty
                .iter()
                .filter(|r| !moved_set.contains(r))
                .filter(|r| matches!((done.get(*r), cur.get(*r)), (Some(d), Some(c)) if analyser(&d.0) == analyser(&c.0)))
                .collect();
            for rel in edited {
                let (rows, _) = store.calls_where_prefix("target", &format!("{rel}#"))?;
                extra.extend(files_of(&rows, Some("value")));
            }
            // Files that appeared or went: the importers whose specifiers could name them, resolved or not.
            let came: Vec<&String> = moved.iter().filter(|r| !done.contains_key(*r)).chain(removed.iter()).collect();
            let ts_files: Vec<String> = self.read_ix().files.keys().filter(|r| r.rsplit('/').next() == Some("tsconfig.json")).cloned().collect();
            let mut texts: HashMap<String, String> = HashMap::new();
            let text = |rels: &[String], texts: &mut HashMap<String, String>| {
                let want: Vec<String> = rels.iter().filter(|r| !texts.contains_key(*r)).cloned().collect();
                if !want.is_empty() {
                    use okcode_analysis::edges::packages::Access as _;
                    for (k, v) in EdgeAccess(self.access.clone()).read(&want) {
                        texts.insert(k, String::from_utf8_lossy(&v).into_owned());
                    }
                }
            };
            let mut reached: indexmap::IndexSet<String> = indexmap::IndexSet::new();
            let mut keys: std::collections::BTreeSet<String> = came.iter().flat_map(|r| keys_of_file(r)).collect();
            {
                let ix = self.read_ix();
                // types, packages, namespaces and components a file offers now (what it offered before is
                // found through the rows targeting it)
                for f in moved.iter().filter_map(|r| ix.files.get(r)) {
                    keys.extend(okcode_analysis::edges::edges::symbol_probes(&super::graph::file_row(f)).iter().map(|p| key_of_path(p)));
                }
            }
            // a Rust file whose `mod` lines changed: what hangs under it moved in or out of its crate
            for rel in moved.iter().filter(|r| r.ends_with(".rs")) {
                let old: Option<std::collections::BTreeSet<String>> = store
                    .calls_where("name", &format!("\\n:{rel}"), None)?
                    .0
                    .iter()
                    .find(|r| is_kind(r, "names"))
                    .map(|r| r["d"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).filter(|n| n.starts_with("mod ")).map(String::from).collect());
                let new = self.read_ix().files.get(rel).map(rust_mods).unwrap_or_default();
                if old.map_or(true, |o| o != new) {
                    keys.extend(keys_of_file(rel));
                }
            }
            // the names new Python files put directly under a root (a superset of the roots: every directory
            // that holds a project file or is a package root)
            if came.iter().any(|r| r.ends_with(".py")) {
                let ix = self.read_ix();
                let rels: Vec<&str> = ix.files.keys().map(String::as_str).collect();
                let mut roots: HashSet<String> = okcode_analysis::edges::edges::set_roots(&rels).0.into_iter().collect();
                roots.insert(String::new());
                roots.extend(rels.iter().filter(|r| matches!(r.rsplit('/').next(), Some("pyproject.toml" | "setup.py"))).map(|r| r.rsplit_once('/').map_or(String::new(), |x| x.0.to_string())));
                for r in &came {
                    keys.extend(okcode_analysis::edges::edges::py_first_names(r, &|d| roots.contains(d)).into_iter().map(|n| format!("seg:{n}")));
                }
            }
            // A module line that came, went, changed or moved: the Go files importing under that module.
            if mods_now != mods_was {
                let pairs = |m: &Mods| m.iter().map(|(r, x)| (r.clone(), x.1.clone())).collect::<std::collections::BTreeSet<_>>();
                let (a, b) = (pairs(&mods_was), pairs(&mods_now));
                let names: HashSet<String> = a.symmetric_difference(&b).map(|x| x.1.clone()).filter(|n| !n.is_empty()).collect();
                if !names.is_empty() {
                    let go: Vec<String> = self.read_ix().files.values().filter(|f| f.lang == "go" && f.indexed).map(|f| f.rel.clone()).collect();
                    self.ensure_file_deps(&go)?;
                    let ix = self.read_ix();
                    let under = |from: &str| names.iter().any(|n| from == n || from.strip_prefix(n.as_str()).is_some_and(|x| x.starts_with('/')));
                    reached.extend(go.into_iter().filter(|r| ix.files.get(r).is_some_and(|f| f.imports.list().iter().any(|i| i.get("from").and_then(Value::as_str).is_some_and(under)))));
                }
            }
            for k in keys {
                let (rows, _) = store.calls_where("name", &format!("\\w:{k}"), None)?;
                reached.extend(files_of(&rows, Some("want")));
            }
            extra.extend(reached.iter().cloned());
            // A file re-resolved because its imports may name another file now, or one that changed: if it
            // re-exports, what it hands on may have changed, so its importers relink too.
            {
                let mut look: Vec<String> = reached.iter().cloned().collect();
                look.extend(dirty.iter().cloned());
                self.ensure_file_deps(&look)?;
                let reexports: Vec<String> = {
                    let ix = self.read_ix();
                    look.into_iter().filter(|r| ix.files.get(r).is_some_and(|f| f.imports.list().iter().any(|i| i.get("reexport").and_then(Value::as_bool) == Some(true)))).collect()
                };
                for r in reexports {
                    let (rows, _) = store.calls_where("target", &r, None)?;
                    extra.extend(files_of(&rows, Some("import")));
                }
            }
            // Project configs: only an edit to what the resolver reads, and only over what it governs.
            let mut scopes: Vec<(&'static [&'static str], Option<String>)> = Vec::new();
            let configs: Vec<&String> = dirty.iter().chain(removed.iter()).filter(|r| config_of(r).is_some()).collect();
            if !configs.is_empty() {
                let present: Vec<String> = configs.iter().filter(|r| !removed.contains(r)).map(|r| r.to_string()).collect();
                text(&present, &mut texts);
            }
            for rel in configs {
                let (langs, under) = config_of(rel).unwrap_or((&[], false));
                let old = store.calls_where("name", &format!("\\c:{rel}"), None)?.0.iter().find(|r| is_kind(r, "cfg")).and_then(|r| r["d"].as_str().map(String::from));
                let new = texts.get(rel.as_str()).map(|t| config_digest(rel, t));
                if old == new {
                    continue;
                }
                let dir = rel.rsplit_once('/').map_or(String::new(), |x| x.0.to_string());
                if under {
                    scopes.push((langs, Some(dir.clone())));
                    // the tsconfigs that extend it, at any depth
                    text(&ts_files, &mut texts);
                    let parent_of = |t: &String| -> Option<String> {
                        let tdir = t.rsplit_once('/').map_or("", |x| x.0);
                        let e = texts.get(t).and_then(|x| tsconfig(x)).and_then(|v| v["extends"].as_str().map(String::from)).filter(|e| e.starts_with('.'))?;
                        Some(norm_rel(tdir, &if e.ends_with(".json") { e } else { format!("{e}.json") }))
                    };
                    let mut reach: HashSet<String> = HashSet::from([rel.to_string()]);
                    loop {
                        let more: Vec<&String> = ts_files.iter().filter(|t| !reach.contains(*t) && parent_of(t).is_some_and(|p| reach.contains(&p))).collect();
                        if more.is_empty() {
                            break;
                        }
                        for t in more {
                            scopes.push((langs, Some(t.rsplit_once('/').map_or(String::new(), |x| x.0.to_string()))));
                            reach.insert(t.clone());
                        }
                    }
                } else {
                    scopes.push((langs, None));
                }
            }
            // What resolution reads of the set of files: Python source roots, C include directories.
            if !came.is_empty() {
                let ix = self.read_ix();
                let new: HashSet<&str> = came.iter().map(|r| r.as_str()).collect();
                let now: Vec<&str> = ix.files.keys().map(String::as_str).collect();
                let mut was: Vec<&str> = now.iter().copied().filter(|r| !new.contains(r)).chain(removed.iter().map(String::as_str)).collect();
                // (index order is path order but for what this process added: compare in path order)
                let mut now = now;
                now.sort_unstable();
                was.sort_unstable();
                was.dedup();
                let (a, b) = (okcode_analysis::edges::edges::set_roots(&was), okcode_analysis::edges::edges::set_roots(&now));
                if a.0 != b.0 {
                    scopes.push((&["python"], None));
                }
                if a.1 != b.1 {
                    scopes.push((&["c", "cpp"], None));
                }
            }
            if !scopes.is_empty() {
                let ix = self.read_ix();
                for f in ix.files.values().filter(|f| f.indexed) {
                    let hit = scopes.iter().any(|(langs, dir)| langs.contains(&f.lang.as_str()) && dir.as_ref().map_or(true, |d| d.is_empty() || f.rel.starts_with(&format!("{d}/"))));
                    if hit {
                        extra.insert(f.rel.clone());
                    }
                }
            }
            // A file whose symbols or re-exports changed, or that came or went: whoever imports it, whoever
            // calls into it, the docs naming it; and one re-export hop (a file re-exporting it, and its
            // importers: `export *` hands on what changed).
            for rel in moved.iter().chain(removed.iter()) {
                let (rows, _) = store.calls_where("target", rel, None)?;
                let imports: Vec<&Value> = rows.iter().filter(|r| is_kind(r, "import")).collect();
                for r in &imports {
                    let Some(file) = r["file"].as_str() else { continue };
                    extra.insert(file.to_string());
                    if r["reexport"] == true {
                        let (rows, _) = store.calls_where("target", file, None)?;
                        extra.extend(files_of(&rows, Some("import")));
                    }
                }
                let (rows, _) = store.calls_where_prefix("target", &format!("{rel}#"))?;
                extra.extend(files_of(&rows, None));
                for field in ["target", "name"] {
                    let (rows, _) = store.calls_where(field, rel, None)?;
                    extra.extend(rows.iter().filter(|r| is_mention(r)).filter_map(|r| r["file"].as_str().map(String::from)));
                }
            }
            // Languages without `want` rows: a name a file now defines (and did not), among their calls bound
            // through an import, a module or a class receiver that did not resolve.
            let named: Vec<&String> = {
                let ix = self.read_ix();
                moved.iter().filter(|r| ix.files.get(*r).is_some_and(|f| NAMED.contains(&f.lang.as_str()))).collect()
            };
            for rel in named {
                let old: HashSet<String> = store.calls_where("name", &format!("\\n:{rel}"), None)?.0.iter().filter(|r| is_kind(r, "names")).flat_map(|r| r["d"].as_array().cloned().unwrap_or_default()).filter_map(|v| v.as_str().map(String::from)).collect();
                let new: Vec<String> = self.read_ix().files.get(rel).map(|f| f.symbols.iter().filter_map(|s| s.name().map(String::from)).collect()).unwrap_or_default();
                for n in new.iter().filter(|n| !old.contains(*n)).collect::<HashSet<_>>() {
                    let (rows, _) = store.calls_where("name", n, None)?;
                    let through = |r: &&Value| {
                        is_kind(r, "call") && r["status"] != "resolved" && r["at"].as_array().is_some_and(|at| at.iter().any(|x| matches!(x[3].as_str(), Some("import" | "module" | "static"))))
                    };
                    extra.extend(rows.iter().filter(through).filter_map(|r| r["file"].as_str().map(String::from)));
                }
            }
            // PHP names: the files whose answers depended on a definition that came, went or changed.
            let gone: Vec<&String> = removed.iter().filter(|r| is_php(r)).collect();
            let n_php = self.read_ix().files.values().filter(|f| f.lang == "php" && f.indexed).count();
            if php_dirty.len() < n_php || !gone.is_empty() {
                let mut changed: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> = Default::default();
                for (rel, new) in &php_tables {
                    let old = php_calls::stored_content(&store.calls_where("file", rel, None)?.0);
                    php_calls::changed_names(&old, new, &mut changed);
                }
                for rel in gone {
                    let old = php_calls::stored_content(&store.calls_where("file", rel, None)?.0);
                    php_calls::changed_names(&old, &Default::default(), &mut changed);
                }
                extra.extend(php_calls::dependents(&store, &changed)?);
            }
            let have: HashSet<String> = dirty.iter().cloned().collect();
            let mut extra: Vec<String> = extra.into_iter().filter(|r| !have.contains(r)).collect();
            {
                let ix = self.read_ix();
                extra.retain(|r| ix.files.get(r).is_some_and(|f| f.indexed));
            }
            // within the step; the rest is pending
            let room = cap.saturating_sub(dirty.len());
            if extra.len() > room {
                pending.extend(extra.split_off(room));
            }
            self.ensure_file_symbols(&extra)?;
            self.ensure_file_deps(&extra)?;
            let ix = self.read_ix();
            for r in extra {
                if let Some(f) = ix.files.get(&r) {
                    cur.insert(r.clone(), (version_of(f), sig_of(f)));
                    dirty.push(r);
                }
            }
        }
        // the pending files, when asked for them now
        if later {
            let ix = self.read_ix();
            let have: HashSet<String> = dirty.iter().cloned().collect();
            let now: Vec<String> = std::mem::take(&mut pending).into_iter().filter(|r| !have.contains(r) && ix.files.get(r).is_some_and(|f| f.indexed)).collect();
            drop(ix);
            self.ensure_file_symbols(&now)?;
            self.ensure_file_deps(&now)?;
            let ix = self.read_ix();
            for r in now {
                if let Some(f) = ix.files.get(&r) {
                    cur.insert(r.clone(), (version_of(f), sig_of(f)));
                    dirty.push(r);
                }
            }
        }
        {
            let have: HashSet<&String> = dirty.iter().collect();
            pending.retain(|r| !have.contains(r));
            pending.sort();
            pending.dedup();
        }
        let total = dirty.len();
        if total < PENDING_MAX && !done.is_empty() {
            // what is being resolved, and what stays pending, until both are done
            let mut all: Vec<String> = dirty.clone();
            all.extend(pending.iter().cloned());
            sync_state(&store, &State::write(&all))?;
            kill_point(&mut step);
        } else if !done.is_empty() {
            sync_state(&store, "p:*")?;
        }
        // (what the new module lines reach is listed above: from here they are the ones resolved with)
        if mods_moved {
            store.calls_replace(&[(MODS_ROW.to_string(), Vec::new(), (json!(mods_now).to_string(), String::new()))], &[], true)?;
            kill_point(&mut step);
        }
        ph.push(("plan", lap()));
        // The workspace's resolution context, once; edges are then resolved per chunk (never all held).
        // Edge resolution reads symbols only for Java/C# type indexes and okjs components: load just those.
        let typed: Vec<String> = self
            .read_ix()
            .files
            .values()
            .filter(|f| f.lang == "java" || f.lang == "csharp" || okcode_analysis::okjs::matches(&f.rel))
            .map(|f| f.rel.clone())
            .collect();
        self.ensure_file_symbols(&typed)?;
        // The resolver's context keeps Rust files' imports (their `mod` lines map modules): load just those.
        let rust: Vec<String> = self.read_ix().files.values().filter(|f| f.lang == "rust").map(|f| f.rel.clone()).collect();
        self.ensure_file_deps(&rust)?;
        // In path order: where the order of files decides (Python roots, a type defined twice), a file this
        // process just added must count as it will in the next one.
        let mut lite: Vec<FileRow> = self.read_ix().files.values().map(super::graph::file_row_lite).collect();
        lite.sort_by(|a, b| a.rel.cmp(&b.rel));
        let resolver = EdgeResolver::new(&lite, &EdgeAccess(self.access.clone()));
        ph.push(("resolver", lap()));
        // "Does anything here define this name?" — the store's symbol-name index, each name asked once.
        // A large build reads every name once (a set of names, no symbols); a small one asks per name.
        let all_names: Option<HashSet<String>> = if dirty.len() > 1000 { Some(store.symbol_names()?) } else { None };
        ph.push(("names", lap()));
        let known: std::cell::RefCell<HashMap<String, bool>> = std::cell::RefCell::new(HashMap::new());
        let defined = |name: &str| -> bool {
            if let Some(all) = &all_names {
                return all.contains(name);
            }
            if let Some(&k) = known.borrow().get(name) {
                return k;
            }
            let k = store.symbols_named(name, 1).map(|(r, _)| !r.is_empty()).unwrap_or(true);
            known.borrow_mut().insert(name.to_string(), k);
            k
        };
        // Resolved edges, kept across chunks (hub files are imported by nearly every chunk), bounded.
        let mut edge_cache: HashMap<String, Vec<Edge>> = HashMap::new();
        // what each of those resolutions probed (its `want` rows)
        let mut probe_cache: HashMap<String, Vec<String>> = HashMap::new();
        // What each file certainly exports as a function (read once per file that a value comes from).
        let mut exports: HashMap<String, HashMap<String, String>> = HashMap::new();
        let first_build = done.is_empty();
        let (mut t_refs, mut t_edges, mut t_rows, mut t_docs, mut t_write) = (0.0, 0.0, 0.0, 0.0, 0.0);
        let listed = total < PENDING_MAX && !done.is_empty();
        // the indexed files, for the docs' link lookups: a snapshot, not the index guard (the lookup queries the
        // store, a db round trip that may need the JS thread, which may itself be waiting for the index lock)
        let indexed: HashSet<String> = self.read_ix().files.iter().filter(|(_, f)| f.indexed).map(|(r, _)| r.clone()).collect();
        // Rows are written WRITE_CHUNKS resolution chunks at a time (fewer, larger commits); a stop writes what it has
        // first. The test hooks that count chunks (OKCODE_TEST_SYNC_CHUNK, OKCODE_TEST_KILL_SYNC) write every chunk.
        let write_every = if std::env::var("OKCODE_TEST_SYNC_CHUNK").is_ok() { 1 } else { WRITE_CHUNKS };
        let mut unwritten: Vec<(String, Vec<Value>, (String, String))> = Vec::new();
        let mut held = 0usize;
        for (ci, chunk) in dirty.chunks(sync_chunk()).enumerate() {
            // `close()`: stop here; what this sync had not reached stays pending (or, a table that cannot be
            // trusted at all, keeps saying so). A question gets a clear error; the next one does the rest.
            if ci > 0 && self.closing() {
                if held > 0 {
                    store.calls_replace_owned(std::mem::take(&mut unwritten), &[], first_build)?;
                    kill_point(&mut step);
                }
                if listed {
                    let mut rest: Vec<String> = dirty[ci * sync_chunk()..].to_vec();
                    rest.extend(pending.iter().cloned());
                    sync_state(&store, &State::write(&rest))?;
                }
                if trace {
                    eprintln!("calls_sync {} files, stopped by close", ci * sync_chunk());
                }
                return match mode {
                    Mode::Step(_) => Ok(json!({ "resolved": 0, "pending": total - ci * sync_chunk() + pending.len(), "stopped": true })),
                    Mode::All => Err(Error::code("OKCODE_CLOSED", format!("workspace \"{}\" was closed while its call graph was being brought up to date; the next question does the rest", self.id))),
                };
            }
            if let Some(ms) = std::env::var("OKCODE_TEST_CHUNK_DELAY_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            lap();
            // Call sites: a freshly parsed record carries its own; the rest are read from the store.
            // (each record's extra text, kept so the references read from it stay borrowed from it)
            let fresh_texts: HashMap<String, crate::record::Json> = {
                let ix = self.read_ix();
                chunk.iter().filter_map(|r| Some((r.clone(), ix.files.get(r)?.extra.clone()))).collect()
            };
            let fresh_refs: HashMap<&str, refs::Field> = fresh_texts.iter().map(|(r, t)| (r.as_str(), refs::of_extra(t))).collect();
            let need: Vec<String> = chunk.iter().filter(|r| fresh_refs.get(r.as_str()).is_some_and(|x| *x == refs::Field::Absent)).cloned().collect();
            let need: Vec<String> = need.into_iter().filter(|r| !is_doc(r)).collect();
            let stored_values = store.references_of(&need)?;
            let stored: HashMap<&str, Vec<Ref>> = stored_values.iter().map(|(r, v)| (r.as_str(), refs::of_values(v))).collect();
            self.ensure_file_deps(chunk)?;
            // the import targets these files resolve to need their imports too (one re-export hop)
            {
                // (each chunk file resolved once, here; the pass below reads it from the cache)
                if edge_cache.len() > 8192 {
                    edge_cache.clear();
                    probe_cache.clear();
                }
                let mut hop: Vec<String> = Vec::new();
                {
                    let ix = self.read_ix();
                    for r in chunk {
                        // a file resolved by an earlier chunk still brings its targets here
                        if let Some(e) = edge_cache.get(r) {
                            hop.extend(e.iter().map(|x| x.to.clone()).filter(|t| !t.is_empty()));
                            continue;
                        }
                        if let Some(f) = ix.files.get(r) {
                            let (e, probes) = resolver.resolve_probed(&super::graph::file_row(f), &lite);
                            hop.extend(e.iter().map(|x| x.to.clone()).filter(|t| !t.is_empty()));
                            edge_cache.insert(r.clone(), e);
                            probe_cache.insert(r.clone(), probes);
                        }
                    }
                }
                hop.retain(|t| !edge_cache.contains_key(t));
                hop.sort();
                hop.dedup();
                self.ensure_file_deps(&hop)?;
            }
            let cfg_texts: HashMap<String, String> = {
                let want: Vec<String> = chunk.iter().filter(|r| config_of(r).is_some()).cloned().collect();
                use okcode_analysis::edges::packages::Access as _;
                if want.is_empty() { HashMap::new() } else { EdgeAccess(self.access.clone()).read(&want).into_iter().map(|(k, v)| (k, String::from_utf8_lossy(&v).into_owned())).collect() }
            };
            t_refs += lap();
            let mut batch: Vec<(String, Vec<Value>, (String, String))> = {
                let ix = self.read_ix();
                // This chunk's edges, plus one hop of their targets (re-exports are followed one hop).
                let mut edges: HashMap<String, Vec<Edge>> = HashMap::new();
                let mut get = |rel: &str, edges: &mut HashMap<String, Vec<Edge>>| {
                    if edges.contains_key(rel) {
                        return;
                    }
                    if let Some(e) = edge_cache.get(rel) {
                        edges.insert(rel.to_string(), e.clone());
                    } else if let Some(f) = ix.files.get(rel) {
                        let (e, probes) = resolver.resolve_probed(&super::graph::file_row(f), &lite);
                        edge_cache.insert(rel.to_string(), e.clone());
                        probe_cache.insert(rel.to_string(), probes);
                        edges.insert(rel.to_string(), e);
                    }
                };
                for rel in chunk {
                    get(rel, &mut edges);
                }
                let hop: Vec<String> = edges.values().flatten().map(|e| e.to.clone()).filter(|t| !t.is_empty() && !edges.contains_key(t)).collect();
                for t in hop {
                    get(&t, &mut edges);
                }
                t_edges += lap();
                // Resolution reads the symbols of these files and the files they import from.
                let mut need: Vec<String> = edges.keys().cloned().collect();
                need.extend(edges.values().flatten().map(|e| e.to.clone()).filter(|t| !t.is_empty()));
                // Where this chunk's value references come from: those files' proven exports.
                let mut from: HashSet<String> = HashSet::new();
                for rel in chunk {
                    let refs = chunk_refs(ix.files.get(rel), fresh_texts.get(rel), fresh_refs.get(rel.as_str()), stored.get(rel.as_str()).map(Vec::as_slice));
                    let mods: HashSet<&str> = refs.iter().filter_map(fact_of).filter_map(|x| x.strip_prefix("mod:").or_else(|| x.strip_prefix("use:")?.split_once(':').map(|p| p.1))).collect();
                    if mods.is_empty() {
                        continue;
                    }
                    from.extend(edges.get(rel).into_iter().flatten().filter(|e| !e.to.is_empty() && e.from.as_deref().is_some_and(|m| mods.contains(m))).map(|e| e.to.clone()).filter(|t| !exports.contains_key(t)));
                }
                let mut unread: Vec<String> = Vec::new();
                for t in from {
                    match ix.files.get(&t).and_then(|f| refs::of_extra(&f.extra).list()) {
                        Some(a) => {
                            exports.insert(t, exports_in(&a));
                        }
                        None => unread.push(t),
                    }
                }
                drop(ix);
                let got = store.references_of(&unread)?;
                for t in unread {
                    let e = got.get(&t).map(|a| exports_in(&refs::of_values(a))).unwrap_or_default();
                    exports.insert(t, e);
                }
                self.ensure_file_symbols(&need)?;
                let ix = self.read_ix();
                let ctx = Ctx { files: &ix.files, edges: &edges, defined: Some(&defined), exports: &exports, index: Default::default(), binds: Default::default(), php: &php };
                let out = chunk
                    .iter()
                    .filter(|rel| !is_doc(rel))
                    .filter_map(|rel| {
                        let f = ix.files.get(rel)?;
                        let refs = chunk_refs(Some(f), fresh_texts.get(rel), fresh_refs.get(rel.as_str()), stored.get(rel.as_str()).map(Vec::as_slice));
                        let mut rows = ctx.rows_of(f, &refs);
                        rows.extend(import_rows(rel, edges.get(rel).map(Vec::as_slice).unwrap_or(&[])));
                        rows.extend(want_rows(rel, probe_cache.get(rel).map(Vec::as_slice).unwrap_or(&[])));
                        if let Some(t) = cfg_texts.get(rel.as_str()) {
                            rows.push(json!({ "kind": "cfg", "file": rel, "line": 0, "name": format!("\\c:{rel}"), "d": config_digest(rel, t) }));
                        }
                        if NAMED.contains(&f.lang.as_str()) {
                            let mods = rust_mods(f);
                            let mut n: Vec<&str> = f.symbols.iter().filter_map(|s| s.name()).chain(mods.iter().map(String::as_str)).collect();
                            n.sort();
                            n.dedup();
                            rows.push(json!({ "kind": "names", "file": rel, "line": 0, "name": format!("\\n:{rel}"), "d": n }));
                        }
                        Some((rel.clone(), rows, cur.get(rel).cloned().unwrap_or_default()))
                    })
                    .collect();
                t_rows += lap();
                out
            };
            batch.extend(self.doc_rows(&store, chunk, &cur, &indexed)?);
            t_docs += lap();
            unwritten.extend(batch);
            held += 1;
            if held >= write_every || (ci + 1) * sync_chunk() >= dirty.len() {
                store.calls_replace_owned(std::mem::take(&mut unwritten), &[], first_build)?;
                held = 0;
                t_write += lap();
                kill_point(&mut step);
            }
        }
        store.calls_replace(&[], &removed, false)?;
        kill_point(&mut step);
        sync_state(&store, &State::write(&pending))?;
        if trace {
            ph.extend([("refs", t_refs), ("edges", t_edges), ("rows", t_rows), ("docs", t_docs), ("write", t_write)]);
            eprintln!("calls_sync {} files in {:.1}s: {}", total, t0.elapsed().as_secs_f64(), ph.iter().map(|(k, v)| format!("{k}={v:.1}")).collect::<Vec<_>>().join(" "));
        }
        Ok(json!({ "resolved": total, "removed": removed.len(), "pending": pending.len() }))
    }

    /// The definitions a query names: `file#path`, a path, a `Class.member` suffix, or a bare name —
    /// read from the store's symbol `name` index (no symbols need to be in memory). Deduplicated
    /// (overload signatures share one `rel#path`).
    pub(crate) fn call_targets(&self, store: &crate::store::Store, query: &str) -> Result<Vec<(String, String, String)>> {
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
        crate::trace_mark("callers: call graph checked");
        let targets = self.call_targets(&store, query)?;
        crate::trace_mark("callers: targets");
        if targets.is_empty() {
            return Ok(json!({ "ok": false, "reason": format!("no symbol named \"{query}\" in this workspace") }));
        }
        let seeds: Vec<(String, String)> = targets.iter().map(|(rel, path, name)| (format!("{rel}#{path}"), name.clone())).collect();
        let w = walk_callers(&store, &seeds, o.depth, o.include_ambiguous, o.limit)?;
        crate::trace_mark("callers: walked");
        let (nodes, capped, sites_total) = (&w.sure.nodes, w.sure.capped, w.sure.sites);
        // Name-only call sites of the target's name that could not be bound: reported, never counted as callers.
        let mut ambiguous: Vec<Value> = Vec::new();
        let amb_limit = o.ambiguous_limit.unwrap_or(CANDIDATES_SHOWN);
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
            let paths: Vec<&str> = targets.iter().filter(|t| t.2 == *n).map(|t| t.1.as_str()).collect();
            for r in expand_calls(rows).into_iter().filter(|r| r["status"] == "ambiguous" && !paths.iter().all(|p| php_mismatch(r, p))) {
                amb_total += 1;
                if amb_total > o.ambiguous_offset && ambiguous.len() < amb_limit {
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
        let list: Vec<Value> = nodes.values().map(Node::json).collect();
        let mut out = json!({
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
        });
        // Bound because the workspace has one definition of the name (PHP): its own group, never counted above.
        out["uniqueName"] = w.unique.json();
        if o.include_ambiguous {
            out["nameOnly"] = w.names.json();
        }
        // Where the target is passed as a value: not calls, not counted above, not followed.
        let (mut values, mut unique_values): (Vec<Value>, Vec<Value>) = Default::default();
        let mut sites_of = [0usize; 2];
        for (key, _) in &seeds {
            for row in store.calls_where("target", key, None)?.0.iter().filter(|r| is_kind(r, "value")) {
                let unique = row["status"] == UNIQUE;
                sites_of[usize::from(unique)] += row.get("lines").and_then(Value::as_array).map_or(1, Vec::len);
                let values = if unique { &mut unique_values } else { &mut values };
                let file = row["file"].as_str().unwrap_or("");
                values.push(json!({
                    "kind": "value reference",
                    "from": format!("{file}#{}", row.get("caller").and_then(Value::as_str).unwrap_or("(top level)")),
                    "file": file,
                    "line": row["line"],
                    "sites": row.get("lines").and_then(Value::as_array).map_or(1, Vec::len),
                    "via": row["via"],
                    "target": key,
                }));
            }
        }
        let group = |mut v: Vec<Value>, sites: usize| {
            v.sort_by(|a, b| (a["file"].as_str(), a["line"].as_i64()).cmp(&(b["file"].as_str(), b["line"].as_i64())));
            let total = v.len();
            v.truncate(o.limit);
            json!({ "total": total, "sites": sites, "capped": v.len() < total, "list": v })
        };
        out["valueReferences"] = group(values, sites_of[0]);
        if !unique_values.is_empty() {
            out["valueReferences"]["uniqueName"] = group(unique_values, sites_of[1]);
        }
        // A method's overrides in subtypes: a call through the base type may land in any of them.
        if let Some(ov) = self.overrides_for(&store, query)? {
            out["overrides"] = json!(ov);
        }
        Ok(out)
    }

    /// callees(query): what the named definition(s) call, one row per call site.
    pub fn callees(&self, query: &str) -> Result<Value> {
        if self.unindexed {
            return Err(Error::code("OKCODE_NOT_INDEXED", format!("workspace \"{}\" is not indexed — callees needs an index", self.id)));
        }
        let __t = std::time::Instant::now();
        self.ensure_open_files()?;
        if std::env::var("OKCODE_TRACE_OPEN").is_ok() { eprintln!("TRACE {} {:.3}s", "open_files", __t.elapsed().as_secs_f64()); }
        let __t = std::time::Instant::now();
        let store = self.store.clone().ok_or_else(|| Error::msg("callees needs a store"))?;
        self.calls_sync()?;
        if std::env::var("OKCODE_TRACE_OPEN").is_ok() { eprintln!("TRACE {} {:.3}s", "calls_sync", __t.elapsed().as_secs_f64()); }
        let targets = self.call_targets(&store, query)?;
        if targets.is_empty() {
            return Ok(json!({ "ok": false, "reason": format!("no symbol named \"{query}\" in this workspace") }));
        }
        let mut out: Vec<Value> = Vec::new();
        let mut by_file: HashMap<String, Vec<Value>> = HashMap::new();
        for (rel, path, _) in &targets {
            if !by_file.contains_key(rel) {
                let (rows, _) = store.calls_where("file", rel, None)?;
                by_file.insert(rel.clone(), expand_calls(rows));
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
            "uniqueName": out.iter().filter(|v| v["status"] == UNIQUE).count(),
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
pub(crate) fn mentions_of(store: &crate::store::Store, targets: &[String]) -> Result<Vec<Value>> {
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
        let out = json!({ "ok": true, "targets": keys, "file": false, "total": list.len(), "files": files.len(), "docs": list, "ambiguous": ambiguous });
        Ok(out)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ImpactOpts {
    /// one definition instead of a change (impact_symbol.rs)
    pub symbol: Option<String>,
    /// what the changes are measured against (a git ref); default HEAD = the uncommitted changes
    pub since: Option<String>,
    /// caller hops (default 2, at most 5)
    #[serde(deserialize_with = "de_depth")]
    pub depth: usize,
    #[serde(deserialize_with = "de_cap")]
    pub limit: usize,
    /// a unified diff given directly (instead of running git)
    pub diff: Option<String>,
    /// impact of a symbol: name-only sites listed in `nameOnly.shown` (default 100; all are counted)
    #[serde(deserialize_with = "de_amb_limit")]
    pub ambiguous_limit: Option<usize>,
    /// impact of a symbol: the first name-only site listed (default 0)
    #[serde(deserialize_with = "de_offset")]
    pub ambiguous_offset: usize,
}
impl Default for ImpactOpts {
    fn default() -> Self {
        ImpactOpts { symbol: None, since: None, depth: 2, limit: 500, diff: None, ambiguous_limit: None, ambiguous_offset: 0 }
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
    /// With `symbol`: what changing that one definition touches.
    pub fn impact(&self, mut o: ImpactOpts) -> Result<Value> {
        if let Some(q) = o.symbol.take().filter(|q| !q.trim().is_empty()) {
            return self.impact_symbol(&q, o);
        }
        if self.unindexed {
            return Err(Error::code("OKCODE_NOT_INDEXED", format!("workspace \"{}\" is not indexed — impact needs an index", self.id)));
        }
        self.ensure_open_files()?;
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
        self.ensure_file_symbols(&rels)?;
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
        let Walk { sure: w, unique, .. } = walk_callers(&store, &seeds, o.depth, false, o.limit)?;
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
            "uniqueName": {
                "impacted": unique.nodes.values().map(|n| { let mut v = n.json(); v["test"] = json!(is_test_file(&n.file)); v }).collect::<Vec<_>>(),
                "tests": unique.nodes.values().filter(|n| is_test_file(&n.file)).map(|n| n.file.clone()).collect::<indexmap::IndexSet<_>>().into_iter().collect::<Vec<_>>(),
                "capped": unique.capped,
            },
            "capped": w.capped,
            "atLeast": if w.capped { json!(w.nodes.len()) } else { Value::Null },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_version_of_is_the_string() {
        let vals = [None, Some(""), Some("a"), Some("|"), Some("ab|c"), Some("r14"), Some("A1B2")];
        let mut stored: Vec<String> = vec!["".into(), "|".into(), "||".into(), "||r14".into(), "r14".into(), "a||r14".into(), "a|r14|r14".into()];
        for h in vals {
            for a in vals {
                let f = FileRecord { hash: h.map(String::from), analyzer_version: a.map(String::from), ..Default::default() };
                stored.push(version_of(&f));
                stored.push(format!("{}x", version_of(&f)));
                stored.push(version_of(&f).replacen('|', "/", 1));
            }
        }
        for h in vals {
            for a in vals {
                let f = FileRecord { hash: h.map(String::from), analyzer_version: a.map(String::from), ..Default::default() };
                for v in &stored {
                    assert_eq!(is_version_of(v, &f), *v == version_of(&f), "{v:?} {h:?} {a:?}");
                }
            }
        }
    }

    fn refs_in(f: &FileRecord) -> Vec<Value> {
        match f.extra_get("references") {
            Some(Value::Array(a)) => a,
            _ => Vec::new(),
        }
    }

    /// The `extends` rows of every file of a small workspace, as `subtype → target|(status)`.
    fn extends_rows(files: &[(&str, &str)]) -> Vec<String> {
        rows_of_kind(files, "extends")
    }

    /// The rows of one kind, as `file#caller → target|(status)`.
    fn rows_of_kind(files: &[(&str, &str)], kind: &str) -> Vec<String> {
        rows_of_kind_with(files, kind, false)
    }
    fn rows_of_kind_with(files: &[(&str, &str)], kind: &str, via: bool) -> Vec<String> {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("okcode-types-{}-{n}", std::process::id()));
        let mut ix: indexmap::IndexMap<String, FileRecord> = indexmap::IndexMap::new();
        for (rel, text) in files {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            let mut v = okcode_analysis::extract(rel, Some(text));
            v["lang"] = json!(okcode_analysis::lang_of(rel));
            ix.insert(rel.to_string(), FileRecord::from_value(rel, v));
        }
        let access = okcode_analysis::access::local_fs::LocalFs::new(&dir).unwrap();
        let mut edges = EdgeIndex::new(EdgeAccess(std::sync::Arc::new(access)));
        let rows: Vec<_> = ix.values().map(crate::workspace::graph::file_row).collect();
        edges.ensure(&rows, 1);
        let exports: HashMap<String, HashMap<String, String>> = ix.values().map(|f| (f.rel.clone(), exports_in(&refs::of_values(&refs_in(f))))).collect();
        let mut php = php_calls::Defs::default();
        for f in ix.values().filter(|f| f.lang == "php") {
            php.add(&php_calls::Table::of(&f.rel, &refs::of_values(&refs_in(f))));
        }
        let ctx = Ctx { files: &ix, edges: &edges, defined: None, exports: &exports, index: Default::default(), binds: Default::default(), php: &php };
        let mut out = Vec::new();
        for f in ix.values() {
            for r in expand_all(ctx.rows_of(f, &refs::of_values(&refs_in(f)))).into_iter().filter(|r| r["kind"] == kind) {
                let to = r["target"].as_str().map_or_else(|| format!("({})", r["status"].as_str().unwrap_or("")), String::from);
                let v = r["via"].as_str().unwrap_or("");
                assert_eq!(r["status"] == UNIQUE, r["target"].is_string() && v.starts_with(UNIQUE), "{r}");
                let say = if via { format!(" [{v}]") } else { String::new() };
                out.push(format!("{}#{} → {to}{say}", r["file"].as_str().unwrap(), r["caller"].as_str().unwrap_or("")));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        out.sort();
        out
    }

    #[test]
    fn extends_typescript_and_js() {
        let got = extends_rows(&[
            ("src/base.ts", "export class Base { save() {} }\nexport interface Thing {}\n"),
            ("src/sub.ts", "import { Base, Thing } from './base';\nexport class Sub extends Base implements Thing { save() {} }\ninterface More extends Thing {}\nclass Err extends Error {}\n"),
            ("src/plain.js", "import { Base } from './base';\nclass J extends Base {}\nclass K extends J {}\n"),
        ]);
        assert_eq!(
            got,
            [
                "src/plain.js#J → src/base.ts#Base",
                "src/plain.js#K → src/plain.js#J",
                "src/sub.ts#Err → (ambiguous)",
                "src/sub.ts#More → src/base.ts#Thing",
                "src/sub.ts#Sub → src/base.ts#Base",
                "src/sub.ts#Sub → src/base.ts#Thing",
            ]
        );
    }

    #[test]
    fn extends_python() {
        let got = extends_rows(&[
            ("pkg/base.py", "class Base:\n    pass\n"),
            ("pkg/sub.py", "from pkg.base import Base\nimport pkg.base as b\nclass Sub(Base):\n    pass\nclass Other(b.Base, Sub):\n    pass\n"),
        ]);
        assert!(got.contains(&"pkg/sub.py#Sub → pkg/base.py#Base".to_string()), "{got:?}");
        assert!(got.contains(&"pkg/sub.py#Other → pkg/sub.py#Sub".to_string()), "{got:?}");
    }

    #[test]
    fn extends_java_csharp_php() {
        let java = extends_rows(&[("A.java", "class Base {}\ninterface I {}\nclass A extends Base implements I {}\n")]);
        assert_eq!(java, ["A.java#A → A.java#Base", "A.java#A → A.java#I"]);
        let cs = extends_rows(&[("A.cs", "class Base {}\ninterface IThing {}\nclass A : Base, IThing {}\n")]);
        assert_eq!(cs, ["A.cs#A → A.cs#Base", "A.cs#A → A.cs#IThing"]);
        let php = extends_rows(&[("a.php", "<?php\nclass Base {}\ninterface I {}\nclass A extends Base implements I {}\n")]);
        assert_eq!(php, ["a.php#A → a.php#Base", "a.php#A → a.php#I"]);
    }

    /// `target` of every resolved row of `kind`, as `file#caller → target`.
    fn bound(files: &[(&str, &str)], kind: &str) -> Vec<String> {
        rows_of_kind(files, kind).into_iter().filter(|r| !r.ends_with(')') && !r.contains("#=")).collect()
    }

    /// Every bound row of `kind`, as `file#caller → target [via]`, after checking a tier never says `resolved`.
    fn php_rows(files: &[(&str, &str)], kind: &str) -> Vec<String> {
        rows_of_kind_with(files, kind, true).into_iter().filter(|r| !r.contains("→ (")).collect()
    }

    #[test]
    fn php_global_functions() {
        let one = |files: &[(&str, &str)]| php_rows(files, "call");
        let call = ("b.php", "<?php\nfunction t() {\n  wp_uniq();\n}\n");
        assert_eq!(one(&[("a.php", "<?php\nfunction wp_uniq() {}\n"), call]), ["b.php#t → a.php#wp_uniq [unique-name]"]);
        // required by the caller itself
        assert_eq!(one(&[("a.php", "<?php\nfunction wp_uniq() {}\n"), ("b.php", "<?php\nrequire __DIR__ . '/a.php';\nfunction t() {\n  wp_uniq();\n}\n")]), ["b.php#t → a.php#wp_uniq [require]"]);
        // guarded: pluggable, function_exists, inside a function
        for d in ["if (!function_exists('wp_uniq')) {\n  function wp_uniq() {}\n}", "if (!function_exists('wp_uniq')) :\n  function wp_uniq() {}\nendif;"] {
            assert_eq!(one(&[("a.php", &format!("<?php\n{d}\n")), call]), ["b.php#t → a.php#wp_uniq [unique-name-guarded]"], "{d}");
            assert_eq!(one(&[("a.php", &format!("<?php\n{d}\nfunction t() {{\n  wp_uniq();\n}}\n"))]), ["a.php#t → a.php#wp_uniq [unique-name-guarded]"], "same file: {d}");
            assert_eq!(one(&[("a.php", &format!("<?php\n{d}\n")), ("c.php", "<?php\nfunction wp_uniq() {}\n"), call]), Vec::<String>::new(), "two");
        }
        assert_eq!(one(&[("a.php", "<?php\nfunction make() {\n  function wp_uniq() {}\n}\n"), call]), ["b.php#t → a.php#make.wp_uniq [unique-name-guarded]"]);
        // two definitions, in any letter case, in any file
        for other in ["function wp_uniq() {}", "function WP_UNIQ() {}", "if ($x) { function wp_uniq() {} }"] {
            assert_eq!(one(&[("a.php", "<?php\nfunction wp_uniq() {}\n"), ("lib/copy.php", &format!("<?php\n{other}\n")), call]), Vec::<String>::new(), "{other}");
        }
        // ... but a file's own unconditional one is its own
        assert_eq!(one(&[("a.php", "<?php\nfunction wp_uniq() {}\n"), ("b.php", "<?php\nfunction wp_uniq() {}\nfunction t() {\n  wp_uniq();\n}\n")]), ["b.php#t → b.php#wp_uniq [local]"]);
        // not a function: a method, a class, a constant, another case, a builtin, a variable, a namespace's
        for (def, body) in [
            ("class C { function wp_uniq() {} }", "wp_uniq();"),
            ("class wp_uniq {}", "wp_uniq();"),
            ("define('wp_uniq', 1);", "wp_uniq();"),
            ("function wp_uniq() {}", "WP_Uniq();"),
            ("function strlen() {}", "strlen('x');"),
            ("function wp_uniq() {}", "$wp_uniq();"),
            ("namespace N;\nfunction wp_uniq() {}", "wp_uniq();"),
            ("namespace N;\nfunction wp_uniq() {}", "\\wp_uniq();"),
            ("function wp_uniq() {}", "N\\wp_uniq();"),
            ("function wp_uniq() {}", "$x->wp_uniq(); X::wp_uniq(); $this->wp_uniq();"),
            ("namespace A;\nfunction wp_uniq() {}\nnamespace B;\nfunction wp_uniq() {}", "wp_uniq();"),
        ] {
            assert_eq!(one(&[("a.php", &format!("<?php\n{def}\n")), ("b.php", &format!("<?php\nfunction t() {{\n  {body}\n}}\n"))]), Vec::<String>::new(), "{def} / {body}");
        }
        // namespaces
        let ns = |defs: &[(&str, &str)], body: &str| {
            let mut v: Vec<(&str, &str)> = defs.to_vec();
            v.push(("b.php", body));
            one(&v)
        };
        let g = ("a.php", "<?php\nfunction f() {}\n");
        let n = ("n.php", "<?php\nnamespace N;\nfunction f() {}\n");
        assert_eq!(ns(&[g], "<?php\nnamespace N;\nfunction t() {\n  f();\n}\n"), ["b.php#t → a.php#f [unique-name]"], "falls back");
        assert_eq!(ns(&[g, n], "<?php\nnamespace N;\nfunction t() {\n  f();\n}\n"), ["b.php#t → n.php#f [unique-name]"]);
        assert_eq!(ns(&[g, n], "<?php\nnamespace N;\nfunction t() {\n  \\f();\n}\n"), ["b.php#t → a.php#f [unique-name]"]);
        assert_eq!(ns(&[g, n], "<?php\nnamespace M;\nuse function N\\f as q;\nfunction t() {\n  q();\n  \\N\\f();\n}\n"), ["b.php#t → n.php#f [unique-name]", "b.php#t → n.php#f [unique-name]"]);
        assert_eq!(ns(&[g, ("n.php", "<?php\nnamespace N;\nif ($x) { function f() {} }\nfunction f() {}\n")], "<?php\nnamespace N;\nfunction t() {\n  f();\n}\n"), Vec::<String>::new(), "N has two: not the global one either");
        assert_eq!(ns(&[g], "<?php\nnamespace A;\nfunction t() {\n  f();\n}\nnamespace B;\nfunction u() {\n  f();\n}\n"), Vec::<String>::new(), "several namespaces");
        assert_eq!(ns(&[g], "<?php\nfunction t() {\n  f(); \\N\\f();\n}\n"), Vec::<String>::new(), "one line, two meanings");
    }

    #[test]
    fn php_methods() {
        let one = |files: &[(&str, &str)]| php_rows(files, "call");
        let c = |head: &str, more: &str, body: &str| format!("<?php\n{head} {{\n  {more}\n  function t() {{\n    {body}\n  }}\n}}\n");
        for (call, via) in [("$this->step()", "this"), ("self::step()", "self"), ("static::step()", "late-bound"), ("C::step()", "static"), ("\\C::step()", "static")] {
            for vis in ["private", "public", "protected", "final public", "private static"] {
                assert_eq!(one(&[("a.php", &c("class C", &format!("{vis} function step() {{}}"), &format!("{call};")))]), [format!("a.php#C.t → a.php#C.step [{}]", if via == "late-bound" && (vis.contains("private") || vis.contains("final")) { "static" } else { via })], "{call} {vis}");
            }
        }
        // the whole class on one line: the caller is still the method
        assert_eq!(one(&[("a.php", "<?php\nclass C { function t() { $this->step(); } function step() {} }\n")]), ["a.php#C.t → a.php#C.step [this]"]);
        assert_eq!(one(&[("a.php", &c("enum C", "function step() {}", "$this->step();"))]), ["a.php#C.t → a.php#C.step [this]"]);
        // a conditional class is still the class its body is in
        assert_eq!(one(&[("a.php", "<?php\nif (!class_exists('C')) {\n  class C {\n    function t() {\n      $this->step();\n    }\n    function step() {}\n  }\n}\n"), ("b.php", "<?php\nclass C {\n  function step() {}\n}\n")]), ["a.php#C.t → a.php#C.step [this]"]);
        // parents
        let p = "<?php\nclass P {\n  function step() {}\n  private function own() {}\n}\n";
        for call in ["$this->step()", "self::step()", "static::step()", "parent::step()", "P::step()"] {
            let got = one(&[("p.php", p), ("a.php", &c("class C extends P", "", &format!("{call};")))]);
            let via = if call.starts_with("static") { "unique-name-late-bound" } else { "unique-name" };
            assert_eq!(got, [format!("a.php#C.t → p.php#P.step [{via}]")], "{call}");
        }
        assert_eq!(one(&[("a.php", &format!("{p}{}", &c("class C extends P", "", "parent::step();")[6..]))]), ["a.php#C.t → a.php#P.step [parent]"]);
        assert_eq!(one(&[("p.php", p), ("a.php", &c("class C extends P", "", "$this->own(); parent::own(); P::own();"))]), Vec::<String>::new(), "a parent's private");
        assert_eq!(one(&[("p.php", p), ("m.php", "<?php\nclass M extends P {}\n"), ("a.php", &c("class C extends M", "", "$this->step();"))]), ["a.php#C.t → p.php#P.step [unique-name]"]);
        assert_eq!(one(&[("p.php", p), ("q.php", p), ("a.php", &c("class C extends P", "", "$this->step();"))]), Vec::<String>::new(), "two P");
        assert_eq!(one(&[("p.php", p), ("q.php", "<?php\nclass_alias('Other', 'P');\n"), ("a.php", &c("class C extends P", "", "$this->step();"))]), Vec::<String>::new(), "aliased");
        assert_eq!(one(&[("p.php", p), ("a.php", &c("class C extends Missing", "", "$this->step();"))]), Vec::<String>::new());
        assert_eq!(one(&[("p.php", "<?php\nif (!class_exists('P')) {\n  class P {\n    function step() {}\n  }\n}\n"), ("a.php", &c("class C extends P", "", "parent::step();"))]), ["a.php#C.t → p.php#P.step [unique-name-guarded]"]);
        // cyclic inheritance ends
        assert_eq!(one(&[("a.php", "<?php\nclass A extends B {\n  function t() {\n    $this->x();\n  }\n}\nclass B extends A {\n}\n")]), Vec::<String>::new());
        // traits
        let t = "<?php\ntrait T {\n  function step() {}\n}\ntrait U {\n  function step() {}\n}\ntrait V {\n  use T;\n}\n";
        assert_eq!(one(&[("t.php", t), ("a.php", &c("class C", "use T;", "$this->step();"))]), ["a.php#C.t → t.php#T.step [unique-name]"]);
        assert_eq!(one(&[("t.php", t), ("a.php", &c("class C", "use V;", "$this->step();"))]), ["a.php#C.t → t.php#T.step [unique-name]"]);
        assert_eq!(one(&[("t.php", t), ("a.php", &c("class C", "use T; function step() {}", "$this->step();"))]), ["a.php#C.t → a.php#C.step [this]"], "its own first");
        for uses in ["use T, U;", "use T, U { T::step insteadof U; }", "use T { step as walk; }", "use Missing;", "use T, Missing;"] {
            assert_eq!(one(&[("t.php", t), ("a.php", &c("class C", uses, "$this->step();"))]), Vec::<String>::new(), "{uses}");
        }
        for body in ["$this->step();", "self::step();", "static::step();"] {
            assert_eq!(one(&[("a.php", &c("trait C", "function step() {}", body))]), Vec::<String>::new(), "inside a trait: {body}");
        }
        // not bound
        for body in [
            "$f = function () { $this->step(); };",
            "$f = static function () { self::step(); };",
            "$f = fn() => $this->step();",
            "$x = new class { function t() { $this->step(); } };",
            "$this->missing();",
            "$this->STEP();",
            "$this->$m();",
            "$c::step();",
            "static::$m();",
            "$o->step();",
            "$this->x->step();",
            "$this->step(); $f = function () { $this->step(); };",
        ] {
            assert_eq!(one(&[("a.php", &c("class C", "function step() {}", body))]), Vec::<String>::new(), "{body}");
        }
        assert_eq!(one(&[("a.php", "<?php\nclass C {\n  function step() {}\n  static function t() {\n    $this->step();\n  }\n}\n")]), Vec::<String>::new());
        assert_eq!(one(&[("a.php", "<?php\nclass C {\n  function __call($n, $a) {}\n  static function __callStatic($n, $a) {}\n  function t() {\n    $this->any();\n    self::any();\n  }\n}\n")]), Vec::<String>::new());
        // a static call from elsewhere
        let svc = "<?php\nclass Svc {\n  static function stat() {}\n  private static function hid() {}\n  protected static function prot() {}\n}\n";
        assert_eq!(one(&[("s.php", svc), ("b.php", "<?php\nfunction t() {\n  Svc::stat();\n  Svc::hid();\n  Svc::prot();\n}\n")]), ["b.php#t → s.php#Svc.stat [unique-name]"]);
        assert_eq!(one(&[("s.php", svc), ("b.php", "<?php\nnamespace N;\nfunction t() {\n  Svc::stat();\n}\n")]), Vec::<String>::new(), "N\\Svc");
        assert_eq!(one(&[("s.php", svc), ("b.php", "<?php\nnamespace N;\nuse Svc as Z;\nfunction t() {\n  Z::stat();\n}\n")]), ["b.php#t → s.php#Svc.stat [unique-name]"]);
        let app = "{\"autoload\":{\"psr-4\":{\"App\\\\\":\"src/\"}}}";
        assert_eq!(one(&[("composer.json", app), ("src/Svc.php", "<?php\nnamespace App;\nclass Svc {\n  static function stat() {}\n}\n"), ("b.php", "<?php\nuse App\\Svc;\nfunction t() {\n  Svc::stat();\n}\n")]), ["b.php#t → src/Svc.php#Svc.stat [static]"], "PSR-4");
        // whose class a hidden static call is written in: by its place, not its file
        let hid = "class H {\n  private static function hid() {}\n  protected static function prot() {}\n  static function __callStatic($n, $a) {}\n  function t() {\n    BODY\n  }\n}\n";
        let h = |body: &str, more: &str| one(&[("h.php", &format!("<?php\n{}{more}", hid.replace("BODY", body)))]);
        assert_eq!(h("H::hid(); H::prot();", ""), ["h.php#H.t → h.php#H.hid [static]", "h.php#H.t → h.php#H.prot [static]"]);
        for (body, more) in [
            ("", "function out() {\n  H::hid();\n  H::prot();\n}\n"),
            ("", "H::hid();\n"),
            ("$f = function () {\n H::hid(); };", ""),
            ("$f = fn() =>\n H::prot();", ""),
            ("function inner() {\n H::hid(); }", ""),
            ("$x = new class {\n function u() {\n H::hid(); } };", ""),
            ("", "class Other {\n  function u() {\n    H::hid();\n    H::prot();\n  }\n}\n"),
            ("H::hid(); $f = function () { H::hid(); };", ""),
        ] {
            assert_eq!(h(body, more), Vec::<String>::new(), "{body} / {more}");
        }
        assert_eq!(h("", "class Kid extends H {\n  function u() {\n    H::hid();\n    H::prot();\n  }\n}\n"), ["h.php#Kid.u → h.php#H.prot [static]"]);
        assert_eq!(one(&[("base.php", "<?php\nclass ProtBase {\n  protected static function prot() {}\n}\n"), ("kid.php", "<?php\nclass ProtKid extends ProtBase {\n}\nfunction kid_outside() {\n  ProtBase::prot();\n}\n")]), Vec::<String>::new());
        // an abstract trait method demands, it does not provide
        let abs = "<?php\ntrait Needs {\n  abstract function step();\n}\ntrait Has {\n  function step() {}\n}\nclass SB {\n  function step() {}\n}\nclass Bare {\n}\n";
        let at = |head: &str, uses: &str| one(&[("a.php", &format!("{abs}{}", &c(head, uses, "$this->step();")[6..]))]);
        assert_eq!(at("class C extends SB", "use Needs;"), ["a.php#C.t → a.php#SB.step [this]"]);
        assert_eq!(at("class C extends SB", "use Has;"), ["a.php#C.t → a.php#Has.step [this]"]);
        assert_eq!(at("class C extends SB", "use Needs, Has;"), ["a.php#C.t → a.php#Has.step [this]"]);
        assert_eq!(at("abstract class C", "use Needs;"), ["a.php#C.t → a.php#Needs.step [this]"]);
        assert_eq!(at("class C extends Bare", "use Needs;"), Vec::<String>::new());
        assert_eq!(at("class C extends Gone", "use Needs;"), Vec::<String>::new());
        // a first-class callable is a value
        let fc = c("class C", "function step() {} static function st() {}", "$f = $this->step(...); $g = self::st(...); $h = C::st(...); $i = $o->step(...);");
        assert_eq!(one(&[("a.php", &fc)]), Vec::<String>::new());
        assert_eq!(php_rows(&[("a.php", &fc)], "value"), ["a.php#C.t → a.php#C.st [callable]", "a.php#C.t → a.php#C.st [callable]", "a.php#C.t → a.php#C.step [callable]"]);
        // a function's name never takes a method's, nor one class's method another's
        for m in ["get", "run", "init"] {
            let files = [
                ("f.php", format!("<?php\nfunction {m}() {{}}\n")),
                ("c.php", format!("<?php\nclass C {{\n  function {m}() {{}}\n}}\n")),
                ("d.php", format!("<?php\nclass D {{\n  function {m}() {{}}\n  function t() {{\n    $this->{m}();\n  }}\n}}\n")),
                ("u.php", format!("<?php\nfunction u($x) {{\n  {m}();\n  $x->{m}();\n  C::{m}();\n}}\n")),
            ];
            let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (*a, b.as_str())).collect();
            assert_eq!(one(&files), [format!("d.php#D.t → d.php#D.{m} [this]"), format!("u.php#u → c.php#C.{m} [unique-name]"), format!("u.php#u → f.php#{m} [unique-name]")]);
        }
    }

    #[test]
    fn php_cross_file_values() {
        let v = |files: &[(&str, &str)]| php_rows(files, "value");
        let f = ("a.php", "<?php\nfunction cb() {}\nclass C {\n  static function m() {}\n  private function p() {}\n}\n");
        assert_eq!(v(&[f, ("b.php", "<?php\nfunction t() {\n  add_action('init', 'cb');\n}\n")]), ["b.php#t → a.php#cb [unique-name]"]);
        assert_eq!(v(&[f, ("b.php", "<?php\nfunction t() {\n  add_filter('x', 'C::m');\n  add_filter('x', ['C', 'm']);\n  add_filter('x', ['C', 'p']);\n}\n")]), ["b.php#t → a.php#C.m [unique-name]", "b.php#t → a.php#C.m [unique-name]"]);
        assert_eq!(v(&[("a.php", "<?php\nif (!function_exists('cb')) {\n  function cb() {}\n}\nfunction t() {\n  array_map('cb', $x);\n}\n")]), ["a.php#t → a.php#cb [unique-name-guarded]"]);
        assert_eq!(v(&[f, ("c.php", "<?php\nfunction cb() {}\n"), ("b.php", "<?php\nfunction t() {\n  add_action('init', 'cb');\n  add_action('init', 'strlen');\n  add_action('init', 'a b');\n}\n")]), Vec::<String>::new());
        assert_eq!(v(&[f, ("b.php", "<?php\nclass D extends C {\n  function t() {\n    add_action('init', [$this, 'm']);\n    add_action('init', [$this, 'p']);\n  }\n}\n")]), ["b.php#D.t → a.php#C.m [unique-name]"]);
    }

    const GUARD: &str = "class Guarded { private $f; function run() {} function stop() {} }\n";

    /// Calls of one PHP file whose first lines declare Guarded.
    fn php_calls(body: &str) -> Vec<String> {
        bound(&[("a.php", &format!("<?php\n{GUARD}{body}"))], "call")
    }

    #[test]
    fn php_receiver_binds() {
        for body in [
            "function t() { $g = new Guarded(); $g->run(); }",
            "function t() { $g = new Guarded; if ($x) { $g->run(); } }",
            "function t() { foreach ($xs as $x) { $g = new Guarded($x); $g->run(); } }",
            "function t($g) { $g = new Guarded(); $g->run(); }",
            "function t() { include 'x.php'; $g = new Guarded(); $g->run(); }",
            "function t() { $g = new \\Guarded(); $g->run($g->f); return $g; }",
            "function t() { $g = new Guarded(); $h = $g; $g\n->run(); }",
        ] {
            assert_eq!(php_calls(body), ["a.php#t → a.php#Guarded.run"], "{body}");
        }
        assert_eq!(php_calls("$g = new Guarded();\n$g->run();"), ["a.php# → a.php#Guarded.run"]);
        for body in ["$g = new Guarded(); /* c */ if ($x) { echo 'a' . $g->run(); }", "$g = new Guarded(); f($g->run());", "$g = new Guarded();;; $g->run();", "$g = new Guarded(); $x = \"{$g->run()} $o\";"] {
            assert!(php_calls(body).contains(&"a.php# → a.php#Guarded.run".to_string()), "{body}");
        }
        assert_eq!(php_calls("function t() { $g = new Guarded(); $g->run(); $g->stop(); }"), ["a.php#t → a.php#Guarded.run", "a.php#t → a.php#Guarded.stop"]);
    }

    #[test]
    fn php_receiver_stays_name_only() {
        for body in [
            "function t($g) { $g->run(); }",
            "function t() { $g->run(); $g = new Guarded(); }",
            "function t() { $g = new Guarded(); $g = other(); $g->run(); }",
            "function t() { $g = new Guarded(); if ($x) { $g = null; } $g->run(); }",
            "function t() { if ($x) $g = new Guarded(); else $g->run(); }",
            "function t() { if ($x) { $g = new Guarded(); } $g->run(); }",
            "function t() { $g = new Guarded(); $r = &$g; $r = 1; $g->run(); }",
            "function t() { $g = new Guarded(); swap($g); $g->run(); }",
            "function t() { $g = new Guarded(); new class($g) {}; $g->run(); }",
            "function t(&$g) { $g = new Guarded(); other(); $g->run(); }",
            "function t() { global $g; $g = new Guarded(); $g->run(); }",
            "function t() { static $g; $g = new Guarded(); $g->run(); }",
            "function t() { $g = new Guarded(); $f = function () use (&$g) { $g = 1; }; $f(); $g->run(); }",
            "function t() { $g = new Guarded(); $f = function () use ($g) { $g->run(); }; }",
            "function t() { $g = new Guarded(); $f = fn() => $g->run(); }",
            "function t() { $g = new Guarded(); $f = function () { $g->run(); }; }",
            "function t() { $g = new Guarded(); include 'x.php'; $g->run(); }",
            "function t() { $g = new Guarded(); while ($x) { $g->run(); include 'x.php'; } }",
            "function t() { $g = new Guarded(); extract($x); $g->run(); }",
            "function t() { $n = 'g'; $g = new Guarded(); $$n = 1; $g->run(); }",
            "function t() { $g = new Guarded(); foreach ($x as $g) {} $g->run(); }",
            "function t() { $g = new Guarded(); [$g] = f(); $g->run(); }",
            "function t() { $g = new Guarded(); list($a, $g) = f(); $g->run(); }",
            "function t() { $g = new Guarded(); try {} catch (E $g) {} $g->run(); }",
            "function t() { $g = new Guarded(); unset($g); $g->run(); }",
            "function t() { $g = new Guarded(); x: $g->run(); goto x; }",
            "function t() { switch ($x) { case 1: $g = new Guarded(); break; case 2: $g->run(); } }",
            "function t() { $g = new $class(); $g->run(); }",
            "function t() { $g = new class { function run() {} }; $g->run(); }",
            "function t() { $g = new Guarded(); $g->missing(); $g->f(); $g->RUN(); }",
            "function t() { $g = new Other\\Guarded(); $g->run(); }",
            "function t() { $g ??= new Guarded(); $g->run(); }",
            "function t() { $g = $x ? new Guarded() : null; $g->run(); }",
            "function run() {} function t() { $x->run(); $this->run(); X::run(); a()->run(); }",
            "$g = new Guarded(); rebind(); $g->run();",
            "$g = new Guarded(); require 'x.php'; $g->run();",
            "while (1) { $g->run(); $g = new Guarded(); }",
            "$g = new Guarded(); \"$o {$g->run()}\";",
            "$g = new Guarded(); echo $o; $g->run();",
            "$g = new Guarded(); $x = \"a$o\"; $g->run();",
            "$g = new Guarded(); $o . 'x'; $g->run();",
            "$g = new Guarded(); $o->p; $g->run();",
            "$g = new Guarded(); (string) $o; $g->run();",
            "$g = new Guarded(); $o['k']; $g->run();",
            "$g = new Guarded(); $old = null; $g->run();",
            "$g = new Guarded(); foreach ($o as $v) {} $g->run();",
            "$g = new Guarded(); while ($x) { $g->run(); }",
            "$g = new Guarded(); while ($x) { echo $g->run(); }",
        ] {
            assert_eq!(php_calls(body), Vec::<String>::new(), "{body}");
        }
        // two on one line that disagree
        assert_eq!(php_calls("function a() { $g = new Guarded(); $g->run(); } function b($g) { $g->run(); }"), Vec::<String>::new());
    }

    #[test]
    fn php_receiver_names() {
        let app = "{\"autoload\":{\"psr-4\":{\"App\\\\\":\"src/\"}}}";
        let cls = "<?php\nnamespace App;\nclass Base { function up() {} }\n";
        let g = "<?php\nnamespace App;\nclass Guarded extends Base { function run() {} }\n";
        let run = |main: &str| bound(&[("composer.json", app), ("src/Base.php", cls), ("src/Guarded.php", g), ("src/Other.php", "<?php\nnamespace App;\nclass Other { function run() {} }\n"), ("m.php", main)], "call");
        assert_eq!(run("<?php\nuse App\\Guarded;\nfunction t() { $g = new Guarded(); $g->run(); $g->up(); }"), ["m.php#t → src/Guarded.php#Guarded.run"], "inherited: existing rules do not walk up");
        assert_eq!(run("<?php\nuse App\\Guarded as G;\nfunction t() { $g = new G(); $g->run(); }"), ["m.php#t → src/Guarded.php#Guarded.run"]);
        assert_eq!(run("<?php\nuse App\\{Other, Guarded as G};\nfunction t() { $g = new G(); $g->run(); }"), ["m.php#t → src/Guarded.php#Guarded.run"]);
        // the un-aliased name is NOT the imported class once aliased; nor is a swapped alias
        assert_eq!(run("<?php\nuse App\\Guarded as G;\nfunction t() { $g = new Guarded(); $g->run(); }"), Vec::<String>::new());
        assert_eq!(run("<?php\nuse App\\Guarded as Other;\nuse App\\Other as Guarded;\nfunction t() { $g = new Guarded(); $g->run(); }"), ["m.php#t → src/Other.php#Other.run"]);
        assert_eq!(run("<?php\nuse function App\\Guarded;\nfunction t() { $g = new Guarded(); $g->run(); }"), Vec::<String>::new());
        assert_eq!(run("<?php\nnamespace Z;\nclass Guarded { function run() {} }\nfunction t() { $g = new \\Guarded(); $g->run(); }"), Vec::<String>::new());
        assert_eq!(run("<?php\nnamespace Z;\nclass Guarded { function run() {} }\nfunction t() { $g = new \\Z\\Guarded(); $g->run(); }"), ["m.php#t → m.php#Guarded.run"]);
        assert_eq!(run("<?php\nnamespace A;\nclass Guarded { function run() {} }\nnamespace B;\nfunction t() { $g = new Guarded(); $g->run(); }"), Vec::<String>::new());
        assert_eq!(run("<?php\nif (!class_exists('Guarded')) { class Guarded { function run() {} } }\nfunction t() { $g = new Guarded(); $g->run(); }"), Vec::<String>::new());
    }

    /// The include edges of `main` in a small workspace.
    fn includes(main: &str, body: &str) -> Vec<String> {
        let mut rows: Vec<FileRecord> = Vec::new();
        for (rel, text) in [(main, body), ("inc/x.php", "<?php"), ("p/inc/x.php", "<?php"), ("p/x.php", "<?php"), ("p/inc/only.php", "<?php"), ("x.php", "<?php"), ("px.php", "<?php")] {
            if rows.iter().any(|r| r.rel == rel) {
                continue;
            }
            let mut v = okcode_analysis::extract(rel, Some(text));
            v["lang"] = json!("php");
            rows.push(FileRecord::from_value(rel, v));
        }
        let access = okcode_analysis::access::local_fs::LocalFs::new(&std::env::temp_dir()).unwrap();
        let mut edges = EdgeIndex::new(EdgeAccess(std::sync::Arc::new(access)));
        edges.ensure(&rows.iter().map(crate::workspace::graph::file_row).collect::<Vec<_>>(), 1);
        edges.imports_of(main).iter().map(|e| {
            assert_eq!(e.kind.as_deref(), Some("require"));
            e.to.clone()
        }).collect()
    }

    #[test]
    fn php_includes() {
        for (e, want) in [
            ("'inc/only.php'", "p/inc/only.php"),
            ("'inc' . '/only.php'", "p/inc/only.php"),
            ("('./inc/only.php')", "p/inc/only.php"),
            ("'../inc/x.php'", "inc/x.php"),
            ("__DIR__ . '/x.php'", "p/x.php"),
            ("(__DIR__) . ('/inc' . \"/x.php\")", "p/inc/x.php"),
            ("__DIR__ . '/inc/' . 'x.php'", "p/inc/x.php"),
            ("__dir__ . '/../inc/x.php'", "inc/x.php"),
            ("__DIR__ . 'x.php'", "px.php"),
            ("__DIR__ . DIRECTORY_SEPARATOR . 'x.php'", "p/x.php"),
            ("dirname(__FILE__) . '/x.php'", "p/x.php"),
            ("\\dirname( __FILE__ ) . '/x.php'", "p/x.php"),
            ("dirname(__DIR__) . '/x.php'", "x.php"),
            ("dirname(__FILE__, 2) . '/x.php'", "x.php"),
            ("dirname(dirname(__FILE__)) . '/inc/x.php'", "inc/x.php"),
            ("dirname(__DIR__ . '/inc') . '/x.php'", "p/x.php"),
            ("plugin_dir_path(__FILE__) . 'inc/x.php'", "p/inc/x.php"),
            ("plugin_dir_path( __FILE__ ) . '/inc/x.php'", "p/inc/x.php"),
            ("plugin_dir_path(dirname(__FILE__)) . 'x.php'", "x.php"),
        ] {
            for kw in ["require", "include_once"] {
                assert_eq!(includes("p/m.php", &format!("<?php\n{kw} {e};\n")), [want], "{e}");
            }
        }
        for e in [
            "__DIR__ . '/X.php'",
            "__DIR__ . '/Inc/x.php'",
            "__DIR__ . '/missing.php'",
            "__DIR__ . '/x'",
            "__DIR__ . '/../../x.php'",
            "__DIR__ . '/../../p/x.php'",
            "'../../x.php'",
            "'/x.php'",
            "'inc/x.php'", // the root has inc/x.php too: include_path decides
            "'./x.php'",
            "dirname(__DIR__, 01) . '/x.php'",
            "dirname(__DIR__, 0x1) . '/x.php'",
            "dirname(__DIR__, 2) . '/x.php'",
            "dirname(__DIR__, 3) . '/p/x.php'",
            "dirname(__DIR__, $n) . '/x.php'",
            "dirname(__DIR__, 0) . '/x.php'",
            "__DIR__ . $x . '/x.php'",
            "__DIR__ . \"/$x.php\"",
            "__DIR__ . \"/{$x}x.php\"",
            "\"inc/x$y.php\"",
            "\"$y/x.php\"",
            "$x",
            "$x . '/x.php'",
            "PLUG_DIR . 'x.php'",
            "Foo::DIR . '/x.php'",
            "'p/' . __DIR__ . '/x.php'",
            "getcwd() . '/x.php'",
            "dirname(FOO) . '/x.php'",
            "other\\dirname(__FILE__) . '/x.php'",
            "$x ? __DIR__ . '/x.php' : 'x.php'",
            "dirname(...$a) . '/x.php'",
        ] {
            assert_eq!(includes("p/m.php", &format!("<?php\nrequire {e};\n")), Vec::<String>::new(), "{e}");
        }
        // the name means something else in this file
        assert_eq!(includes("p/m.php", "<?php\nnamespace N;\nfunction dirname($x) { return '/'; }\nrequire dirname(__FILE__) . '/x.php';\n"), Vec::<String>::new());
        assert_eq!(includes("p/m.php", "<?php\nuse function N\\dirname;\nrequire dirname(__FILE__) . '/x.php';\n"), Vec::<String>::new());
        for (e, want) in [("dirname(__FILE__)", false), ("plugin_dir_path(__FILE__)", false), ("__DIR__ . DIRECTORY_SEPARATOR", false), ("__DIR__", true), ("\\dirname(__FILE__)", true), ("__DIR__ . \\DIRECTORY_SEPARATOR", true)] {
            let got = includes("p/m.php", &format!("<?php\nnamespace N;\nrequire {e} . '/x.php';\n"));
            assert_eq!(got.len(), usize::from(want), "in a namespace: {e}");
        }
        // a file at the root: its own directory has no name here
        assert_eq!(includes("m.php", "<?php\nrequire __DIR__ . '/x.php';\n"), ["x.php"]);
        assert_eq!(includes("m.php", "<?php\nrequire __DIR__ . 'x.php';\n"), Vec::<String>::new());
        assert_eq!(includes("m.php", "<?php\nrequire dirname(__DIR__) . '/x.php';\n"), Vec::<String>::new());
    }

    #[test]
    fn php_values() {
        // the resolved ones (a guarded function is the unique-name tier's: php_cross_file_values)
        let v = |body: &str| php_rows(&[("a.php", &format!("<?php\n{body}"))], "value").into_iter().filter(|r| !r.contains("[unique-name")).map(|r| r.split(" [").next().unwrap_or("").to_string()).collect::<Vec<_>>();
        for body in [
            "function cb() {}\nfunction t() { array_map('cb', $x); }",
            "function cb() {}\nfunction t() { usort($x, \"cb\"); }",
            "function cb() {}\nfunction t() { add_action('init', 'cb'); }",
            "function cb() {}\nfunction t() { $f = cb(...); }",
            "namespace N;\nfunction cb() {}\nfunction t() { array_map('N\\cb', $x); }",
            "namespace N;\nfunction cb() {}\nfunction t() { array_map(__NAMESPACE__ . '\\cb', $x); }",
        ] {
            assert_eq!(v(body), ["a.php#t → a.php#cb"], "{body}");
        }
        for body in [
            "class C { function m() {}\nfunction t() { add_action('i', [$this, 'm']); } }",
            "class C { function m() {}\nfunction t() { add_action('i', array($this, 'm')); } }",
            "class C { function m() {}\nfunction t() { add_action('i', [self::class, 'm']); } }",
            "class C { function m() {}\nfunction t() { add_action('i', 'C::m'); } }",
            "class C { function m() {}\nfunction t() { add_action('i', [C::class, 'm']); } }",
        ] {
            assert_eq!(v(body), ["a.php#C.t → a.php#C.m"], "{body}");
        }
        for body in [
            "function cb() {}\nfunction t() { echo_it('cb'); array_map($x, 'cb'); array_map(\"cb$x\", $y); }",
            "namespace N;\nfunction cb() {}\nfunction t() { array_map('cb', $x); }",
            "if (!function_exists('cb')) { function cb() {} }\nfunction t() { array_map('cb', $x); }",
            "namespace N;\nfunction array_map() {}\nfunction cb() {}\nfunction t() { array_map('N\\cb', $x); }",
            "function cb() {}\nfunction t() { array_map(...$a); $o->usort($x, 'cb'); array_map(callback: 'cb'); }",
            "class C { function m() {} static function t() { add_action('i', [$this, 'm']); } }",
            "class C { function m() {}\nfunction t() { $f = function () { add_action('i', [$this, 'm']); }; } }",
            "trait C { function m() {} function t() { add_action('i', [$this, 'm']); } }",
            "class C { function m() {}\nfunction t() { add_action('i', [$o, 'm']); add_action('i', ['D', 'm']); add_action('i', [static::class, 'm']); } }",
        ] {
            assert_eq!(v(body), Vec::<String>::new(), "{body}");
        }
        assert_eq!(php_calls("function cb() {}\nfunction t() { $f = cb(...); }"), Vec::<String>::new(), "not a call");
    }

    #[test]
    fn python_values() {
        let m = "def target():\n    pass\ndef other():\n    pass\ntarget2 = other\nother = None\nclass K:\n    pass\ndef maybe():\n    pass\nif x:\n    def maybe():\n        pass\nif y:\n    def cond():\n        pass\ndef glob():\n    pass\ndef setg():\n    global glob\n    glob = 1\n";
        let v = |body: &str| bound(&[("pkg/__init__.py", ""), ("pkg/m.py", m), ("pkg/n.py", "def target():\n    pass\n"), ("a.py", body)], "value");
        assert_eq!(v("def target(): pass\ndef t():\n    apply(target)\n    apply(key=target)\n"), ["a.py#t → a.py#target", "a.py#t → a.py#target"]);
        assert_eq!(v("from pkg.m import target\ndef t():\n    apply(target)\n"), ["a.py#t → pkg/m.py#target"]);
        assert_eq!(v("from pkg.m import target as q\ndef t():\n    apply(q)\n"), ["a.py#t → pkg/m.py#target"]);
        assert_eq!(v("import pkg.m as mm\ndef t():\n    apply(mm.target)\n"), ["a.py#t → pkg/m.py#target"]);
        assert_eq!(v("def target(): pass\nvars(x)['target'] = 1\ndef t():\n    apply(target)\n"), ["a.py#t → a.py#target"]);
        // a class attribute or method of the name does not hide the module's function from a method body
        assert_eq!(v("def target(): pass\nclass C:\n    def target(self): pass\n    def t(self):\n        apply(target)\n"), ["a.py#C.t → a.py#target"]);
        for body in [
            "def target(): pass\ndef t(target):\n    apply(target)\n",
            "def target(): pass\ndef t(*target, **kw):\n    apply(target)\n",
            "def target(): pass\ndef t():\n    target = 1\n    apply(target)\n",
            "def target(): pass\ndef t():\n    for target in x:\n        apply(target)\n",
            "def target(): pass\ndef t():\n    with x as target:\n        apply(target)\n",
            "def target(): pass\ndef t():\n    try:\n        pass\n    except E as target:\n        apply(target)\n",
            "def target(): pass\ndef t():\n    [apply(target) for target in x]\n",
            "def target(): pass\ndef t():\n    (lambda target: apply(target))\n",
            "def target(): pass\ndef t():\n    if (target := x):\n        apply(target)\n",
            "def target(): pass\ndef t():\n    [y for y in x if (target := y)]\n    apply(target)\n",
            "def target(): pass\ndef t():\n    import target\n    apply(target)\n",
            "def target(): pass\ndef t():\n    def target(): pass\n    apply(target)\n",
            "def target(): pass\ndef t():\n    def u():\n        apply(target)\n    target = 1\n",
            "def target(): pass\ndef t():\n    match x:\n        case target:\n            apply(target)\n",
            "def target(): pass\nclass C:\n    target = 1\n    apply(target)\n",
            "def target(): pass\ntarget = wrap(target)\ndef t():\n    apply(target)\n",
            "def target(): pass\ndef s():\n    global target\n    target = 1\ndef t():\n    apply(target)\n",
            "if x:\n    def target(): pass\ndef t():\n    apply(target)\n",
            "try:\n    from pkg.m import target\nexcept ImportError:\n    target = None\ndef t():\n    apply(target)\n",
            "from pkg.m import target\nfrom pkg.n import target\ndef t():\n    apply(target)\n",
            "from pkg.m import target\nfrom x import *\ndef t():\n    apply(target)\n",
            "def target(): pass\ndel target\ndef t():\n    apply(target)\n",
            "def target(): pass\nglobals()['target'] = 1\ndef t():\n    apply(target)\n",
            "def t():\n    from pkg.n import target\n    apply(target)\n",
            "from pkg.m import other, maybe, cond, glob, K, target2\ndef t():\n    apply(other, maybe, cond, glob, K, target2)\n",
            "import pkg.m as mm\nmm.target = 1\ndef t():\n    apply(mm.target)\n",
            "import pkg.m as mm\ndef t(mm):\n    apply(mm.target)\n",
            "from pkg.m import target\ndef t():\n    apply(x.target)\n    apply(target())\n    apply(*target)\n    apply(target.x)\n",
            "class K: pass\ndef t():\n    apply(K)\n",
            "def target(): pass\nvars()['target'] = 1\ndef t():\n    apply(target)\n",
            "def target(): pass\nlocals()['target'] = 1\ndef t():\n    apply(target)\n",
            "def target(): pass\neval(x)\ndef t():\n    apply(target)\n",
            "def target(): pass\nsetattr(sys.modules[__name__], 'target', 1)\ndef t():\n    apply(target)\n",
            "def target(): pass\nsys.modules[__name__].target = 1\ndef t():\n    apply(target)\n",
            "import pkg.m as mm\nsetattr(mm, 'target', 1)\ndef t():\n    apply(mm.target)\n",
            "from pkg.m import target\ndef t(:\n    apply(target)\n",
        ] {
            assert_eq!(v(body), Vec::<String>::new(), "{body}");
        }
        // an import inside another function must not lend its module to the module-level name
        assert_eq!(v("from ext import target\ndef u():\n    from pkg.n import target\ndef t():\n    apply(target)\n"), Vec::<String>::new());
    }

    /// rows_of at n and 4n: linear is 4, quadratic 16.
    #[test]
    fn rows_scale() {
        // records built directly: extraction has its own costs
        let sym = |p: &str, kind: &str, a: usize, b: usize| json!({ "name": p.rsplit('.').next(), "path": p, "kind": kind, "lineStart": a, "lineEnd": b, "parent": p.rsplit_once('.').map(|x| x.0) });
        let record = |rel: &str, lang: &str, n: usize| {
            let mut syms: Vec<Value> = (0..n).map(|i| sym(&format!("f{i}"), "function", i + 1, i + 1)).collect();
            let mut refs: Vec<Value> = Vec::new();
            for i in 0..n {
                if lang == "php" {
                    syms.push(sym(&format!("C{i}"), "class", n + i + 1, n + i + 1));
                    syms.push(sym(&format!("C{i}.run"), "method", n + i + 1, n + i + 1));
                    refs.push(json!({ "kind": "call", "name": "run", "line": i + 1, "recv": format!("$g{i}") }));
                    refs.push(json!({ "kind": "bind", "name": format!("$g{i}"), "line": i + 1, "of": format!("=new:local:C{i}") }));
                    refs.push(json!({ "kind": "bind", "name": "run", "line": i + 1, "of": format!("=fn:local:C{i}") }));
                } else {
                    refs.push(json!({ "kind": "call", "name": "run", "line": i + 1, "recv": format!("x{i}") }));
                    refs.push(json!({ "kind": "bind", "name": format!("x{i}"), "line": i + 1, "of": format!("f{i}") }));
                    refs.push(json!({ "kind": "call", "name": format!("f{i}"), "line": i + 1 }));
                    refs.push(json!({ "kind": "bind", "name": format!("u{i}"), "line": i + 1, "of": format!("=use:u{i}:./m{i}") }));
                }
                refs.push(json!({ "kind": "bind", "name": format!("f{i}"), "line": i + 1, "of": "=fn" }));
            }
            (FileRecord::from_value(rel, json!({ "lang": lang, "symbols": syms })), refs)
        };
        // PHP lookups through the definitions: classes with long parent chains, bare and scoped calls
        {
            let time = |n: usize| {
                let mut classes: Vec<Value> = Vec::new();
                let mut refs: Vec<Value> = Vec::new();
                for i in 0..n {
                    classes.push(json!({ "n": format!("C{i}"), "k": "class", "flat": true, "final": false, "p": if i % 20 == 0 { Value::Null } else { json!(format!("C{}", i - 1)) }, "i": [], "t": [], "ad": false, "m": if i % 20 == 0 { json!([["run", 0]]) } else { json!([]) }, "path": format!("C{i}") }));
                    refs.push(json!({ "kind": "call", "name": "run", "line": i + 1, "recv": "$this" }));
                    refs.push(json!({ "kind": "bind", "name": "run", "line": i + 1, "of": format!("=in:$this:{i}:t") }));
                    refs.push(json!({ "kind": "call", "name": "run", "line": i + 1, "recv": format!("C{i}") }));
                    refs.push(json!({ "kind": "call", "name": format!("f{i}"), "line": i + 1 }));
                }
                let fns: Vec<Value> = (0..n).map(|i| json!([format!("f{i}"), 1, format!("f{i}")])).collect();
                refs.push(json!({ "kind": "bind", "name": "php", "line": 1, "of": format!("=php:{}", json!({ "ns": "", "uf": [], "uc": [], "f": fns, "c": classes, "al": [] })) }));
                let f = FileRecord::from_value("a.x", json!({ "lang": "php", "symbols": [] }));
                let mut ix: indexmap::IndexMap<String, FileRecord> = indexmap::IndexMap::new();
                ix.insert("a.x".into(), f);
                let edges: HashMap<String, Vec<Edge>> = HashMap::new();
                let exports = HashMap::new();
                (0..4)
                    .map(|_| {
                        let mut php = php_calls::Defs::default();
                        let r = refs.clone();
                        let t = std::time::Instant::now();
                        let r = refs::of_values(&r);
                        php.add(&php_calls::Table::of("a.x", &r));
                        let ctx = Ctx { files: &ix, edges: &edges, defined: None, exports: &exports, index: Default::default(), binds: Default::default(), php: &php };
                        let rows = ctx.rows_of(&ix["a.x"], &r);
                        assert!(rows.iter().filter(|r| r["status"] == "resolved").count() >= 3 * n);
                        t.elapsed().as_secs_f64()
                    })
                    .fold(f64::MAX, f64::min)
            };
            let ratio = (0..3).map(|_| time(10_000) / time(2500)).fold(f64::MAX, f64::min);
            assert!(ratio < 8.0, "php definitions: x{ratio:.1} for 4x the input");
        }
        for lang in ["php", "javascript", "python"] {
            let time = |n: usize| {
                let (f, refs) = record("a.x", lang, n);
                let mut ix: indexmap::IndexMap<String, FileRecord> = indexmap::IndexMap::new();
                ix.insert("a.x".into(), f);
                let edges: HashMap<String, Vec<Edge>> = HashMap::new();
                let exports = HashMap::new();
                let php = php_calls::Defs::default();
                (0..5)
                    .map(|_| {
                        let ctx = Ctx { files: &ix, edges: &edges, defined: None, exports: &exports, index: Default::default(), binds: Default::default(), php: &php };
                        let r = refs::of_values(&refs);
                        let t = std::time::Instant::now();
                        ctx.rows_of(&ix["a.x"], &r);
                        t.elapsed().as_secs_f64()
                    })
                    .fold(f64::MAX, f64::min)
            };
            let ratio = (0..3).map(|_| time(10_000) / time(2500)).fold(f64::MAX, f64::min);
            assert!(ratio < 8.0, "{lang}: x{ratio:.1} for 4x the input");
        }
    }

    /// The painted owners are exactly what owner_of answers.
    #[test]
    fn owners_match() {
        let spans = [(1, 50), (2, 10), (2, 10), (5, 5), (8, 20), (30, 29), (49, 60), (70, 71)];
        let syms: Vec<Value> = spans.iter().enumerate().map(|(i, (a, b))| json!({ "name": format!("s{i}"), "path": format!("s{i}"), "lineStart": a, "lineEnd": b })).collect();
        let f = FileRecord::from_value("a.x", json!({ "symbols": syms }));
        let o = Owners::new(&f, 80);
        for l in 0..=80 {
            assert_eq!(o.of(&f, l).and_then(Sym::path), owner_of(&f, l).and_then(Sym::path), "line {l}");
        }
    }

    #[test]
    fn js_values() {
        let files = |main: &str, body: &str| {
            bound(
                &[
                    ("esm.ts", "export function target() {}\nexport const arrow = () => 1;\nexport let loose = () => 1;\nloose = null;\nfunction a() {}\nfunction b() {}\nexport { a as b2, b };\nexport default function dflt() {}\nexport class K {}\nexport function over(x: string): void;\nexport function over(x: any) {}\n"),
                    ("swap.js", "export function f() {}\nfunction g() {}\nfunction h() {}\nexport { g as h, h as g };\nexport default wrap(f);\n"),
                    ("cjs.js", "function target() {}\nfunction wrapped() {}\nmodule.exports = { target, alias: target, wrapped: wrap(wrapped) };\n"),
                    ("late.js", "function target() {}\nmodule.exports = { target };\nmodule.exports.target = 1;\n"),
                    ("spread.js", "function target() {}\nmodule.exports = { target, ...x };\n"),
                    (main, body),
                ],
                "value",
            )
            .into_iter()
            .filter(|r| r.starts_with(&format!("{main}#t ")))
            .collect::<Vec<_>>()
        };
        for main in ["m.js", "m.ts", "m.tsx"] {
            let v = |body: &str| files(main, body);
            let one = |t: &str| vec![format!("{main}#t → {t}")];
            assert_eq!(v("function target() {}\nfunction t() { apply(target); }\n"), one(&format!("{main}#target")));
            assert_eq!(v("const target = () => 1;\nfunction t() { new X(target); }\n"), one(&format!("{main}#target")));
            assert_eq!(v("import { target } from './esm';\nexport function t() { apply(target); }\n"), one("esm.ts#target"));
            assert_eq!(v("import { arrow as q } from './esm';\nexport function t() { apply(q); }\n"), one("esm.ts#arrow"));
            assert_eq!(v("import { b2 } from './esm';\nexport function t() { apply(b2); }\n"), one("esm.ts#a"));
            assert_eq!(v("import any from './esm';\nexport function t() { apply(any); }\n"), one("esm.ts#dflt"));
            assert_eq!(v("import { g } from './swap';\nexport function t() { apply(g); }\n"), one("swap.js#h"));
            assert_eq!(v("const { target } = require('./cjs');\nfunction t() { apply(target); }\n"), one("cjs.js#target"));
            assert_eq!(v("const { alias: z } = require('./cjs');\nfunction t() { apply(z); }\n"), one("cjs.js#target"));
            for body in [
                "function target() {}\nfunction t(target) { apply(target); }\n",
                "function target() {}\nfunction t() { const target = 1; apply(target); }\n",
                "function target() {}\nfunction t() { { let target = 1; apply(target); } }\n",
                "function target() {}\nfunction t() { try {} catch (target) { apply(target); } }\n",
                "function target() {}\nfunction t() { const [target] = x; apply(target); }\n",
                "function target() {}\nfunction t() { apply(target); var target; }\n",
                "function target() {}\ntarget = wrap(target);\nfunction t() { apply(target); }\n",
                "let target = () => 1;\nfunction s() { target = 2; }\nfunction t() { apply(target); }\n",
                "const target = wrap(() => 1);\nfunction t() { apply(target); }\n",
                "class K {}\nfunction t() { apply(K); }\n",
                "function t() { apply(target); }\n",
                "function target() {}\nfunction t() { eval(x); apply(target); }\n",
                "function target() {}\nfunction t() { apply(target()); apply(x.target); apply(...target); target(1); }\n",
                "import { loose, K, missing, over } from './esm';\nexport function t() { apply(loose, K, missing, over); }\n",
                "import dflt from './swap';\nexport function t() { apply(dflt); }\n",
                "import { target } from './nowhere';\nexport function t() { apply(target); }\n",
                "import { target } from 'lodash';\nexport function t() { apply(target); }\n",
                "import * as target from './esm';\nexport function t() { apply(target); }\n",
                "const { wrapped } = require('./cjs');\nfunction t() { apply(wrapped); }\n",
                "const { target } = require('./late');\nfunction t() { apply(target); }\n",
                "const { target } = require('./spread');\nfunction t() { apply(target); }\n",
                "let { target } = require('./cjs');\ntarget = 1;\nfunction t() { apply(target); }\n",
                "function u() { const { target } = require('./cjs'); }\nfunction t() { apply(target); }\n",
                "function target() {}\nglobalThis.target = 1;\nfunction t() { apply(target); }\n",
                "function target() {}\nwindow['target'] = 1;\nfunction t() { apply(target); }\n",
                "function target() {}\nwindow[k] = 1;\nfunction t() { apply(target); }\n",
                "function target() {}\nObject.assign(globalThis, x);\nfunction t() { apply(target); }\n",
                "function target() {}\nnew Function('x')();\nfunction t() { apply(target); }\n",
                "require('./cjs').target = 1;\nconst { target } = require('./cjs');\nfunction t() { apply(target); }\n",
                "const m = require('./cjs');\nm.target = 1;\nconst { target } = require('./cjs');\nfunction t() { apply(target); }\n",
                "function require() {}\nconst { target } = require('./cjs');\nfunction t() { apply(target); }\n",
            ] {
                assert_eq!(v(body), Vec::<String>::new(), "{main}: {body}");
            }
        }
        assert_eq!(files("m.jsx", "import { target } from './esm';\nexport function t() { return <B onClick={target} x={other} />; }\n"), ["m.jsx#t → esm.ts#target"]);
        assert_eq!(files("m.js", "function target() {}\nfunction t(o) { with (o) { apply(target); } }\n"), Vec::<String>::new());
        // the TYPE Function is not code built from text
        assert_eq!(files("m.ts", "function target() {}\nexport function t(f: Function) { apply(target); }\n"), ["m.ts#t → m.ts#target"]);
        assert_eq!(files("m.ts", "import type { target } from './esm';\nexport function t() { apply(target as any); }\n"), Vec::<String>::new());
    }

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
