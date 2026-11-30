//! Look-up commands: structure, find, refs, importers, grep, glob, outline, ask, packages, read, read-at.
//! Plus the helpers edit.rs shares: the workspace context (`Ws`), flag values as the JS passes
//! them, paged-array access and JS text formatting.

use crate::args::{Args, Flag};
use crate::open::truthy;
use crate::render::{err, j, js_str, out, pad, pad_str};
use crate::{need, Exit};
use okcode_core::host::{ToolHost, ToolWorkspace};
use okcode_core::tools::{ToolOptions, Tools};
use serde_json::{json, Map, Value};
use std::sync::Arc;

pub type R = Result<(), Exit>;

/// The workspace a command runs against: the okcode tool ws (its `ask` follows the active
/// profile, as the okcode ws the JS CLI holds) plus the root for the tool layer.
pub struct Ws<'a> {
    pub tw: Arc<dyn ToolWorkspace>,
    pub root: String,
    pub a: &'a Args,
}

impl Ws<'_> {
    pub fn call(&self, method: &str, args: Vec<Value>) -> Result<Value, Exit> {
        self.tw.call(method, &args).map_err(Exit::from_core)
    }
    pub fn json(&self) -> bool {
        self.a.on("json")
    }
}

/// createTools({ workspace: async () => ws, workspaces: () => [{ id: ws.id, root }] })
struct CliHost {
    tw: Arc<dyn ToolWorkspace>,
    root: String,
}

impl ToolHost for CliHost {
    fn workspace(&self, _hint: Option<&str>) -> okcode_core::Result<Option<Arc<dyn ToolWorkspace>>> {
        Ok(Some(self.tw.clone()))
    }
    fn workspaces(&self) -> Vec<Value> {
        vec![json!({ "id": self.tw.id(), "root": self.root })]
    }
}

/// lookupVia: --json prints the workspace call's result; otherwise the tool's rendering, and a
/// tool failure (text starting "(<tool>") exits 1.
fn lookup_via(w: &Ws, tool: &str, args: Value, json_fn: impl FnOnce() -> Result<Value, Exit>) -> R {
    if w.json() {
        j(&plain(&json_fn()?));
        return Ok(());
    }
    let tools = Tools::new(Arc::new(CliHost { tw: w.tw.clone(), root: w.root.clone() }), ToolOptions::default());
    let text = tools.render(tool, &args);
    out(&text);
    if text.starts_with(&format!("({tool}")) {
        return Err(Exit { code: 1, message: String::new() });
    }
    Ok(())
}

// ── values as the JS sees them ──────────────────────────────────────────

/// flags[k] as the JS value: a bare flag is `true`, otherwise the string; None = undefined.
pub fn fv(a: &Args, k: &str) -> Option<Value> {
    a.flags.get(k).map(|f| match f {
        Flag::On => Value::Bool(true),
        Flag::Val(s) => Value::String(s.clone()),
    })
}

/// An object literal whose undefined members are dropped (what reaches the native side).
pub fn obj(entries: Vec<(&str, Option<Value>)>) -> Value {
    let mut m = Map::new();
    for (k, v) in entries {
        if let Some(v) = v {
            m.insert(k.to_string(), v);
        }
    }
    Value::Object(m)
}

/// Number(s) for a CLI string (a bare flag is Number(true) = 1); None = undefined → NaN.
fn number(f: Option<&Flag>) -> f64 {
    match f {
        None => f64::NAN,
        Some(Flag::On) => 1.0,
        Some(Flag::Val(s)) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                u64::from_str_radix(h, 16).map(|n| n as f64).unwrap_or(f64::NAN)
            } else if t.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E')) {
                t.parse().unwrap_or(f64::NAN)
            } else if t == "Infinity" || t == "+Infinity" {
                f64::INFINITY
            } else if t == "-Infinity" {
                f64::NEG_INFINITY
            } else {
                f64::NAN
            }
        }
    }
}

/// `Number(flags[k]) || d`
pub fn num_or(a: &Args, k: &str, d: f64) -> Value {
    let n = number(a.flags.get(k));
    jnum(if n == 0.0 || n.is_nan() { d } else { n })
}

/// Number(s) of a positional (undefined → NaN, which reaches the native side as null)
fn num_pos(s: Option<&String>) -> Value {
    let n = number(s.map(|s| Flag::Val(s.clone())).as_ref());
    if n.is_nan() { Value::Null } else { jnum(n) }
}

fn jnum(f: f64) -> Value {
    if f.fract() == 0.0 && f.abs() < 9e15 {
        json!(f as i64)
    } else {
        serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
    }
}

/// A paged result's items: `{"$arr": [...], "$props": {...}}` or a plain array.
pub fn items(v: &Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a.clone(),
        Value::Object(o) => o.get("$arr").and_then(Value::as_array).cloned().unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// A paged result's extra property (`hits.total`, `hits.next`, …), else the object's own key.
pub fn prop<'v>(v: &'v Value, k: &str) -> &'v Value {
    static NULL: Value = Value::Null;
    match v {
        Value::Object(o) if o.contains_key("$arr") => o.get("$props").and_then(|p| p.get(k)).unwrap_or(&NULL),
        Value::Object(o) => o.get(k).unwrap_or(&NULL),
        _ => &NULL,
    }
}

/// What JSON.stringify prints for a result: a paged array is just its items (array properties
/// are not serialized), recursively.
pub fn plain(v: &Value) -> Value {
    match v {
        Value::Object(o) if o.contains_key("$arr") && o.keys().all(|k| k == "$arr" || k == "$props") => {
            Value::Array(items(v).iter().map(plain).collect())
        }
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), plain(x))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(plain).collect()),
        other => other.clone(),
    }
}

/// `${o.k}` — a missing key prints 'undefined'
pub fn u(o: &Value, k: &str) -> String {
    o.get(k).map(js_str).unwrap_or_else(|| "undefined".into())
}

