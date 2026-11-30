//! PHP names across files: what a call, a callable or a supertype names, from what every PHP file says it
//! declares (its `=php:` table, see okcode-treesitter/src/php.rs).
//!
//! PHP has no imports: a file sees whatever was loaded before it, and what was loaded is not written down.
//! So across files there are two tiers, never merged:
//!   - `resolved`: the file itself defines it unconditionally, requires the file that does (`require`),
//!     imports the class through PSR-4 (`import`), or the lookup never leaves the class it is written in;
//!   - `unique-name`: the workspace has exactly ONE definition of that name (any letter case). `via` says
//!     `unique-name`, or `unique-name-guarded` when that one is conditional (`if (!function_exists())`,
//!     pluggable): another may be loaded instead from outside the workspace.
//! Two definitions, a PHP builtin of the name, a name written in another letter case, a dynamic name: not bound.
//!
//! Definitions are rows of the link table (`kind: "phpdef"`, `name` = `\f:lower` or `\c:lower`), so one
//! name is one index lookup. What a file's answers depended on is `phpdep` rows (`\d:` + the same key), except
//! functions called by their plain name: those call rows carry the name themselves.
use super::calls::{is_kind, Imports};
use crate::error::Result;
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::OnceLock;

pub(crate) const UNIQUE: &str = "unique-name";
const PRIVATE: u64 = 1;
const PROTECTED: u64 = 2;
const FINAL: u64 = 8;
const ABSTRACT: u64 = 16;
const MAX_CHAIN: usize = 50;

pub(crate) fn is_builtin(lower: &str) -> bool {
    static B: OnceLock<HashSet<&'static str>> = OnceLock::new();
    B.get_or_init(|| include_str!("php_builtins.txt").lines().filter(|l| !l.starts_with('#')).flat_map(str::split_whitespace).collect()).contains(lower)
}

pub(crate) fn fn_key(fqn: &str) -> String {
    format!("\\f:{}", fqn.to_ascii_lowercase())
}
pub(crate) fn class_key(fqn: &str) -> String {
    format!("\\c:{}", fqn.to_ascii_lowercase())
}
fn base(fqn: &str) -> &str {
    fqn.rsplit('\\').next().unwrap_or(fqn)
}

/// One definition: a function or a class-like.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Def {
    pub file: String,
    pub fqn: String,
    pub path: String,
    pub flat: bool,
    /// "" for a function, else class / trait / interface / enum / alias
    pub kind: String,
    parent: Option<String>,
    ifaces: Vec<String>,
    traits: Vec<String>,
    adapts: bool,
    is_final: bool,
    /// lowercase name → (name, flags)
    methods: BTreeMap<String, (String, u64)>,
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect()
}

impl Def {
    fn function(file: &str, v: &Value) -> Option<Def> {
        Some(Def { file: file.into(), fqn: v[0].as_str()?.into(), flat: v[1] == 1, path: v[2].as_str()?.into(), kind: String::new(), parent: None, ifaces: vec![], traits: vec![], adapts: false, is_final: false, methods: BTreeMap::new() })
    }
    fn class(file: &str, v: &Value) -> Option<Def> {
        let methods = v["m"].as_array().into_iter().flatten().filter_map(|m| Some((m[0].as_str()?.to_ascii_lowercase(), (m[0].as_str()?.to_string(), m[1].as_u64()?)))).collect();
        Some(Def {
            file: file.into(),
            fqn: v["n"].as_str()?.into(),
            path: v["path"].as_str()?.into(),
            flat: v["flat"] == true,
            kind: v["k"].as_str()?.into(),
            parent: v["p"].as_str().map(String::from),
            ifaces: strs(&v["i"]),
            traits: strs(&v["t"]),
            adapts: v["ad"] == true,
            is_final: v["final"] == true || v["k"] == "enum",
            methods,
        })
    }
    fn target(&self) -> String {
        format!("{}#{}", self.file, self.path)
    }
    fn key(&self) -> String {
        if self.kind.is_empty() { fn_key(&self.fqn) } else { class_key(&self.fqn) }
    }
}

/// A file's table, parsed.
pub(crate) struct Table {
    /// None: several namespaces
    ns: Option<String>,
    use_fn: HashMap<String, String>,
    use_class: HashMap<String, String>,
    pub defs: Vec<Def>,
    classes: Vec<Def>,
    /// the raw definitions, as stored
    raw: Vec<(String, Value)>,
}

