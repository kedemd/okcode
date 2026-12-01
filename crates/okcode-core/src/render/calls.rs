//! The compact answers of callers and impact <symbol>: one list of sites (sites.rs), the counts in the header,
//! a legend for the tags that occur, and what is not listed in one line each.
use super::js::{get, js_str, list, n_or, sg, truthy};
use super::sites::{breakdown, caller_units, defs_phrase, legend, more_tail, names_hint, page, rows_note, site_units, Tag, Unit};
use super::{Surface, View, LIST_CHARS, LIST_LINES};
use serde_json::Value;

/// Name-only sites are listed inline only up to this many (more: one line says how many).
pub const INLINE_MAX_SITES: u64 = 30;
/// ... and, when bound or `~` rows exist, only while at most this many definitions share the name.
pub const INLINE_MAX_DEFS: u64 = 3;

/// How many name-only sites a compact answer asks the workspace for (`ambiguousLimit`).
pub fn ambiguous_limit(v: &View) -> usize {
    v.offset + v.page
}

fn plus(v: &Value, k: &str) -> &'static str {
    if truthy(get(v, k)) { "+" } else { "" }
}

/// Whether name-only sites are listed inline (else summarised in one line).
fn inline_names(v: &View, others: bool, defs: u64, defs_more: bool, sites: u64, sites_more: bool) -> bool {
    v.names || ((!others || (defs <= INLINE_MAX_DEFS && !defs_more)) && sites <= INLINE_MAX_SITES && !sites_more)
}

/// A walk that stopped at its cap: `[capped: the walk stopped at 500 callers; more: --limit 1000]` (tools
/// `limit=1000`).
fn cap_line(v: &View, r: &Value, un: &Value) -> Option<String> {
    let n = [r, un].iter().filter(|g| truthy(get(g, "capped"))).filter_map(|g| get(g, "atLeast").as_u64()).max()?;
    let more = match v.surface {
        Surface::Cli => format!("--limit {}", n * 2),
        Surface::Tool => format!("limit={}", n * 2),
    };
    Some(format!("[capped: the walk stopped at {n} callers; more: {more}]"))
}

/// `[not shown: 110 ? sites (name only; 4 definitions share the name); list them: --names]`
fn names_line(v: &View, sites: u64, sites_more: &str, defs: &str) -> String {
    format!("[not shown: {sites}{sites_more} ? sites (name only; {}); list them: {}]", defs_phrase(defs), names_hint(v))
}

/// The list shared by callers and impact: legend lines, the page and its bracketed line, and the page's rows
/// for the header. `names` = the name-only sites the list holds in all (the units hold those handed over).
fn list_lines(units: &[Unit], v: &View, budget: usize, defs: &str, names: u64, names_more: bool) -> (Vec<String>, Option<(usize, usize)>) {
    let mut out = Vec::new();
    let single = units.first().is_some_and(|f| units.iter().all(|u| u.tag == f.tag));
    let mut tags: Vec<Tag> = units.iter().map(|u| u.tag).filter(|t| *t != Tag::Bound).collect();
    tags.sort();
    tags.dedup();
    for t in tags {
        out.push(legend(t, defs));
    }
    let given = units.iter().filter(|u| u.tag == Tag::Name).count();
    let total = units.len() - given + (names as usize).max(given);
    let p = page(units, v, budget, single, total, names_more);
    out.extend(p.lines);
    out.extend(p.footer);
    (out, p.range)
}

fn budget(v: &View) -> usize {
    match v.surface {
        Surface::Cli => LIST_CHARS,
        Surface::Tool => (v.max_chars / 2).min(LIST_CHARS),
    }
}

/// Where it is passed as a value (not calls), plain and by unique name: a heading and a row per function.
fn value_lines(out: &mut Vec<String>, vals: &Value, v: &View) {
    for (g, what) in [(vals, "passed as a value (not calls, not followed)"), (get(vals, "uniqueName"), "passed as a value, ~ (not calls, not followed)")] {
        let vl = list(g, "list");
        if vl.is_empty() {
            continue;
        }
        out.push(format!("{what}: {} site(s)", sg(g, "sites")));
        for x in vl.iter().take(20) {
            let n = n_or(x, "sites", 1);
            let file = sg(x, "file");
            let from = sg(x, "from");
            let from = from.strip_prefix(&format!("{file}#")).unwrap_or(&from).replace("(top level)", "(top)");
            out.push(format!("  {file}:{} {from}{}", sg(x, "line"), if n > 1 { format!(" ×{n}") } else { String::new() }));
        }
        let total = n_or(g, "total", vl.len() as u64);
        if total > vl.len().min(20) as u64 {
            out.push(format!("  {}", more_tail(v, total - vl.len().min(20) as u64, total <= vl.len() as u64)));
        }
    }
}