/// `${v}` of a value read through `prop` / `??` chains (null prints 'null')
fn s(v: &Value) -> String {
    js_str(v)
}

/// `a || b` for display
fn or<'v>(a: &'v Value, b: &'v Value) -> &'v Value {
    if truthy(a) { a } else { b }
}

/// str.slice(0, n) in UTF-16 units
fn slice16(t: &str, n: usize) -> String {
    let u: Vec<u16> = t.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&u)
}

/// Number#toLocaleString() for en-US: thousands separators, at most 3 decimals.
fn locale(v: &Value) -> String {
    let Some(f) = v.as_f64() else { return s(v) };
    if !f.is_finite() {
        return if f.is_nan() { "NaN".into() } else if f > 0.0 { "∞".into() } else { "-∞".into() };
    }
    let r = (f * 1000.0).round() / 1000.0;
    let neg = r < 0.0;
    let txt = format!("{}", r.abs());
    let (int, frac) = txt.split_once('.').map(|(i, f)| (i.to_string(), Some(f.to_string()))).unwrap_or((txt.clone(), None));
    let mut g = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            g.push(',');
        }
        g.push(c);
    }
    format!("{}{g}{}", if neg { "-" } else { "" }, frac.map(|f| format!(".{f}")).unwrap_or_default())
}

// ── commands ────────────────────────────────────────────────────────────

pub fn structure(w: &Ws) -> R {
    let st = w.call("structure", vec![json!({ "dir": fv(w.a, "dir").filter(truthy).unwrap_or(Value::Null) })])?;
    if w.json() {
        j(&plain(&st));
        return Ok(());
    }
    out(&format!("\n{} ({})", u(&st, "id"), w.root));
    out(&format!("  {} files · {} lines · {} symbols\n", u(&st, "files"), locale(&st["lines"]), u(&st, "symbols")));
    out("  DIRECTORY                          FILES   LINES  SYMBOLS");
    for d in items(&st["dirs"]) {
        out(&format!("  {} {} {} {}", pad(&d["dir"], 32), pad(&d["files"], 7), pad_str(&locale(&d["lines"]), 7), u(&d, "symbols")));
    }
    out("\n  LARGEST SYMBOLS (the shape a file listing hides)");
    for l in items(&st["largest"]) {
        out(&format!("  {} {} {}", pad_str(&format!("{} lines", u(&l, "lines")), 12), pad(&l["name"], 22), u(&l, "file")));
    }
    let unparsed = items(&st["unparsed"]);
    if !unparsed.is_empty() {
        out("\n  UNPARSED");
        for x in unparsed {
            out(&format!("  {} {}", pad(&x["file"], 34), u(&x, "reason")));
        }
    }
    out("");
    Ok(())
}

/// coverage: what the index did not take, or took without symbols, and why.
pub fn coverage(w: &Ws) -> R {
    let opt = |k: &str| fv(w.a, k).filter(truthy).unwrap_or(Value::Null);
    let cv = w.call("coverage", vec![json!({ "dir": opt("dir"), "lang": opt("lang"), "limit": opt("limit"), "offset": opt("offset") })])?;
    if w.json() {
        j(&plain(&cv));
        return Ok(());
    }
    let t = &cv["totals"];
    out(&format!("\n{} ({})", u(&cv, "id"), w.root));
    out(&format!(
        "  {} files · {} parsed · {} partial · {} failed · {} searchable only · {} opaque · {} skipped\n",
        u(t, "files"), u(t, "parsed"), u(t, "partial"), u(t, "failed"), u(t, "searchableOnly"), u(t, "opaque"), u(t, "skipped")
    ));
    out("  LANGUAGE           FILES  PARSED  FAILED  SEARCHABLE-ONLY");
    for l in items(&cv["byLang"]) {
        out(&format!("  {} {} {} {} {}", pad(&l["lang"], 18), pad(&l["files"], 6), pad(&l["parsed"], 7), pad(&l["failed"], 7), u(&l, "searchableOnly")));
    }
    let files = items(&cv["files"]);
    if !files.is_empty() {
        out("\n  NOT FULLY PARSED");
        for f in &files {
            out(&format!("  {} {} {}", pad(&f["state"], 16), pad(&f["file"], 34), u(f, "reason")));
        }
    }
    if truthy(&cv["truncated"]) {
        out(&format!("  [showing {} of {} — continue with --offset {}]", files.len(), u(&cv, "total"), u(&cv, "next")));
    }
    out("");
    Ok(())
}

/// The paging footer find and refs print: `[showing N of M — continue with --offset K]`.
fn footer(hits: &Value, n: usize, at_least_key: &str) {
    if truthy(prop(hits, "truncated")) && !prop(hits, "next").is_null() {
        let of = if truthy(prop(hits, "capped")) {
            let x = prop(hits, at_least_key);
            format!("at least {}", if x.is_null() { "?".into() } else { s(x) })
        } else {
            s(prop(hits, "total"))
        };
        out(&format!("  [showing {n} of {of} — continue with --offset {}]", s(prop(hits, "next"))));
        out("");
    }
}