impl Table {
    pub fn of(file: &str, refs: &[Value]) -> Table {
        let text = refs.iter().filter(|r| r["name"] == "php").filter_map(|r| r["of"].as_str()?.strip_prefix("=php:")).next();
        let v: Value = text.and_then(|t| serde_json::from_str(t).ok()).unwrap_or(json!({ "ns": "" }));
        let pairs = |k: &str| v[k].as_array().into_iter().flatten().filter_map(|p| Some((p[0].as_str()?.to_string(), p[1].as_str()?.to_string()))).collect();
        let mut raw = Vec::new();
        for f in v["f"].as_array().into_iter().flatten() {
            raw.push((fn_key(f[0].as_str().unwrap_or("")), f.clone()));
        }
        for c in v["c"].as_array().into_iter().flatten() {
            raw.push((class_key(c["n"].as_str().unwrap_or("")), c.clone()));
        }
        for a in v["al"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            raw.push((class_key(a), json!({ "n": a, "k": "alias", "path": a })));
        }
        let classes: Vec<Def> = v["c"].as_array().into_iter().flatten().filter_map(|c| Def::class(file, c)).collect();
        let defs = raw.iter().filter_map(|(k, d)| def_of(file, k, d)).collect();
        Table { ns: v["ns"].as_str().map(String::from), use_fn: pairs("uf"), use_class: pairs("uc"), defs, classes, raw }
    }
    /// The rows other files look these definitions up by.
    pub fn rows(&self, file: &str) -> Vec<Value> {
        self.raw.iter().map(|(k, d)| json!({ "kind": "phpdef", "file": file, "line": 0, "name": k, "d": d })).collect()
    }
    /// key → content, for telling what a file's edit changed.
    pub fn content(&self) -> BTreeMap<String, Vec<String>> {
        content(self.raw.iter().map(|(k, d)| (k.clone(), d.to_string())))
    }
    fn class_name(&self, written: &str) -> Option<String> {
        let ns = self.ns.as_deref()?;
        if let Some(f) = written.strip_prefix('\\') {
            return Some(f.to_string());
        }
        let (head, rest) = written.split_once('\\').map_or((written, None), |(h, r)| (h, Some(r)));
        if head.eq_ignore_ascii_case("namespace") {
            return None;
        }
        Some(match (self.use_class.get(&head.to_ascii_lowercase()), rest) {
            (Some(f), None) => f.clone(),
            (Some(f), Some(r)) => format!("{f}\\{r}"),
            (None, _) if ns.is_empty() => written.to_string(),
            (None, _) => format!("{ns}\\{written}"),
        })
    }
}

fn def_of(file: &str, key: &str, d: &Value) -> Option<Def> {
    if key.starts_with("\\f:") { Def::function(file, d) } else { Def::class(file, d) }
}
fn content(it: impl Iterator<Item = (String, String)>) -> BTreeMap<String, Vec<String>> {
    let mut m: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, d) in it {
        m.entry(k).or_default().push(d);
    }
    m
}
/// The same from a file's stored rows.
pub(crate) fn stored_content(rows: &[Value]) -> BTreeMap<String, Vec<String>> {
    content(rows.iter().filter(|r| is_kind(r, "phpdef")).filter_map(|r| Some((r["name"].as_str()?.to_string(), r["d"].to_string()))))
}

/// Every definition of a name, from the files being resolved and, for the rest, the link table.
#[derive(Default)]
pub(crate) struct Defs<'a> {
    /// files being resolved or gone: their stored rows say nothing
    pub fresh_files: HashSet<String>,
    pub fresh: HashMap<String, Vec<Def>>,
    /// None: nothing is stored that `fresh` does not have
    pub store: Option<&'a crate::store::Store>,
    cache: RefCell<HashMap<String, Rc<Vec<Def>>>>,
}

impl Defs<'_> {
    pub fn add(&mut self, t: &Table) {
        for d in &t.defs {
            self.fresh.entry(d.key()).or_default().push(d.clone());
        }
    }
    fn all(&self, key: &str) -> Rc<Vec<Def>> {
        if let Some(x) = self.cache.borrow().get(key) {
            return x.clone();
        }
        let mut out = self.fresh.get(key).cloned().unwrap_or_default();
        if let Some(st) = self.store {
            // a lookup that fails must not make a name look unique
            match st.calls_where("name", key, None) {
                Ok((rows, _)) => out.extend(rows.iter().filter(|r| is_kind(r, "phpdef")).filter_map(|r| {
                    let file = r["file"].as_str()?;
                    if self.fresh_files.contains(file) { None } else { def_of(file, key, &r["d"]) }
                })),
                Err(_) => out.extend([0, 1].map(|_| Def { kind: "alias".into(), ..Def::function("", &json!(["", 0, ""])).expect("shape") })),
            }
        }
        let out = Rc::new(out);
        self.cache.borrow_mut().insert(key.to_string(), out.clone());
        out
    }
}

