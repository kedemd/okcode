//! The CLI's full answers (`--full`): the text okcode 1.x printed, line for line. Each function takes the
//! workspace call's result (already known to be ok and non-empty) and returns the lines joined by "\n".
use super::js::{get, items, js_str, or, pad, pad_str, prop, slice16, sg as u, truthy};
use serde_json::Value;

fn s(v: &Value) -> String {
    js_str(v)
}

/// The paging footer find and refs print: `[showing N of M — continue with --offset K]`.
fn footer(o: &mut Vec<String>, hits: &Value, n: usize, at_least_key: &str) {
    if truthy(prop(hits, "truncated")) && !prop(hits, "next").is_null() {
        let of = if truthy(prop(hits, "capped")) {
            let x = prop(hits, at_least_key);
            format!("at least {}", if x.is_null() { "?".into() } else { s(x) })
        } else {
            s(prop(hits, "total"))
        };
        o.push(format!("  [showing {n} of {of} — continue with --offset {}]", s(prop(hits, "next"))));
        o.push(String::new());
    }
}

pub fn find(hits: &Value) -> String {
    let mut o = vec![String::new()];
    let list = items(hits);
    for h in list {
        o.push(format!(
            "  {} {} {} {} lines{}",
            pad(&h["kind"], 9),
            pad(or(&h["path"], &h["name"]), 30),
            pad_str(&format!("{}:{}", u(h, "file"), u(h, "lines")), 42),
            u(h, "span"),
            if truthy(&h["exported"]) { "  [exported]" } else { "" }
        ));
        if truthy(&h["signature"]) {
            o.push(format!("  {} {}", " ".repeat(9), s(&h["signature"])));
        }
        if truthy(&h["doc"]) {
            o.push(format!("  {} {}", " ".repeat(9), slice16(&s(&h["doc"]), 120)));
        }
        o.push(String::new());
    }
    // find's capped form names `total` (refs names `atLeast`)
    footer(&mut o, hits, list.len(), "total");
    o.join("\n")
}

pub fn refs(hits: &Value, q: &str) -> String {
    let list = items(hits);
    // new Map(): files in first-seen order
    let mut by_file: Vec<(String, Vec<&Value>)> = Vec::new();
    for h in list {
        let f = u(h, "file");
        match by_file.iter_mut().find(|(k, _)| *k == f) {
            Some((_, v)) => v.push(h),
            None => by_file.push((f, vec![h])),
        }
    }
    let mut o = vec![format!("\n{} use(s) of \"{q}\" (ranked: local, imported, textual; [call] = an actual call site)\n", list.len())];
    for (file, hs) in by_file {
        o.push(format!("  {file}"));
        for h in hs {
            let tag = format!("{}{}", u(h, "label"), if truthy(&h["call"]) { ", call" } else { "" });
            o.push(format!("    {} {} [{tag}]  {}", pad(&h["line"], 6), pad_str(&format!("in {}", u(h, "symbol")), 26), u(h, "text")));
        }
        o.push(String::new());
    }
    footer(&mut o, hits, list.len(), "atLeast");
    o.join("\n")
}

pub fn importers(r: &Value) -> String {
    let list = items(&r["importers"]);
    let more = if truthy(&r["truncated"]) {
        format!(" (showing {} from offset {} — continue with --offset {})", list.len(), u(r, "offset"), u(r, "next"))
    } else {
        String::new()
    };
    let mut o = vec![format!("\n{} importer(s) of {}{more}\n", u(r, "total"), u(r, "file"))];
    for i in list {
        let kind = if truthy(&i["kind"]) { format!("  {}", s(&i["kind"])) } else { String::new() };
        let via = if truthy(&i["via"]) { format!("  (via {})", s(&i["via"])) } else { String::new() };
        let names = if truthy(&i["names"]) {
            format!("  {}", items(&i["names"]).iter().map(|n| if n["local"].is_null() { String::new() } else { s(&n["local"]) }).collect::<Vec<_>>().join(", "))
        } else {
            String::new()
        };
        o.push(format!("  {}:{}{kind}{via}{names}", u(i, "file"), u(i, "line")));
    }
    o.join("\n")
}

