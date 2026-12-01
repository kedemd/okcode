//! The compact answers of find (definitions), outline and importers: a path printed once over the rows that
//! share it, signatures without their keyword (sig.rs), no docs, spans or `at=`.
use super::js::{get, items, js_str, list, prop, sg, truthy};
use super::sig::{clean, clean_member};
use super::sites::{self, rows_note};
use super::View;
use serde_json::Value;

/// The bracketed line under a paged list and the header's rows: `[rows 1-2 of 9; more: --offset 2]`,
/// `[rows 1-100 of 500+; more: offset=100]`, `[rows 5-9 of 9; end]` (`next` is null when nothing follows).
pub fn paged(v: &View, start: usize, shown: usize, total: &Value, at_least: bool, next: &Value) -> (Option<String>, Option<(usize, usize)>) {
    let t = if total.is_null() { (start + shown).to_string() } else { js_str(total) };
    let t = if at_least { format!("{t}+") } else { t };
    sites::paged_line(v, start, shown, &t, next.as_u64().map(|n| n as usize))
}

/// One find hit: a definition's compact signature, or `(text)` for a hit in a file's text.
fn hit_text(h: &Value) -> String {
    let file = sg(h, "file");
    let qualified = if truthy(get(h, "path")) { sg(h, "path") } else { sg(h, "name") };
    if qualified == file && sg(h, "name") == file {
        return "(text)".into();
    }
    let sig = if truthy(get(h, "signature")) { js_str(get(h, "signature")) } else { String::new() };
    clean(&sg(h, "kind"), &sg(h, "name"), &qualified, &sig, &file)
}

/// Rows in rank order; consecutive hits in one file share its path line.
fn ranked_rows(hits: &[Value], file_of: impl Fn(&Value) -> String, line: impl Fn(&Value) -> String, alone: impl Fn(&Value) -> String) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < hits.len() {
        let f = file_of(&hits[i]);
        let mut j = i + 1;
        while j < hits.len() && file_of(&hits[j]) == f {
            j += 1;
        }
        if j - i == 1 {
            out.push(alone(&hits[i]));
        } else {
            out.push(f);
            out.extend(hits[i..j].iter().map(|h| format!("  {}", line(h))));
        }
        i = j;
    }
    out
}

/// A hit's `lines` ("5-5" is 5).
fn lines_of(h: &Value) -> String {
    let l = sg(h, "lines");
    match l.split_once('-') {
        Some((a, b)) if a == b => a.to_string(),
        _ => l,
    }
}

/// find's rows: `fn path(params)  file:a-b`, or a file line over `a-b fn path(params)` rows.
pub fn find_rows(hits: &[Value]) -> Vec<String> {
    ranked_rows(hits, |h| sg(h, "file"), |h| format!("{} {}", lines_of(h), hit_text(h)), |h| format!("{}  {}:{}", hit_text(h), sg(h, "file"), lines_of(h)))
}

/// find (definitions), CLI: rows and the paging line (a cut or continued list gets a header with its rows).
pub fn find_cli(hits: &Value, q: &str, v: &View) -> String {
    let list = items(hits);
    let capped = truthy(prop(hits, "capped"));
    let next = if truthy(prop(hits, "truncated")) { prop(hits, "next") } else { &super::js::NULL };
    let (line, range) = paged(v, v.offset, list.len(), if capped { super::js::or(prop(hits, "atLeast"), prop(hits, "total")) } else { prop(hits, "total") }, capped, next);
    let mut out = Vec::new();
    if range.is_some() {
        out.push(format!("definitions of \"{q}\"{}", rows_note(range)));
    }
    out.extend(find_rows(list));
    out.extend(line);
    out.join("\n")
}

/// The first and last line of a piece: `a-b`, or `a` for one line.
fn span(s: &Value) -> String {
    let (a, b) = (sg(s, "lineStart"), sg(s, "lineEnd"));
    if a == b { a } else { format!("{a}-{b}") }
}

/// outline of one file in pieces (not a library folder): an ok result; `importers` = importers({ limit: 8 }).
pub fn outline(o: &Value, importers: Option<&Value>, what: &str, v: &View) -> String {
    let file = sg(o, "file");
    let by = get(o, "by").as_str().unwrap_or("");
    let used = importers.filter(|i| truthy(get(i, "ok"))).and_then(|i| get(i, "total").as_u64()).filter(|n| *n > 0);
    let symbols = list(o, "symbols");
    let next = if truthy(get(o, "truncated")) { get(o, "next") } else { &super::js::NULL };
    let (foot, range) = paged(v, get(o, "offset").as_u64().unwrap_or(0) as usize, symbols.len(), get(o, "total"), false, next);
    let mut out = vec![format!(
        "{file}  {} lines, {} {what}{}{}{}",
        sg(o, "lines"),
        sg(o, "total"),
        used.map(|n| format!(", imported by {n} file(s)")).unwrap_or_default(),
        if truthy(get(o, "library")) { "  (library code, read directly — not indexed)" } else { "" },
        rows_note(range)
    )];
    for s in symbols {
        let text = if by == "symbol" {
            let sig = if truthy(get(s, "signature")) { js_str(get(s, "signature")) } else { String::new() };
            let name = sg(s, "name");
            if sig.is_empty() { format!("{} {name}", sg(s, "kind")) } else { clean_member(&sg(s, "kind"), &name, &sig, &file) }
        } else {
            sg(s, "name")
        };
        // members under their parent: one step in per level of the path
        let depth = if by == "symbol" { sg(s, "path").matches('.').count().min(6) } else { 0 };
        out.push(format!("{}{} {text}", "  ".repeat(depth + 1), span(s)));
    }
    out.extend(foot);
    out.join("\n")
}

/// The directory part of a path, with its slash ("" at the root).
fn dir_of(f: &str) -> &str {
    f.rfind('/').map_or("", |i| &f[..=i])
}

/// importers, CLI: an ok result with importers. Consecutive importers in one directory share it.
pub fn importers_cli(r: &Value, v: &View) -> String {
    let list = items(get(r, "importers"));
    let next = if truthy(get(r, "truncated")) { get(r, "next") } else { &super::js::NULL };
    let (foot, range) = paged(v, get(r, "offset").as_u64().unwrap_or(0) as usize, list.len(), get(r, "total"), false, next);
    let mut out = vec![format!("{} importer(s) of {}{}", sg(r, "total"), sg(r, "file"), rows_note(range))];
    let what = |i: &Value| {
        let kind = sg(i, "kind");
        let mut s = String::new();
        if truthy(get(i, "kind")) && kind != "import" {
            s += &format!(" {kind}");
        }
        if truthy(get(i, "via")) {
            s += &format!(" (via {})", sg(i, "via"));
        }
        let names: Vec<String> = items(get(i, "names")).iter().filter(|n| !n["local"].is_null()).map(|n| js_str(&n["local"])).collect();
        if !names.is_empty() {
            s += &format!(" {}", names.join(", "));
        }
        s
    };
    out.extend(ranked_rows(
        list,
        |i| dir_of(&sg(i, "file")).to_string(),
        |i| {
            let f = sg(i, "file");
            format!("{}:{}{}", &f[dir_of(&f).len()..], sg(i, "line"), what(i))
        },
        |i| format!("{}:{}{}", sg(i, "file"), sg(i, "line"), what(i)),
    ));
    out.extend(foot);
    out.join("\n")
}