pub fn find(w: &Ws) -> R {
    let q = need(w.a.positional.first().cloned(), "find needs a query")?;
    let opts = json!({ "kind": fv(w.a, "kind").filter(truthy).unwrap_or(Value::Null), "limit": num_or(w.a, "limit", 20.0), "offset": num_or(w.a, "offset", 0.0) });
    let hits = w.call("find", vec![json!(q), opts])?;
    if w.json() {
        j(&plain(&hits));
        return Ok(());
    }
    let list = items(&hits);
    if list.is_empty() {
        out(&format!("no match for \"{q}\""));
        return Ok(());
    }
    out("");
    for h in &list {
        out(&format!(
            "  {} {} {} {} lines{}",
            pad(&h["kind"], 9),
            pad(or(&h["path"], &h["name"]), 30),
            pad_str(&format!("{}:{}", u(h, "file"), u(h, "lines")), 42),
            u(h, "span"),
            if truthy(&h["exported"]) { "  [exported]" } else { "" }
        ));
        if truthy(&h["signature"]) {
            out(&format!("  {} {}", " ".repeat(9), s(&h["signature"])));
        }
        if truthy(&h["doc"]) {
            out(&format!("  {} {}", " ".repeat(9), slice16(&s(&h["doc"]), 120)));
        }
        out("");
    }
    // find's capped form names `total` (refs names `atLeast`)
    footer(&hits, list.len(), "total");
    Ok(())
}

pub fn refs(w: &Ws) -> R {
    let q = need(w.a.positional.first().cloned(), "refs needs a query")?;
    let hits = w.call("refs", vec![json!(q), json!({ "limit": num_or(w.a, "limit", 40.0), "offset": num_or(w.a, "offset", 0.0), "substring": w.a.on("substring") })])?;
    if w.json() {
        j(&plain(&hits));
        return Ok(());
    }
    let list = items(&hits);
    if list.is_empty() {
        out(&format!("no uses of \"{q}\""));
        return Ok(());
    }
    // new Map(): files in first-seen order
    let mut by_file: Vec<(String, Vec<&Value>)> = Vec::new();
    for h in &list {
        let f = u(h, "file");
        match by_file.iter_mut().find(|(k, _)| *k == f) {
            Some((_, v)) => v.push(h),
            None => by_file.push((f, vec![h])),
        }
    }
    out(&format!("\n{} use(s) of \"{q}\" (ranked: local, imported, textual; [call] = an actual call site)\n", list.len()));
    for (file, hs) in by_file {
        out(&format!("  {file}"));
        for h in hs {
            let tag = format!("{}{}", u(h, "label"), if truthy(&h["call"]) { ", call" } else { "" });
            out(&format!("    {} {} [{tag}]  {}", pad(&h["line"], 6), pad_str(&format!("in {}", u(h, "symbol")), 26), u(h, "text")));
        }
        out("");
    }
    footer(&hits, list.len(), "atLeast");
    Ok(())
}

pub fn importers(w: &Ws) -> R {
    let file = need(w.a.positional.first().cloned(), "importers needs <file>")?;
    let r = w.call("importers", vec![json!(file), json!({ "limit": num_or(w.a, "limit", 40.0), "offset": num_or(w.a, "offset", 0.0) })])?;
    if w.json() {
        j(&plain(&r));
        return Ok(());
    }
    if !truthy(&r["ok"]) {
        out(&u(&r, "reason"));
        return Err(Exit { code: 1, message: String::new() });
    }
    let list = items(&r["importers"]);
    if list.is_empty() {
        out(&format!("nothing in {} imports it (resolved edges only — see refs for a text scan)", u(&r, "file")));
        return Ok(());
    }
    let more = if truthy(&r["truncated"]) {
        format!(" (showing {} from offset {} — continue with --offset {})", list.len(), u(&r, "offset"), u(&r, "next"))
    } else {
        String::new()
    };
    out(&format!("\n{} importer(s) of {}{more}\n", u(&r, "total"), u(&r, "file")));
    for i in &list {
        let kind = if truthy(&i["kind"]) { format!("  {}", s(&i["kind"])) } else { String::new() };
        let via = if truthy(&i["via"]) { format!("  (via {})", s(&i["via"])) } else { String::new() };
        let names = if truthy(&i["names"]) {
            format!("  {}", items(&i["names"]).iter().map(|n| if n["local"].is_null() { String::new() } else { s(&n["local"]) }).collect::<Vec<_>>().join(", "))
        } else {
            String::new()
        };
        out(&format!("  {}:{}{kind}{via}{names}", u(i, "file"), u(i, "line")));
    }
    Ok(())
}

fn split_list(v: Value) -> Value {
    match okcode_core::analysis::grep::split_list(&v) {
        Some(l) => json!(l),
        None => Value::Null,
    }
}

pub fn grep(w: &Ws) -> R {
    let a = w.a;
    let pattern = need(a.positional.first().cloned(), "grep needs a pattern")?;
    let kase = if a.on("case-sensitive") { json!(true) } else if a.on("smart-case") { json!("smart") } else { json!(false) };
    let glob = split_list(fv(a, "glob").unwrap_or(Value::Null));
    let paths = split_list(fv(a, "path").unwrap_or(Value::Null));
    let args = obj(vec![
        ("pattern", Some(json!(pattern))),
        ("regex", Some(json!(a.on("regex")))),
        ("case_sensitive", Some(kase.clone())),
        ("glob", Some(glob.clone())),
        ("paths", Some(paths.clone())),
        ("context", fv(a, "context")),
        ("before", fv(a, "before")),
        ("after", fv(a, "after")),
        ("max_matches", fv(a, "max")),
        ("max_per_file", fv(a, "max-per-file")),
        ("limit", fv(a, "limit")),
        ("output", fv(a, "output")),
        ("page", fv(a, "page")),
        ("offset", fv(a, "offset")),
    ]);
    lookup_via(w, "code_grep", args, || {
        let opts = obj(vec![
            ("regex", Some(json!(a.on("regex")))),
            ("caseSensitive", Some(kase)),
            ("glob", Some(glob)),
            ("paths", Some(paths)),
            ("context", fv(a, "context")),
            ("before", fv(a, "before")),
            ("after", fv(a, "after")),
            ("maxMatches", fv(a, "max")),
            ("maxPerFile", fv(a, "max-per-file")),
            ("maxFiles", fv(a, "limit")),
            ("output", fv(a, "output")),
            ("page", fv(a, "page")),
            ("offset", fv(a, "offset")),
        ]);
        w.call("grep", vec![json!(pattern), opts])
    })
}