pub fn callers(r: &Value) -> String {
    let targets: Vec<String> = items(&r["targets"]).iter().map(s).collect();
    let capped = if truthy(&r["capped"]) { format!(" (capped: at least {})", u(r, "atLeast")) } else { String::new() };
    let mut o = vec![format!(
        "\n{} caller(s) of {} within depth {} — {} direct, {} call site(s){capped}\n",
        u(r, "total"),
        targets.join(", "),
        u(r, "depth"),
        u(r, "direct"),
        u(r, "sites")
    )];
    for c in items(&r["callers"]) {
        let ind = "  ".repeat(c["depth"].as_u64().unwrap_or(1) as usize);
        let n = c["sites"].as_u64().unwrap_or(1);
        let sites = if n > 1 { format!("  ×{n}") } else { String::new() };
        o.push(format!("{ind}{}  {}:{}  [{}]{sites}", u(c, "caller"), u(c, "file"), u(c, "line"), u(c, "via")));
    }
    let amb = &r["ambiguous"];
    let n = amb["sites"].as_u64().unwrap_or(0);
    if n > 0 {
        let more = if truthy(&amb["atLeast"]) { "+" } else { "" };
        let cands = amb["candidates"].as_u64().unwrap_or(0);
        o.push(format!(
            "\n{n}{more} more call site(s) by name only — not bound to this definition ({cands}{} definitions share the name):",
            if truthy(&amb["candidatesAtLeast"]) { "+" } else { "" }
        ));
        for a in items(&amb["shown"]) {
            let recv = if truthy(&a["recv"]) { format!("{}.", s(&a["recv"])) } else { String::new() };
            o.push(format!("  {}:{}  {recv}…  in {}", u(a, "file"), u(a, "line"), if a["caller"].is_null() { "(top level)".into() } else { s(&a["caller"]) }));
        }
    }
    caller_group(&mut o, &r["uniqueName"], "bound because the workspace has one definition of the name (PHP; not proven, not counted above)");
    caller_group(&mut o, &r["nameOnly"], "by name alone, followed (--include-ambiguous; a lead, not counted above)");
    value_refs(&mut o, &r["valueReferences"]);
    let ov = items(&r["overrides"]);
    if !ov.is_empty() {
        o.push(format!("\n{} override(s) in subtypes — a call through the base may land there:", ov.len()));
        for x in ov {
            o.push(format!("  {}", s(x)));
        }
    }
    o.join("\n")
}

/// A group of callers kept apart from the resolved ones (unique name, name only).
fn caller_group(o: &mut Vec<String>, g: &Value, what: &str) {
    if g["total"].as_u64().unwrap_or(0) == 0 {
        return;
    }
    let capped = if truthy(&g["capped"]) { format!(" (capped: at least {})", u(g, "atLeast")) } else { String::new() };
    o.push(format!("\n{} caller(s) {what} — {} direct, {} call site(s){capped}:", u(g, "total"), u(g, "direct"), u(g, "sites")));
    for c in items(&g["callers"]) {
        let ind = "  ".repeat(c["depth"].as_u64().unwrap_or(1) as usize);
        o.push(format!("{ind}{}  {}:{}  [{}]", u(c, "caller"), u(c, "file"), u(c, "line"), u(c, "via")));
    }
}

/// Where a definition is passed as a value, and the same by unique name (PHP).
fn value_refs(o: &mut Vec<String>, v: &Value) {
    for (g, what) in [(v, "passed as a value"), (&v["uniqueName"], "passed as a value, by unique name (PHP; not proven)")] {
        let list = items(&g["list"]);
        if list.is_empty() {
            continue;
        }
        o.push(format!("\n{} site(s) {what} — not calls, not counted, not followed:", u(g, "sites")));
        for x in list {
            let n = x["sites"].as_u64().unwrap_or(1);
            let sites = if n > 1 { format!("  ×{n}") } else { String::new() };
            o.push(format!("  {}  {}:{}{sites}", u(x, "from"), u(x, "file"), u(x, "line")));
        }
        if truthy(&g["capped"]) {
            o.push(format!("  [showing {} of {} functions]", list.len(), u(g, "total")));
        }
    }
}