/// A list of names on one line: the first 20, then how many more (and whether the JSON holds them all).
fn joined(v: &View, items: &[Value], total: u64) -> String {
    let mut s = items.iter().take(20).map(js_str).collect::<Vec<_>>().join(", ");
    let shown = items.len().min(20) as u64;
    if total > shown {
        s += &format!(" {}", more_tail(v, total - shown, total <= items.len() as u64));
    }
    s
}

fn overrides_lines(out: &mut Vec<String>, r: &Value, v: &View) {
    let ov = list(r, "overrides");
    if !ov.is_empty() {
        out.push(format!("overridden in subtypes (a call through the base may land there): {}", joined(v, ov, ov.len() as u64)));
    }
}

/// callers (direction callers): compact.
pub fn callers(r: &Value, v: &View) -> String {
    let targets = list(r, "targets").iter().map(js_str).collect::<Vec<_>>().join(", ");
    let un = get(r, "uniqueName");
    let amb = get(r, "ambiguous");
    let bound = caller_units(list(r, "callers"), Tag::Bound);
    let uniq = caller_units(list(un, "callers"), Tag::Unique);
    let (sites, defs) = (n_or(amb, "sites", 0), n_or(amb, "candidates", 0));
    let listed = sites > 0 && inline_names(v, !bound.is_empty() || !uniq.is_empty(), defs, truthy(get(amb, "candidatesAtLeast")), sites, truthy(get(amb, "atLeast")));
    let shown = list(amb, "shown");
    let mut units = bound;
    units.extend(uniq);
    if listed {
        units.extend(site_units(shown));
    }
    let (bs, us) = (n_or(r, "sites", 0), n_or(un, "sites", 0));
    let ns = if listed { sites } else { 0 };
    let depth = n_or(r, "depth", 1);
    // never "0 sites" while name-only sites exist (they are then in the line below)
    let count = if bs + us + ns == 0 && sites > 0 {
        "no bound call site".to_string()
    } else {
        let more = (listed && truthy(get(amb, "atLeast"))) || truthy(get(r, "capped")) || truthy(get(un, "capped"));
        format!("{}{} site(s){}", bs + us + ns, if more { "+" } else { "" }, breakdown(&[(bs, " bound", Tag::Bound), (us, " ~", Tag::Unique), (ns, " ?", Tag::Name)]))
    };
    let defs_s = format!("{defs}{}", plus(amb, "candidatesAtLeast"));
    let (body, range) = list_lines(&units, v, budget(v), &defs_s, if listed { sites } else { 0 }, listed && truthy(get(amb, "atLeast")));
    let mut out = vec![format!(
        "callers of {targets}{}: {count}{}",
        if depth > 1 { format!(" (depth {depth})") } else { String::new() },
        rows_note(range),
    )];
    if sites > 0 && !listed {
        out.push(names_line(v, sites, plus(amb, "atLeast"), &defs_s));
    }
    out.extend(body);
    out.extend(cap_line(v, r, un));
    // --include-ambiguous: name-only callers followed past the first hop, as a group of their own
    let no = get(r, "nameOnly");
    if n_or(no, "total", 0) > 0 {
        out.push(format!("followed by name alone (a lead, not counted): {} caller(s), {} site(s)", sg(no, "total"), sg(no, "sites")));
        let units = caller_units(list(no, "callers"), Tag::Name);
        let shown = units.len().min(LIST_LINES);
        let p = page(&units[..shown], &View { offset: 0, ..v.clone() }, budget(v), true, shown, false);
        out.extend(p.lines);
        if units.len() > shown {
            out.push(more_tail(v, (units.len() - shown) as u64, true));
        }
    }
    value_lines(&mut out, get(r, "valueReferences"), v);
    overrides_lines(&mut out, r, v);
    out.join("\n")
}

/// The leading whole numbers of a sentence ("3 file(s) did not parse and 0 parsed partly" → [3, 0]).
fn numbers(t: &str) -> Vec<String> {
    t.split(|c: char| !c.is_ascii_digit() && c != '+').filter(|w| !w.is_empty() && w.chars().next().is_some_and(|c| c.is_ascii_digit())).map(String::from).collect()
}