pub fn glob(w: &Ws) -> R {
    let a = w.a;
    let pats = split_list(json!(a.positional));
    if pats.is_null() {
        return Err(Exit::fail("glob needs a pattern".into()));
    }
    let args = obj(vec![("pattern", Some(pats.clone())), ("limit", fv(a, "limit")), ("offset", fv(a, "offset"))]);
    lookup_via(w, "code_glob", args, || {
        w.call("glob", vec![pats, json!({ "limit": num_or(a, "limit", 0.0), "offset": num_or(a, "offset", 0.0) })])
    })
}

pub fn outline(w: &Ws) -> R {
    let a = w.a;
    let file = need(a.positional.first().cloned(), "outline needs <file>")?;
    let args = obj(vec![("file", Some(json!(file))), ("limit", fv(a, "limit")), ("offset", fv(a, "offset"))]);
    lookup_via(w, "code_outline", args, || {
        w.call("outline", vec![json!(file), json!({ "limit": num_or(a, "limit", 60.0), "offset": num_or(a, "offset", 0.0) })])
    })
}

pub fn ask(w: &Ws) -> R {
    let a = w.a;
    let q = need(Some(a.positional.join(" ")), "ask needs a question")?;
    let profile = match a.flags.get("embedder") {
        Some(Flag::Val(s)) if !s.is_empty() => json!(s),
        _ => Value::Null,
    };
    let args = obj(vec![("question", Some(json!(q))), ("embedder", Some(profile.clone())), ("limit", fv(a, "limit"))]);
    lookup_via(w, "code_ask", args, || {
        w.call("ask", vec![json!(q), json!({ "limit": num_or(a, "limit", 10.0), "profile": profile, "embedder": profile })])
    })
}

pub fn packages(w: &Ws) -> R {
    if let Some(name) = w.a.positional.first() {
        let p = w.call("package", vec![json!(name)])?;
        if w.json() {
            j(&plain(&p));
            return Ok(());
        }
        if truthy(&p["error"]) {
            return Err(Exit::fail(s(&p["error"])));
        }
        let ver = if truthy(&p["version"]) { s(&p["version"]) } else { "?".into() };
        out(&format!("\n{}@{ver}  ({})", u(&p, "name"), u(&p, "source")));
        if truthy(&p["description"]) {
            out(&format!("  {}", s(&p["description"])));
        }
        let main = if truthy(&p["main"]) { s(&p["main"]) } else { "(none)".into() };
        let types = if truthy(&p["types"]) { format!("   types: {}", s(&p["types"])) } else { String::new() };
        out(&format!("  entry: {main}{types}"));
        let keys = items(&p["exportKeys"]);
        if !keys.is_empty() {
            out(&format!("  exports map: {}", join(&keys, ", ")));
        }
        let from = if truthy(&p["surfaceFrom"]) { s(&p["surfaceFrom"]) } else { "not found".into() };
        let sfile = if truthy(&p["surfaceFile"]) { format!(" · {}", s(&p["surfaceFile"])) } else { String::new() };
        out(&format!("\n  SURFACE ({from}{sfile})"));
        let surface = items(&p["surface"]);
        let joined = join(&surface, ", ");
        let partial = if truthy(&p["surfaceTruncated"]) { format!("\n  [PARTIAL: cut at {} names]", surface.len()) } else { String::new() };
        out(&format!("  {}{partial}", if joined.is_empty() { "(none)".into() } else { joined }));
        let members = items(&p["members"]);
        if !members.is_empty() {
            out(&format!("\n  MEMBERS ({}{})", members.len(), if truthy(&p["membersTruncated"]) { ", PARTIAL — cut here" } else { "" }));
            out(&format!("  {}", join(&members, ", ")));
        }
        out("");
        return Ok(());
    }
    let list = w.call("packages", vec![json!({ "refresh": w.a.on("refresh") })])?;
    if w.json() {
        j(&plain(&list));
        return Ok(());
    }
    if truthy(prop(&list, "error")) {
        return Err(Exit::fail(s(prop(&list, "error"))));
    }
    let rows = items(&list);
    out(&format!("\n{} declared dependencies\n", rows.len()));
    out("  PACKAGE                          VERSION       SOURCE       SURFACE  MEMBERS");
    for p in &rows {
        out(&format!(
            "  {} {} {} {} {}",
            pad(&p["name"], 32),
            pad(&p["version"], 13),
            pad(&p["source"], 12),
            pad(&json!(items(&p["surface"]).len()), 8),
            items(&p["members"]).len()
        ));
    }
    out("");
    Ok(())
}

/// Array#join: null members join as ''
fn join(v: &[Value], sep: &str) -> String {
    v.iter().map(|x| if x.is_null() { String::new() } else { s(x) }).collect::<Vec<_>>().join(sep)
}

/// The FULL token, not a truncated preview: `--at` is mandatory for every existing-file edit,
/// so what is printed here must be usable verbatim on the next command line.
pub fn read(w: &Ws) -> R {
    let q = need(w.a.positional.first().cloned(), "read needs a symbol, file, or file:a-b")?;
    let r = w.call("read", vec![json!(q)])?;
    if w.json() {
        j(&plain(&r));
        return if truthy(&r["ok"]) { Ok(()) } else { Err(Exit { code: 1, message: String::new() }) };
    }
    if !truthy(&r["ok"]) {
        err(&u(&r, "reason"));
        for c in items(&r["candidates"]) {
            err(&format!("  {}", s(&c)));
        }
        return Err(Exit { code: 1, message: String::new() });
    }
    let what = if truthy(&r["kind"]) {
        format!("  ({} {})", s(&r["kind"]), s(or(&r["path"], &r["name"])))
    } else if truthy(&r["lines"]) {
        format!("  of {} lines", s(&r["lines"]))
    } else {
        String::new()
    };
    err(&format!("# {}:{}-{}{what}", u(&r, "file"), u(&r, "lineStart"), u(&r, "lineEnd")));
    err(&format!("# at={}", u(&r, "at")));
    if truthy(&r["note"]) {
        err(&format!("# {}", s(&r["note"])));
    }
    out(&u(&r, "body"));
    Ok(())
}