/// How sure a lookup is so far.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Sure {
    Yes,
    Unique,
    Guarded,
}
impl Sure {
    fn max(self, o: Sure) -> Sure {
        if o > self { o } else { self }
    }
    fn say(self, via: &'static str) -> (&'static str, &'static str) {
        match self {
            Sure::Yes => ("resolved", via),
            Sure::Unique => (UNIQUE, "unique-name"),
            Sure::Guarded => (UNIQUE, "unique-name-guarded"),
        }
    }
}

pub(crate) type Answer = (&'static str, &'static str, Option<String>);

/// One file's lookups.
pub(crate) struct File<'a> {
    rel: &'a str,
    t: Table,
    defs: &'a Defs<'a>,
    /// the files this one's own includes / PSR-4 imports reach
    required: HashSet<&'a str>,
    imported: HashSet<&'a str>,
    /// definition keys the answers depended on (functions called by their own name apart)
    deps: RefCell<BTreeSet<String>>,
    /// (name, receiver or "", line) → (bare sites seen there, the facts stated for them)
    sites: HashMap<(String, String, i64), (usize, Vec<String>)>,
}

const NONE: Answer = ("ambiguous", "name", None);

impl<'a> File<'a> {
    pub fn new(rel: &'a str, refs: &[Value], defs: &'a Defs<'a>, edges: &'a dyn Imports) -> File<'a> {
        let t = Table::of(rel, refs);
        let (mut required, mut imported) = (HashSet::new(), HashSet::new());
        for e in edges.imports_of(rel).iter().filter(|e| !e.to.is_empty()) {
            if e.kind.as_deref() == Some("require") { required.insert(e.to.as_str()) } else { imported.insert(e.to.as_str()) };
        }
        let mut sites: HashMap<(String, String, i64), (usize, Vec<String>)> = HashMap::new();
        for r in refs {
            let (Some(name), Some(line)) = (r["name"].as_str(), r["line"].as_i64()) else { continue };
            match r["kind"].as_str() {
                None | Some("call") => sites.entry((name.into(), r["recv"].as_str().unwrap_or("").into(), line)).or_default().0 += 1,
                Some("bind") => {
                    let of = r["of"].as_str().unwrap_or("");
                    if let Some(q) = of.strip_prefix("=q:") {
                        sites.entry((name.into(), String::new(), line)).or_default().1.push(q.to_string());
                    } else if let Some((recv, x)) = of.strip_prefix("=in:").and_then(|x| x.split_once(':')) {
                        sites.entry((name.into(), recv.into(), line)).or_default().1.push(x.to_string());
                    }
                }
                _ => {}
            }
        }
        File { rel, t, defs, required, imported, deps: Default::default(), sites }
    }

    /// The one fact every site of this (name, receiver, line) states: Ok(None) when none states any.
    fn fact(&self, name: &str, recv: &str, line: i64) -> std::result::Result<Option<&str>, ()> {
        match self.sites.get(&(name.to_string(), recv.to_string(), line)) {
            None => Ok(None),
            Some((_, f)) if f.is_empty() => Ok(None),
            Some((n, f)) if f.len() == *n && f.iter().all(|x| *x == f[0]) => Ok(Some(&f[0])),
            Some(_) => Err(()),
        }
    }

    /// A call: the answer, and the caller when the extractor knows it better than lines do.
    pub fn call(&self, name: &str, recv: Option<&str>, line: i64) -> (Answer, Option<String>) {
        let none = (("ambiguous", if recv.is_some() { "receiver" } else { "name" }, None), None);
        match recv {
            None => {
                let Ok(q) = self.fact(name, "", line) else { return none };
                (match q {
                    Some("?") => NONE,
                    Some(fqn) => self.function(&[fqn.to_string()], name),
                    None => self.bare(name),
                }, None)
            }
            Some(r @ ("$this" | "self" | "static" | "parent")) => {
                let Ok(Some(x)) = self.fact(name, r, line) else { return none };
                let Some((i, m)) = x.split_once(':') else { return none };
                let Some(c) = i.parse::<usize>().ok().and_then(|i| self.t.classes.get(i)) else { return none };
                let caller = Some(format!("{}.{m}", c.path));
                let got = if r == "parent" { self.parent(c, Sure::Yes).and_then(|(p, s)| self.method(&p, name, s, c)) } else { self.method(c, name, Sure::Yes, c) };
                let say = |(t, s, fixed): (String, Sure, bool)| {
                    // `static::m()`: whichever class was called decides, unless no subclass can replace m
                    let late = r == "static" && !fixed;
                    let (st, via) = s.say(match r { "$this" => "this", "self" => "self", "static" if late => "late-bound", "static" => "static", _ => "parent" });
                    (st, if late && st == UNIQUE { "unique-name-late-bound" } else { via }, Some(t))
                };
                (got.map_or(("ambiguous", "receiver", None), say), caller)
            }
            Some(r) if r.starts_with(['$', '?']) => none,
            Some(r) => {
                let caller = match self.fact(name, r, line) {
                    Ok(Some(x)) => x.split_once(':').and_then(|(i, m)| Some(format!("{}.{m}", self.t.classes.get(i.parse::<usize>().ok()?)?.path))),
                    _ => None,
                };
                let got = self.t.class_name(r).and_then(|f| self.class(&f, self.rel)).filter(|(c, _)| c.kind == "class" || c.kind == "enum").and_then(|(c, s)| {
                    let (t, s, flags, decl) = self.find(&c, name, s, 0)?;
                    // from outside, a hidden method is __callStatic's business
                    if flags & (PRIVATE | PROTECTED) != 0 {
                        // the class whose method this very call is written in (none in a closure or a plain function)
                        let inside = self.fact(name, r, line).ok().flatten().and_then(|x| self.t.classes.get(x.split(':').next()?.parse::<usize>().ok()?));
                        let ok = inside.is_some_and(|c| if flags & PRIVATE != 0 { c.fqn == decl } else { c.fqn == decl || self.inherits(c, &decl) });
                        if !ok {
                            return None;
                        }
                    }
                    Some((t, s))
                });
                (got.map_or(("ambiguous", "receiver", None), |(t, s)| { let (st, via) = s.say("static"); (st, via, Some(t)) }), caller)
            }
        }
    }
    fn inherits(&self, c: &Def, from: &str) -> bool {
        let mut at = c.clone();
        for _ in 0..MAX_CHAIN {
            match self.parent(&at, Sure::Yes) {
                Some((p, _)) if p.fqn == from => return true,
                Some((p, _)) => at = p,
                None => return false,
            }
        }
        false
    }

    fn bare(&self, name: &str) -> Answer {
        if name.starts_with('$') {
            return NONE;
        }
        let Some(ns) = self.t.ns.as_deref() else { return NONE };
        let low = name.to_ascii_lowercase();
        if let Some(fqn) = self.t.use_fn.get(&low) {
            return self.function(std::slice::from_ref(fqn), name);
        }
        if ns.is_empty() { self.function(&[name.to_string()], name) } else { self.function(&[format!("{ns}\\{name}"), name.to_string()], name) }
    }

    /// The function the first of `names` (fully qualified) that anything defines certainly or uniquely is.
    fn function(&self, names: &[String], written: &str) -> Answer {
        for (i, fqn) in names.iter().enumerate() {
            let key = fn_key(fqn);
            // (a call under the function's own name is found again by its row's name)
            if !base(fqn).eq_ignore_ascii_case(written) {
                self.deps.borrow_mut().insert(key.clone());
            }
            let all = self.defs.all(&key);
            let here: Vec<&Def> = all.iter().filter(|d| d.file == self.rel).collect();
            if let [d] = here[..] {
                if d.flat {
                    return ("resolved", "local", Some(d.target()));
                }
            }
            if all.is_empty() {
                continue;
            }
            let [d] = &all[..] else { return NONE };
            if d.fqn != *fqn || (!fqn.contains('\\') && is_builtin(&fqn.to_ascii_lowercase())) {
                return NONE;
            }
            let sure = match d.flat {
                false => Sure::Guarded,
                // a namespaced call that falls back to the global function: nothing here shows the namespace has none
                true if i == 0 && self.required.contains(d.file.as_str()) => Sure::Yes,
                true => Sure::Unique,
            };
            let (st, via) = sure.say("require");
            return (st, via, Some(d.target()));
        }
        NONE
    }

    /// The class a fully qualified name is, seen from `from`.
    fn class(&self, fqn: &str, from: &str) -> Option<(Def, Sure)> {
        self.deps.borrow_mut().insert(class_key(fqn));
        let all = self.defs.all(&class_key(fqn));
        let here: Vec<&Def> = all.iter().filter(|d| d.file == from).collect();
        if let [d] = here[..] {
            if d.flat && d.kind != "alias" {
                return Some((d.clone(), Sure::Yes));
            }
        }
        let [d] = &all[..] else { return None };
        if d.fqn != fqn || d.kind == "alias" {
            return None;
        }
        let sure = match d.flat {
            false => Sure::Guarded,
            true if from == self.rel && (self.required.contains(d.file.as_str()) || (self.imported.contains(d.file.as_str()) && self.t.use_class.values().any(|f| f == fqn))) => Sure::Yes,
            true => Sure::Unique,
        };
        Some((d.clone(), sure))
    }
    fn parent(&self, c: &Def, s: Sure) -> Option<(Def, Sure)> {
        let (p, s2) = self.class(c.parent.as_deref()?, &c.file)?;
        (p.kind == "class").then(|| (p, s.max(s2)))
    }
    /// The method `name` found from class `c` up, as code inside `scope` may call it: (target, how sure,
    /// whether no subclass can replace it).
    fn method(&self, c: &Def, name: &str, s: Sure, scope: &Def) -> Option<(String, Sure, bool)> {
        let (t, s, flags, decl) = self.find(c, name, s, 0)?;
        (flags & PRIVATE == 0 || decl == scope.fqn).then_some((t, s, flags & (PRIVATE | FINAL) != 0 || c.is_final))
    }
    /// (target, how sure, flags, the declaring class)
    fn find(&self, c: &Def, name: &str, s: Sure, depth: usize) -> Option<(String, Sure, u64, String)> {
        if depth > MAX_CHAIN {
            return None;
        }
        let low = name.to_ascii_lowercase();
        if let Some((n, flags)) = c.methods.get(&low) {
            return (n == name).then(|| (format!("{}.{n}", c.target()), s, *flags, c.fqn.clone()));
        }
        if !c.traits.is_empty() {
            if c.adapts {
                return None;
            }
            let mut hits: Vec<(Def, bool)> = Vec::new();
            let mut sure = s;
            for t in &c.traits {
                let (t, s2) = self.class(t, &c.file)?;
                if t.kind != "trait" {
                    return None;
                }
                sure = sure.max(s2);
                if let Some(concrete) = self.declares(&t, &low, 0)? {
                    hits.push((t, concrete));
                }
            }
            // a concrete one is the class's own; an abstract one only demands what the class or a parent has
            let concrete: Vec<&Def> = hits.iter().filter(|h| h.1).map(|h| &h.0).collect();
            let from = match (&concrete[..], &hits[..]) {
                ([t], _) => Some(*t),
                ([], []) => None,
                ([], _) if c.parent.is_some() => {
                    let (p, s2) = self.parent(c, sure)?;
                    return self.find(&p, name, s2, depth + 1);
                }
                ([], [(t, _)]) => Some(t),
                _ => return None,
            };
            if let Some(t) = from {
                let (target, s, flags, _) = self.find(t, name, sure, depth + 1)?;
                // a trait's method is the using class's own
                return Some((target, s, flags, c.fqn.clone()));
            }
            let (p, s2) = self.parent(c, sure)?;
            return self.find(&p, name, s2, depth + 1);
        }
        let (p, s) = self.parent(c, s)?;
        self.find(&p, name, s, depth + 1)
    }
    /// Whether a trait, or one it uses, has the method, and a concrete one (None: cannot tell).
    fn declares(&self, t: &Def, low: &str, depth: usize) -> Option<Option<bool>> {
        if depth > MAX_CHAIN || t.adapts {
            return None;
        }
        if let Some((_, flags)) = t.methods.get(low) {
            return Some(Some(flags & ABSTRACT == 0));
        }
        let mut got = None;
        for u in &t.traits {
            let (u, _) = self.class(u, &t.file)?;
            got = got.max(self.declares(&u, low, depth + 1)?);
        }
        Some(got)
    }

    /// A callable value (`gf:` / `gm:` facts).
    pub fn value(&self, name: &str, fact: &str) -> Option<Answer> {
        if let Some(fqn) = fact.strip_prefix("gf:") {
            self.deps.borrow_mut().insert(fn_key(fqn));
            return Some(self.function(&[fqn.to_string()], name)).filter(|a| a.2.is_some());
        }
        let x = fact.strip_prefix("gm:")?;
        let local = x.strip_prefix("this:").or_else(|| x.strip_prefix("self:")).and_then(|i| i.parse::<usize>().ok()).and_then(|i| self.t.classes.get(i));
        let (t, s, _) = match local {
            Some(c) => self.method(c, name, Sure::Yes, c)?,
            None => {
                let (c, s) = self.class(x, self.rel).filter(|(c, _)| c.kind == "class" || c.kind == "enum")?;
                let (t, s, flags, _) = self.find(&c, name, s, 0)?;
                if flags & (PRIVATE | PROTECTED) != 0 {
                    return None; // callable only from inside: which scope calls it is unknown
                }
                (t, s, true)
            }
        };
        let (st, via) = s.say("callable");
        Some((st, via, Some(t)))
    }

    /// A supertype written in `of`'s declaration.
    pub fn supertype(&self, name: &str, of: &str) -> Answer {
        let mut hits: BTreeSet<&str> = BTreeSet::new();
        for c in self.t.classes.iter().filter(|c| base(&c.fqn) == of) {
            hits.extend(c.parent.iter().chain(&c.ifaces).map(String::as_str).filter(|f| base(f).eq_ignore_ascii_case(name)));
            // an alias: `use A as B; class C extends B`
            if let Some(full) = self.t.use_class.get(&name.to_ascii_lowercase()) {
                hits.extend(c.parent.iter().chain(&c.ifaces).filter(|f| *f == full).map(String::as_str));
            }
        }
        let [fqn] = hits.into_iter().collect::<Vec<_>>()[..] else { return NONE };
        match self.class(fqn, self.rel) {
            Some((c, s)) => {
                let (st, via) = s.say(if c.file == self.rel { "local" } else { "import" });
                (st, via, Some(c.target()))
            }
            None => NONE,
        }
    }

    /// The rows this file adds: its definitions, and what its answers depended on.
    pub fn rows(&self) -> Vec<Value> {
        let mut out = self.t.rows(self.rel);
        out.extend(self.deps.borrow().iter().map(|k| {
            let mut m = Map::new();
            m.insert("kind".into(), json!("phpdep"));
            m.insert("file".into(), json!(self.rel));
            m.insert("line".into(), json!(0));
            m.insert("name".into(), json!(format!("\\d:{k}")));
            Value::Object(m)
        }));
        out
    }
}