/// `incomplete:` — what may be missing, one short clause per reason.
fn incomplete(r: &Value, names_listed: bool) -> Option<String> {
    let n = get(r, "nameOnly");
    let deep = get(n, "deeper");
    let un = get(r, "uniqueName");
    let vals = get(r, "valueReferences");
    let parts: Vec<String> = list(r, "reasons")
        .iter()
        .map(|x| {
            let text = sg(x, "text");
            let nums = numbers(&text);
            let first = nums.first().cloned().unwrap_or_default();
            match get(x, "code").as_str().unwrap_or("") {
                "name-only" => format!("{}{} ? site(s), {}", sg(n, "sites"), plus(n, "atLeast"), if names_listed { "listed" } else { "not listed" }),
                "name-only-deeper" => format!("{}{} ? site(s) of walked callers, not followed", sg(deep, "sites"), plus(deep, "atLeast")),
                "unique-name" => format!("{}{} ~ caller(s), listed", list(un, "impacted").len(), plus(un, "capped")),
                "value-reference" => format!("passed as a value at {} site(s), not followed", n_or(vals, "sites", 0) + n_or(get(vals, "uniqueName"), "sites", 0)),
                "limit" => format!("the walk stopped at {first} callers (deeper name-only sites, overridden members, callers past the depth not looked at)"),
                "depth" => format!("callers beyond depth {}", sg(r, "depth")),
                "overridden" => format!("overrides {} base member(s), not followed", list(r, "overridden").len()),
                "overridden-deeper" => format!("{first} walked caller(s) override a base member, not followed"),
                "unresolved-base" => "a base type is not resolved here".into(),
                "not-parsed" => format!("{} file(s) unparsed, {} partly", first, nums.get(1).cloned().unwrap_or_default()),
                _ => text,
            }
        })
        .collect();
    if parts.is_empty() { None } else { Some(format!("incomplete: {}", parts.join("; "))) }
}

/// impact <symbol>: compact.
pub fn impact_symbol(r: &Value, v: &View) -> String {
    let n = get(r, "nameOnly");
    let un = get(r, "uniqueName");
    let deep = get(n, "deeper");
    let bound = caller_units(list(r, "impacted"), Tag::Bound);
    let uniq = caller_units(list(un, "impacted"), Tag::Unique);
    let (sites, defs) = (n_or(n, "sites", 0), n_or(n, "definitions", 0));
    let listed = sites > 0 && inline_names(v, !bound.is_empty() || !uniq.is_empty(), defs, truthy(get(n, "definitionsAtLeast")), sites, truthy(get(n, "atLeast")));
    let shown = list(n, "shown");
    let (bn, un_n) = (bound.len(), uniq.len());
    let mut units = bound;
    units.extend(uniq);
    if listed {
        units.extend(site_units(shown));
    }
    let mut parts = Vec::new();
    if bn > 0 {
        let levels: Vec<String> = list(r, "levels").iter().map(|l| format!("d{} {}", sg(l, "depth"), sg(l, "callers"))).collect();
        parts.push(format!("{bn}{} bound caller(s){}", plus(r, "capped"), if levels.len() > 1 { format!(" ({})", levels.join(", ")) } else { String::new() }));
    }
    if un_n > 0 {
        parts.push(format!("{un_n}{} ~ caller(s)", plus(un, "capped")));
    }
    if listed {
        parts.push(format!("{sites}{} ? site(s)", plus(n, "atLeast")));
    }
    let defs_s = format!("{defs}{}", plus(n, "definitionsAtLeast"));
    let (body, range) = list_lines(&units, v, budget(v), &defs_s, if listed { sites } else { 0 }, listed && truthy(get(n, "atLeast")));
    let mut out = vec![format!(
        "impact of {} (depth {}): {}{}{}",
        sg(r, "symbol"),
        sg(r, "depth"),
        if !parts.is_empty() {
            parts.join(", ")
        } else if sites > 0 {
            "no bound caller".to_string()
        } else {
            "no callers found".to_string()
        },
        if truthy(get(r, "recursive")) { "; it also reaches itself" } else { "" },
        rows_note(range),
    )];
    if sites > 0 && !listed {
        out.push(names_line(v, sites, plus(n, "atLeast"), &defs_s));
    }
    if truthy(get(r, "note")) {
        out.push(format!("  ({})", sg(r, "note")));
    }
    if n_or(r, "declarations", 1) > 1 {
        let lines: Vec<String> = list(r, "lines").iter().take(10).map(js_str).collect();
        out.push(format!("  ({} declarations taken together, lines {})", sg(r, "declarations"), lines.join(", ")));
    }
    out.extend(body);
    out.extend(cap_line(v, r, un));
    value_lines(&mut out, get(r, "valueReferences"), v);
    overrides_lines(&mut out, r, v);
    let up = list(r, "overridden");
    if !up.is_empty() {
        out.push(format!(
            "overrides base member(s) (a call through the base may land here; not followed): {}",
            up.iter().take(20).map(|x| format!("{} ({} caller(s))", sg(x, "symbol"), sg(x, "callers"))).collect::<Vec<_>>().join(", ")
        ));
    }
    let tests = list(r, "tests");
    out.push(format!("tests (bound): {}", if tests.is_empty() { "none".to_string() } else { joined(v, tests, tests.len() as u64) }));
    let maybe = |out: &mut Vec<String>, x: &Value, what: &str| {
        let t = list(x, "tests");
        if !t.is_empty() {
            let total = n_or(x, "testsTotal", t.len() as u64);
            out.push(format!("tests ({what}{}): {}", if truthy(get(x, "testsAtLeast")) { ", at least" } else { "" }, joined(v, t, total)));
        }
    };
    // the test files of the ? sites: listing the sites (--names) shows them all
    let nt = list(n, "tests");
    if !nt.is_empty() {
        let total = n_or(n, "testsTotal", nt.len() as u64);
        let mut line = nt.iter().take(20).map(js_str).collect::<Vec<_>>().join(", ");
        if total > nt.len().min(20) as u64 {
            line += &format!(" … {} more (all: {})", total - nt.len().min(20) as u64, names_hint(v));
        }
        out.push(format!("tests (?{}): {line}", if truthy(get(n, "testsAtLeast")) { ", at least" } else { "" }));
    }
    maybe(&mut out, deep, "? of callers");
    maybe(&mut out, un, "~");
    for x in up {
        maybe(&mut out, x, &format!("calling {}", sg(x, "symbol")));
    }
    let docs = list(r, "docs");
    if !docs.is_empty() {
        let mut d = docs.iter().take(20).map(|d| format!("{}:{}", sg(d, "file"), sg(d, "line"))).collect::<Vec<_>>().join(", ");
        if docs.len() > 20 {
            d += &format!(" {}", more_tail(v, (docs.len() - 20) as u64, true));
        }
        out.push(format!("docs to update ({} file(s)): {d}", list(r, "docFiles").len()));
    }
    if truthy(get(deep, "skipped")) && !list(r, "reasons").iter().any(|x| get(x, "code").as_str() == Some("limit")) {
        out.push("name-only sites of the walked callers: not looked at (the walk stopped at its limit)".into());
    }
    if let Some(l) = incomplete(r, listed) {
        out.push(l);
    }
    out.join("\n")
}