pub fn impact_symbol(r: &Value) -> String {
    let mut o: Vec<String> = Vec::new();
    let capped = if truthy(&r["capped"]) { format!(" (capped: at least {})", u(r, "atLeast")) } else { String::new() };
    let again = if truthy(&r["recursive"]) { "; it also reaches itself" } else { "" };
    o.push(format!("\n{} caller(s) of {} within depth {}{capped}{again}", u(r, "total"), u(r, "symbol"), u(r, "depth")));
    if truthy(&r["note"]) {
        o.push(format!("  ({})", s(&r["note"])));
    }
    if r["declarations"].as_u64().unwrap_or(1) > 1 {
        let lines: Vec<String> = items(&r["lines"]).iter().map(js_str).collect();
        o.push(format!("  ({} declarations of this path taken together, lines {})", u(r, "declarations"), lines.iter().take(10).cloned().collect::<Vec<_>>().join(", ") + if lines.len() > 10 { ", …" } else { "" }));
    }
    let imp = items(&r["impacted"]);
    for l in items(&r["levels"]) {
        o.push(format!("\n  level {} — {} caller(s)", u(l, "depth"), u(l, "callers")));
        for c in imp.iter().filter(|c| c["depth"] == l["depth"]) {
            let n = c["sites"].as_u64().unwrap_or(1);
            let sites = if n > 1 { format!("  ×{n}") } else { String::new() };
            let t = if truthy(&c["test"]) { "  [test]" } else { "" };
            o.push(format!("    {}  {}:{}  [{}]{sites}{t}", u(c, "caller"), u(c, "file"), u(c, "line"), u(c, "via")));
        }
    }
    let n = &r["nameOnly"];
    let sites = n["sites"].as_u64().unwrap_or(0);
    if sites > 0 {
        let shown: Vec<&Value> = items(&n["shown"]).iter().take(20).collect();
        o.push(format!(
            "\n{sites}{} call site(s) by name only — not bound to this definition, not counted above ({}{} definition(s) carry the name):",
            if truthy(&n["atLeast"]) { "+" } else { "" },
            u(n, "definitions"),
            if truthy(&n["definitionsAtLeast"]) { "+" } else { "" }
        ));
        for x in &shown {
            let recv = if truthy(&x["recv"]) { format!("  {}.…", s(&x["recv"])) } else { String::new() };
            o.push(format!("    {}  {}:{}{recv}  [name only]", u(x, "caller"), u(x, "file"), u(x, "line")));
        }
        if sites > shown.len() as u64 {
            o.push(format!("    [showing {} of {sites}]", shown.len()));
        }
    }
    let deep = &n["deeper"];
    if truthy(&deep["skipped"]) {
        o.push("\ncall sites by name only of the walked callers: not looked at (the walk stopped at its limit)".into());
    } else if deep["sites"].as_u64().unwrap_or(0) > 0 {
        o.push(format!(
            "\n{}{} call site(s) by name only of {} walked caller(s) — not followed",
            u(deep, "sites"),
            if truthy(&deep["atLeast"]) { "+" } else { "" },
            u(deep, "callers")
        ));
    }
    let un = &r["uniqueName"];
    let ui = items(&un["impacted"]);
    if !ui.is_empty() {
        o.push(format!("\n{}{} more caller(s) by unique name (PHP; not proven, not counted above):", ui.len(), if truthy(&un["capped"]) { "+" } else { "" }));
        for c in ui.iter().take(20) {
            let t = if truthy(&c["test"]) { "  [test]" } else { "" };
            o.push(format!("    {}  {}:{}  level {}  [{}]{t}", u(c, "caller"), u(c, "file"), u(c, "line"), u(c, "depth"), u(c, "via")));
        }
        if ui.len() > 20 {
            o.push(format!("    [showing 20 of {}]", ui.len()));
        }
    }
    value_refs(&mut o, &r["valueReferences"]);
    let ov = items(&r["overrides"]);
    if !ov.is_empty() {
        o.push(format!("\n{} override(s) in subtypes — a call through the base may land there:", ov.len()));
        for x in ov.iter().take(20) {
            o.push(format!("  {}", s(x)));
        }
        if ov.len() > 20 {
            o.push(format!("  [showing 20 of {}]", ov.len()));
        }
    }
    let up = items(&r["overridden"]);
    if !up.is_empty() {
        o.push(format!("\noverrides {} base member(s) — a call through the base may land here; not followed:", up.len()));
        for x in up {
            o.push(format!("  {}  {} caller(s)", u(x, "symbol"), u(x, "callers")));
        }
    }
    let tests = items(&r["tests"]);
    if tests.is_empty() {
        o.push("\nno test file among these resolved callers — tests may still reach it (see incomplete / scope)".into());
    } else {
        o.push(format!("\n{} test file(s) to run:", tests.len()));
    }
    for t in tests {
        o.push(format!("  {}", s(t)));
    }
    // name-only test files: a count and the first 20
    let mut maybe = |x: &Value, what: &str| {
        let t = items(&x["tests"]);
        if t.is_empty() {
            return;
        }
        let total = x["testsTotal"].as_u64().unwrap_or(t.len() as u64);
        o.push(format!("\n{total}{} {what}:", if truthy(&x["testsAtLeast"]) { "+" } else { "" }));
        for x in t {
            o.push(format!("  {}", s(x)));
        }
        if total > t.len() as u64 {
            o.push(format!("  [showing {} of {total}]", t.len()));
        }
    };
    maybe(n, "more test file(s) with name-only calls");
    maybe(deep, "more test file(s) with name-only calls of its callers");
    maybe(un, "more test file(s) among the callers by unique name");
    for x in up {
        maybe(x, &format!("test file(s) calling {}", u(x, "symbol")));
    }
    let docs = items(&r["docs"]);
    if !docs.is_empty() {
        o.push(format!("\n{} doc(s) to update:", items(&r["docFiles"]).len()));
        if docs.len() > 20 {
            o.push(format!("  [showing 20 of {} mentions]", docs.len()));
        }
        for d in docs.iter().take(20) {
            let sec = if d["section"].is_null() { String::new() } else { format!("  § {}", s(&d["section"])) };
            o.push(format!("  {}:{}{sec}  → {}", u(d, "file"), u(d, "line"), u(d, "target")));
        }
    }
    o.push(format!("\nscope: {}", u(get(r, "scope"), "text")));
    for x in items(&r["reasons"]) {
        o.push(format!("  incomplete: {}", u(x, "text")));
    }
    o.join("\n")
}