pub fn read_at(w: &Ws) -> R {
    let a = w.a;
    let file = need(a.positional.first().cloned(), "read-at needs <file> <a> <b>")?;
    let from = num_pos(a.positional.get(1));
    // Number(positional[2] || positional[1])
    let to = num_pos(a.positional.get(2).filter(|x| !x.is_empty()).or(a.positional.get(1)));
    if from.is_null() || to.is_null() {
        return Err(Exit::fail("read-at needs <file> <a> <b>".into()));
    }
    let at = fv(a, "at").filter(truthy).unwrap_or(Value::Null);
    let r = w.call("readAt", vec![json!(file), from, to, at])?;
    if w.json() {
        j(&plain(&r));
        return if truthy(&r["ok"]) { Ok(()) } else { Err(Exit { code: 1, message: String::new() }) };
    }
    if !truthy(&r["ok"]) {
        err(&u(&r, "reason"));
        if truthy(&r["at"]) {
            err(&format!("# current at={}", s(&r["at"])));
        }
        return Err(Exit { code: 1, message: String::new() });
    }
    err(&format!("# {}:{}-{}", u(&r, "file"), u(&r, "lineStart"), u(&r, "lineEnd")));
    err(&format!("# at={}", u(&r, "at")));
    out(&u(&r, "body"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_like_en_us() {
        assert_eq!(locale(&json!(1234567)), "1,234,567");
        assert_eq!(locale(&json!(999)), "999");
        assert_eq!(locale(&json!(1234.5678)), "1,234.568");
    }

    #[test]
    fn plain_drops_array_props() {
        let v = json!({ "$arr": [1, { "$arr": [2], "$props": { "x": 1 } }], "$props": { "total": 9 } });
        assert_eq!(plain(&v), json!([1, [2]]));
        assert_eq!(prop(&v, "total"), &json!(9));
    }
}

/// callers <symbol> [--depth N] [--include-ambiguous] [--limit N]
pub fn callers(w: &Ws) -> R {
    let q = need(w.a.positional.first().cloned(), "callers needs a symbol")?;
    let mut o = json!({ "depth": num_or(w.a, "depth", 1.0), "limit": num_or(w.a, "limit", 500.0) });
    if w.a.on("include-ambiguous") {
        o["includeAmbiguous"] = json!(true);
    }
    let r = w.call("callers", vec![json!(q), o])?;
    if w.json() {
        j(&plain(&r));
        return Ok(());
    }
    if !truthy(&r["ok"]) {
        out(&u(&r, "reason"));
        return Err(Exit { code: 1, message: String::new() });
    }
    let targets: Vec<String> = items(&r["targets"]).iter().map(|t| s(t)).collect();
    let capped = if truthy(&r["capped"]) { format!(" (capped: at least {})", u(&r, "atLeast")) } else { String::new() };
    out(&format!(
        "\n{} caller(s) of {} within depth {} — {} direct, {} call site(s){capped}\n",
        u(&r, "total"),
        targets.join(", "),
        u(&r, "depth"),
        u(&r, "direct"),
        u(&r, "sites")
    ));
    for c in items(&r["callers"]) {
        let ind = "  ".repeat(c["depth"].as_u64().unwrap_or(1) as usize);
        let n = c["sites"].as_u64().unwrap_or(1);
        let sites = if n > 1 { format!("  ×{n}") } else { String::new() };
        out(&format!("{ind}{}  {}:{}  [{}]{sites}", u(&c, "caller"), u(&c, "file"), u(&c, "line"), u(&c, "via")));
    }
    let amb = &r["ambiguous"];
    let n = amb["sites"].as_u64().unwrap_or(0);
    if n > 0 {
        let more = if truthy(&amb["atLeast"]) { "+" } else { "" };
        let cands = amb["candidates"].as_u64().unwrap_or(0);
        out(&format!(
            "\n{n}{more} more call site(s) by name only — not bound to this definition ({cands}{} definitions share the name):",
            if truthy(&amb["candidatesAtLeast"]) { "+" } else { "" }
        ));
        for a in items(&amb["shown"]) {
            let recv = if truthy(&a["recv"]) { format!("{}.", s(&a["recv"])) } else { String::new() };
            out(&format!("  {}:{}  {recv}…  in {}", u(&a, "file"), u(&a, "line"), if a["caller"].is_null() { "(top level)".into() } else { s(&a["caller"]) }));
        }
    }
    caller_group(&r["uniqueName"], "bound because the workspace has one definition of the name (PHP; not proven, not counted above)");
    caller_group(&r["nameOnly"], "by name alone, followed (--include-ambiguous; a lead, not counted above)");
    value_refs(&r["valueReferences"]);
    let ov = items(&r["overrides"]);
    if !ov.is_empty() {
        out(&format!("\n{} override(s) in subtypes — a call through the base may land there:", ov.len()));
        for o in ov {
            out(&format!("  {}", s(&o)));
        }
    }
    Ok(())
}

/// A group of callers kept apart from the resolved ones (unique name, name only).
fn caller_group(g: &Value, what: &str) {
    if g["total"].as_u64().unwrap_or(0) == 0 {
        return;
    }
    let capped = if truthy(&g["capped"]) { format!(" (capped: at least {})", u(g, "atLeast")) } else { String::new() };
    out(&format!("\n{} caller(s) {what} — {} direct, {} call site(s){capped}:", u(g, "total"), u(g, "direct"), u(g, "sites")));
    for c in items(&g["callers"]) {
        let ind = "  ".repeat(c["depth"].as_u64().unwrap_or(1) as usize);
        out(&format!("{ind}{}  {}:{}  [{}]", u(&c, "caller"), u(&c, "file"), u(&c, "line"), u(&c, "via")));
    }
}

/// Where a definition is passed as a value, and the same by unique name (PHP).
fn value_refs(v: &Value) {
    for (g, what) in [(v, "passed as a value"), (&v["uniqueName"], "passed as a value, by unique name (PHP; not proven)")] {
        let list = items(&g["list"]);
        if list.is_empty() {
            continue;
        }
        out(&format!("\n{} site(s) {what} — not calls, not counted, not followed:", u(g, "sites")));
        for x in &list {
            let n = x["sites"].as_u64().unwrap_or(1);
            let sites = if n > 1 { format!("  ×{n}") } else { String::new() };
            out(&format!("  {}  {}:{}{sites}", u(x, "from"), u(x, "file"), u(x, "line")));
        }
        if truthy(&g["capped"]) {
            out(&format!("  [showing {} of {} functions]", list.len(), u(g, "total")));
        }
    }
}

/// subtypes / supertypes <type> [--depth N] [--limit N]
pub fn types(w: &Ws, verb: &str) -> R {
    let q = need(w.a.positional.first().cloned(), &format!("{verb} needs a class or interface"))?;
    let o = json!({ "depth": num_or(w.a, "depth", 1.0), "limit": num_or(w.a, "limit", 500.0) });
    let r = w.call(verb, vec![json!(q), o])?;
    if w.json() {
        j(&plain(&r));
        return Ok(());
    }
    if !truthy(&r["ok"]) {
        out(&u(&r, "reason"));
        return Err(Exit { code: 1, message: String::new() });
    }
    let targets: Vec<String> = items(&r["targets"]).iter().map(|t| s(t)).collect();
    let capped = if truthy(&r["capped"]) { format!(" (capped: at least {})", u(&r, "atLeast")) } else { String::new() };
    out(&format!("\n{} {verb} of {} within depth {}{capped}\n", u(&r, "total"), targets.join(", "), u(&r, "depth")));
    for t in items(&r[verb]) {
        let ind = "  ".repeat(t["depth"].as_u64().unwrap_or(1) as usize);
        let ov = if truthy(&t["overrides"]) { format!("  overrides {}", s(&t["overrides"])) } else { String::new() };
        out(&format!("{ind}{}  {}:{}  [{}]{ov}", u(&t, "type"), u(&t, "file"), u(&t, "line"), u(&t, "via")));
    }
    let unique = items(&r["uniqueName"]);
    if !unique.is_empty() {
        out(&format!("\n{} more by unique name (PHP; not proven):", unique.len()));
        for t in &unique {
            let ind = "  ".repeat(t["depth"].as_u64().unwrap_or(1) as usize);
            let ov = if truthy(&t["overrides"]) { format!("  overrides {}", s(&t["overrides"])) } else { String::new() };
            out(&format!("{ind}{}  {}:{}  [{}]{ov}", u(t, "type"), u(t, "file"), u(t, "line"), u(t, "via")));
        }
    }
    let loose = items(&r["unresolved"]);
    if !loose.is_empty() {
        out("\nnot defined in this workspace (builtin / library / unresolved):");
        for x in loose {
            out(&format!("  {}  {}:{}  [{}]", u(&x, "name"), u(&x, "file"), u(&x, "line"), u(&x, "status")));
        }
    }
    Ok(())
}

/// callees <symbol>
pub fn callees(w: &Ws) -> R {
    let q = need(w.a.positional.first().cloned(), "callees needs a symbol")?;
    let r = w.call("callees", vec![json!(q)])?;
    if w.json() {
        j(&plain(&r));
        return Ok(());
    }
    if !truthy(&r["ok"]) {
        out(&u(&r, "reason"));
        return Err(Exit { code: 1, message: String::new() });
    }
    let targets: Vec<String> = items(&r["targets"]).iter().map(|t| s(t)).collect();
    out(&format!("\n{} call(s) from {} — {} resolved\n", u(&r, "total"), targets.join(", "), u(&r, "resolved")));
    for c in items(&r["callees"]) {
        let recv = if truthy(&c["recv"]) { format!("{}.", s(&c["recv"])) } else { String::new() };
        let to = if truthy(&c["target"]) { s(&c["target"]) } else { format!("({})", s(&c["status"])) };
        out(&format!("  {}  {recv}{}  → {to}  [{}]", u(&c, "line"), u(&c, "name"), u(&c, "via")));
    }
    Ok(())
}

/// docs <symbol|file>
pub fn docs(w: &Ws) -> R {
    let q = need(w.a.positional.first().cloned(), "docs needs a symbol or a file")?;
    let r = w.call("docs", vec![json!(q)])?;
    if w.json() {
        j(&plain(&r));
        return Ok(());
    }
    if !truthy(&r["ok"]) {
        out(&u(&r, "reason"));
        return Err(Exit { code: 1, message: String::new() });
    }
    let targets: Vec<String> = items(&r["targets"]).iter().map(|t| s(t)).collect();
    out(&format!("\n{} mention(s) of {} in {} doc(s)\n", u(&r, "total"), targets.join(", "), u(&r, "files")));
    for d in items(&r["docs"]) {
        let sec = if d["section"].is_null() { String::new() } else { format!("  § {}", s(&d["section"])) };
        out(&format!("  {}:{}{sec}  `{}` → {}  [{}]", u(&d, "file"), u(&d, "line"), u(&d, "text"), u(&d, "target"), u(&d, "via")));
    }
    let amb = items(&r["ambiguous"]);
    if !amb.is_empty() {
        out(&format!("\n{} more mention(s) by name only — several definitions share it:", amb.len()));
        for d in &amb {
            out(&format!("  {}:{}  `{}`", u(d, "file"), u(d, "line"), u(d, "text")));
        }
    }
    Ok(())
}

/// impact <symbol> [--depth N] [--limit N]
fn impact_symbol(w: &Ws, q: &str) -> R {
    let depth = match w.a.flags.get("depth") {
        None => json!(2),
        f => match number(f) {
            n if w.a.on("depth") || n.is_nan() || n < 1.0 || n.fract() != 0.0 => {
                return Err(Exit::fail(format!("--depth must be a whole number from 1 to 5, not {}", w.a.get("depth").unwrap_or_default())));
            }
            n => jnum(n),
        },
    };
    let mut o = json!({ "symbol": q, "depth": depth, "limit": num_or(w.a, "limit", 500.0) });
    if w.a.flags.contains_key("since") {
        o["since"] = json!(w.a.get("since"));
    }
    let r = w.call("impact", vec![json!(q), o])?;
    if w.json() {
        j(&plain(&r));
        return if truthy(&r["ok"]) { Ok(()) } else { Err(Exit { code: 1, message: String::new() }) };
    }
    if !truthy(&r["ok"]) {
        out(&u(&r, "reason"));
        let cands = items(&r["candidates"]);
        for c in &cands {
            out(&format!("  {}  {}:{}  ({})", u(c, "symbol"), u(c, "file"), u(c, "line"), u(c, "kind")));
        }
        if r["total"].as_u64().unwrap_or(0) > cands.len() as u64 {
            out(&format!("  [showing {} of {}]", cands.len(), u(&r, "total")));
        }
        return Err(Exit { code: 1, message: String::new() });
    }
    let capped = if truthy(&r["capped"]) { format!(" (capped: at least {})", u(&r, "atLeast")) } else { String::new() };
    let again = if truthy(&r["recursive"]) { "; it also reaches itself" } else { "" };
    out(&format!("\n{} caller(s) of {} within depth {}{capped}{again}", u(&r, "total"), u(&r, "symbol"), u(&r, "depth")));
    if truthy(&r["note"]) {
        out(&format!("  ({})", s(&r["note"])));
    }
    if r["declarations"].as_u64().unwrap_or(1) > 1 {
        let lines: Vec<String> = items(&r["lines"]).iter().map(js_str).collect();
        out(&format!("  ({} declarations of this path taken together, lines {})", u(&r, "declarations"), lines.iter().take(10).cloned().collect::<Vec<_>>().join(", ") + if lines.len() > 10 { ", …" } else { "" }));
    }
    let imp = items(&r["impacted"]);
    for l in items(&r["levels"]) {
        out(&format!("\n  level {} — {} caller(s)", u(&l, "depth"), u(&l, "callers")));
        for c in imp.iter().filter(|c| c["depth"] == l["depth"]) {
            let n = c["sites"].as_u64().unwrap_or(1);
            let sites = if n > 1 { format!("  ×{n}") } else { String::new() };
            let t = if truthy(&c["test"]) { "  [test]" } else { "" };
            out(&format!("    {}  {}:{}  [{}]{sites}{t}", u(c, "caller"), u(c, "file"), u(c, "line"), u(c, "via")));
        }
    }
    let n = &r["nameOnly"];
    let sites = n["sites"].as_u64().unwrap_or(0);
    if sites > 0 {
        let shown: Vec<Value> = items(&n["shown"]).into_iter().take(20).collect();
        out(&format!(
            "\n{sites}{} call site(s) by name only — not bound to this definition, not counted above ({}{} definition(s) carry the name):",
            if truthy(&n["atLeast"]) { "+" } else { "" },
            u(n, "definitions"),
            if truthy(&n["definitionsAtLeast"]) { "+" } else { "" }
        ));
        for x in &shown {
            let recv = if truthy(&x["recv"]) { format!("  {}.…", s(&x["recv"])) } else { String::new() };
            out(&format!("    {}  {}:{}{recv}  [name only]", u(x, "caller"), u(x, "file"), u(x, "line")));
        }
        if sites > shown.len() as u64 {
            out(&format!("    [showing {} of {sites}]", shown.len()));
        }
    }
    let deep = &n["deeper"];
    if truthy(&deep["skipped"]) {
        out("\ncall sites by name only of the walked callers: not looked at (the walk stopped at its limit)");
    } else if deep["sites"].as_u64().unwrap_or(0) > 0 {
        out(&format!(
            "\n{}{} call site(s) by name only of {} walked caller(s) — not followed",
            u(deep, "sites"),
            if truthy(&deep["atLeast"]) { "+" } else { "" },
            u(deep, "callers")
        ));
    }
    let un = &r["uniqueName"];
    let ui = items(&un["impacted"]);
    if !ui.is_empty() {
        out(&format!("\n{}{} more caller(s) by unique name (PHP; not proven, not counted above):", ui.len(), if truthy(&un["capped"]) { "+" } else { "" }));
        for c in ui.iter().take(20) {
            let t = if truthy(&c["test"]) { "  [test]" } else { "" };
            out(&format!("    {}  {}:{}  level {}  [{}]{t}", u(c, "caller"), u(c, "file"), u(c, "line"), u(c, "depth"), u(c, "via")));
        }
        if ui.len() > 20 {
            out(&format!("    [showing 20 of {}]", ui.len()));
        }
    }
    value_refs(&r["valueReferences"]);
    let ov = items(&r["overrides"]);
    if !ov.is_empty() {
        out(&format!("\n{} override(s) in subtypes — a call through the base may land there:", ov.len()));
        for x in ov.iter().take(20) {
            out(&format!("  {}", s(x)));
        }
        if ov.len() > 20 {
            out(&format!("  [showing 20 of {}]", ov.len()));
        }
    }
    let up = items(&r["overridden"]);
    if !up.is_empty() {
        out(&format!("\noverrides {} base member(s) — a call through the base may land here; not followed:", up.len()));
        for x in &up {
            out(&format!("  {}  {} caller(s)", u(x, "symbol"), u(x, "callers")));
        }
    }
    let tests = items(&r["tests"]);
    if tests.is_empty() {
        out("\nno test file among these resolved callers — tests may still reach it (see incomplete / scope)");
    } else {
        out(&format!("\n{} test file(s) to run:", tests.len()));
    }
    for t in &tests {
        out(&format!("  {}", s(t)));
    }
    // name-only test files: a count and the first 20
    let maybe = |x: &Value, what: &str| {
        let t = items(&x["tests"]);
        if t.is_empty() {
            return;
        }
        let total = x["testsTotal"].as_u64().unwrap_or(t.len() as u64);
        out(&format!("\n{total}{} {what}:", if truthy(&x["testsAtLeast"]) { "+" } else { "" }));
        for x in &t {
            out(&format!("  {}", s(x)));
        }
        if total > t.len() as u64 {
            out(&format!("  [showing {} of {total}]", t.len()));
        }
    };
    maybe(n, "more test file(s) with name-only calls");
    maybe(deep, "more test file(s) with name-only calls of its callers");
    maybe(un, "more test file(s) among the callers by unique name");
    for x in &up {
        maybe(x, &format!("test file(s) calling {}", u(x, "symbol")));
    }
    let docs = items(&r["docs"]);
    if !docs.is_empty() {
        out(&format!("\n{} doc(s) to update:", items(&r["docFiles"]).len()));
        if docs.len() > 20 {
            out(&format!("  [showing 20 of {} mentions]", docs.len()));
        }
        for d in docs.iter().take(20) {
            let sec = if d["section"].is_null() { String::new() } else { format!("  § {}", s(&d["section"])) };
            out(&format!("  {}:{}{sec}  → {}", u(d, "file"), u(d, "line"), u(d, "target")));
        }
    }
    out(&format!("\nscope: {}", u(&r["scope"], "text")));
    for x in items(&r["reasons"]) {
        out(&format!("  incomplete: {}", u(&x, "text")));
    }
    Ok(())
}

/// impact [--since REF] [--depth N] | impact <symbol> [--depth N]
pub fn impact(w: &Ws) -> R {
    if w.a.flags.contains_key("symbol") {
        return Err(Exit::fail("impact takes the symbol as an argument: okcode impact <symbol>".into()));
    }
    if let Some(q) = w.a.positional.first() {
        if w.a.positional.len() > 1 {
            return Err(Exit::fail("impact takes one symbol".into()));
        }
        return impact_symbol(w, q);
    }
    let mut o = json!({ "depth": num_or(w.a, "depth", 2.0), "limit": num_or(w.a, "limit", 500.0) });
    if let Some(sn) = w.a.get("since").filter(|_| !w.a.on("since")) {
        o["since"] = json!(sn);
    }
    let r = w.call("impact", vec![o])?;
    if w.json() {
        j(&plain(&r));
        return Ok(());
    }
    if !truthy(&r["ok"]) {
        out(&u(&r, "reason"));
        return Err(Exit { code: 1, message: String::new() });
    }
    let changed = items(&r["changed"]);
    let files = items(&r["files"]);
    if files.is_empty() {
        out(&format!("no changes since {}", u(&r, "since")));
        return Ok(());
    }
    out(&format!("\nchanges since {}: {} file(s), {} symbol(s)\n", u(&r, "since"), files.len(), changed.len()));
    for c in &changed {
        out(&format!("  {}  {}  ({})", u(c, "symbol"), u(c, "lines"), u(c, "kind")));
    }
    let imp = items(&r["impacted"]);
    let capped = if truthy(&r["capped"]) { format!(" (capped: at least {})", u(&r, "atLeast")) } else { String::new() };
    out(&format!("\n{} caller(s) within depth {}{capped}\n", imp.len(), u(&r, "depth")));
    for c in &imp {
        let ind = "  ".repeat(c["depth"].as_u64().unwrap_or(1) as usize);
        let t = if truthy(&c["test"]) { "  [test]" } else { "" };
        out(&format!("{ind}{}  {}:{}{t}", u(c, "caller"), u(c, "file"), u(c, "line")));
    }
    let tests = items(&r["tests"]);
    out(&format!("\n{} test file(s) to run{}", tests.len(), if tests.is_empty() { String::new() } else { ":".into() }));
    for t in &tests {
        out(&format!("  {}", s(t)));
    }
    let un = &r["uniqueName"];
    let ui = items(&un["impacted"]);
    if !ui.is_empty() {
        out(&format!("\n{} more caller(s) by unique name (PHP; not proven){}:", ui.len(), if truthy(&un["capped"]) { " (capped)" } else { "" }));
        for c in &ui {
            let ind = "  ".repeat(c["depth"].as_u64().unwrap_or(1) as usize);
            let t = if truthy(&c["test"]) { "  [test]" } else { "" };
            out(&format!("{ind}{}  {}:{}  [{}]{t}", u(c, "caller"), u(c, "file"), u(c, "line"), u(c, "via")));
        }
        let ut = items(&un["tests"]);
        if !ut.is_empty() {
            out(&format!("\n{} test file(s) that may be affected through those:", ut.len()));
            for t in &ut {
                out(&format!("  {}", s(t)));
            }
        }
    }
    let docs = items(&r["docs"]);
    if !docs.is_empty() {
        out(&format!("\n{} doc(s) to update:", items(&r["docFiles"]).len()));
        for d in &docs {
            let sec = if d["section"].is_null() { String::new() } else { format!("  § {}", s(&d["section"])) };
            out(&format!("  {}:{}{sec}  → {}", u(d, "file"), u(d, "line"), u(d, "target")));
        }
    }
    Ok(())
}