/// impact of the current changes (no symbol): compact. An ok result with changed files.
pub fn impact_changes(r: &Value, v: &View) -> String {
    let un = get(r, "uniqueName");
    let bound = caller_units(list(r, "impacted"), Tag::Bound);
    let uniq = caller_units(list(un, "impacted"), Tag::Unique);
    let (bn, un_n) = (bound.len(), uniq.len());
    let mut levels: Vec<(u64, usize)> = Vec::new();
    for u in &bound {
        match levels.iter_mut().find(|(d, _)| *d == u.depth) {
            Some((_, n)) => *n += 1,
            None => levels.push((u.depth, 1)),
        }
    }
    levels.sort();
    let mut units = bound;
    units.extend(uniq);
    let (body, range) = list_lines(&units, v, budget(v), "", 0, false);
    let mut parts = Vec::new();
    if bn > 0 {
        let l: Vec<String> = levels.iter().map(|(d, n)| format!("d{d} {n}")).collect();
        parts.push(format!("{bn}{} bound caller(s){}", plus(r, "capped"), if l.len() > 1 { format!(" ({})", l.join(", ")) } else { String::new() }));
    }
    if un_n > 0 {
        parts.push(format!("{un_n}{} ~ caller(s)", plus(un, "capped")));
    }
    let changed = list(r, "changed");
    let mut out = vec![format!(
        "impact of the changes since {} (depth {}): {} file(s), {} symbol(s) changed; {}{}",
        sg(r, "since"),
        sg(r, "depth"),
        list(r, "files").len(),
        changed.len(),
        if parts.is_empty() { "no callers found".to_string() } else { parts.join(", ") },
        rows_note(range),
    )];
    if !changed.is_empty() {
        let mut c = changed.iter().take(20).map(|x| format!("{} {}", sg(x, "symbol"), sg(x, "lines"))).collect::<Vec<_>>().join(", ");
        if changed.len() > 20 {
            c += &format!(" {}", more_tail(v, (changed.len() - 20) as u64, true));
        }
        out.push(format!("changed: {c}"));
    }
    out.extend(body);
    out.extend(cap_line(v, r, un));
    let tests = list(r, "tests");
    out.push(format!("tests (bound): {}", if tests.is_empty() { "none".to_string() } else { joined(v, tests, tests.len() as u64) }));
    let ut = list(un, "tests");
    if !ut.is_empty() {
        out.push(format!("tests (~): {}", joined(v, ut, ut.len() as u64)));
    }
    let docs = list(r, "docs");
    if !docs.is_empty() {
        let mut d = docs.iter().take(20).map(|d| format!("{}:{}", sg(d, "file"), sg(d, "line"))).collect::<Vec<_>>().join(", ");
        if docs.len() > 20 {
            d += &format!(" {}", more_tail(v, (docs.len() - 20) as u64, true));
        }
        out.push(format!("docs to update ({} file(s)): {d}", list(r, "docFiles").len()));
    }
    out.join("\n")
}