/// The files whose answers depended on one of `keys`, through the link table's name index.
pub(crate) fn dependents(store: &crate::store::Store, changed: &BTreeMap<String, BTreeSet<String>>) -> Result<HashSet<String>> {
    let mut out = HashSet::new();
    let file = |r: &Value| r["file"].as_str().map(String::from);
    for (key, names) in changed {
        out.extend(store.calls_where("name", &format!("\\d:{key}"), None)?.0.iter().filter(|r| is_kind(r, "phpdep")).filter_map(file));
        if !key.starts_with("\\f:") {
            continue;
        }
        // callers write the name as some definition does: this one, or another that shares it in another letter case
        let mut names = names.clone();
        for r in store.calls_where("name", key, None)?.0.iter().filter(|r| is_kind(r, "phpdef")) {
            names.extend(r["d"][0].as_str().map(|x| base(x).to_string()));
        }
        for n in &names {
            let (rows, _) = store.calls_where("name", n, None)?;
            out.extend(rows.iter().filter(|r| is_kind(r, "call")).filter(|r| bare_site(r)).filter_map(file).filter(|f| is_php(f)));
        }
    }
    Ok(out)
}

/// Whether a stored call row holds a call with no receiver.
fn bare_site(r: &Value) -> bool {
    match r["at"].as_array() {
        Some(at) => at.iter().any(|x| x[2].is_null()),
        None => r["recv"].is_null(),
    }
}

pub(crate) fn is_php(rel: &str) -> bool {
    okcode_analysis::lang_of(rel) == "php"
}

/// key → the names its definitions are written with.
pub(crate) fn changed_names(old: &BTreeMap<String, Vec<String>>, new: &BTreeMap<String, Vec<String>>, into: &mut BTreeMap<String, BTreeSet<String>>) {
    for k in old.keys().chain(new.keys()) {
        if old.get(k) == new.get(k) {
            continue;
        }
        let e = into.entry(k.clone()).or_default();
        for d in old.get(k).into_iter().chain(new.get(k)).flatten() {
            if let Some(n) = serde_json::from_str::<Value>(d).ok().and_then(|v| v[0].as_str().or(v["n"].as_str()).map(|x| base(x).to_string())) {
                e.insert(n);
            }
        }
    }
}
