//! The tools' full answers (`full: true`): the text okcode 1.x's code_* tools gave, line for line.
use super::js::{get, js_str, list, pad_start, sg, truthy};
use super::{LIST_CHARS, LIST_LINES};
use serde_json::Value;

/// `rows` as lines, at most LIST_LINES of them and within what is left of the answer's budget; what is
/// left out is counted. Headings are never cut.
pub(crate) fn push_capped(lines: &mut Vec<String>, budget: &mut usize, rows: impl ExactSizeIterator<Item = String>) {
    let total = rows.len();
    let mut shown = 0;
    for r in rows.take(LIST_LINES) {
        if r.len() + 1 > *budget {
            break;
        }
        *budget -= r.len() + 1;
        lines.push(r);
        shown += 1;
    }
    if shown < total {
        lines.push(format!("  … {} more", total - shown));
    }
}

/// code_callers (direction callers), an ok result.
pub fn callers(r: &Value) -> String {
    let mut lines = vec![format!(
        "{} caller(s) of {} within depth {} — {} direct, {} call site(s){}",
        sg(r, "total"),
        list(r, "targets").iter().map(js_str).collect::<Vec<_>>().join(", "),
        sg(r, "depth"),
        sg(r, "direct"),
        sg(r, "sites"),
        if truthy(get(r, "capped")) { format!(" [CAPPED: at least {}]", sg(r, "atLeast")) } else { String::new() }
    )];
    let budget = &mut { LIST_CHARS };
    push_capped(&mut lines, budget, list(r, "callers").iter().map(|c| {
        let ind = "  ".repeat(get(c, "depth").as_u64().unwrap_or(1) as usize);
        let late = if sg(c, "via") == "late-bound" { "  [late-bound]" } else { "" };
        format!("{ind}{}  {}:{}{late}", sg(c, "caller"), sg(c, "file"), sg(c, "line"))
    }));
    let amb = get(r, "ambiguous");
    let n = get(amb, "sites").as_u64().unwrap_or(0);
    if n > 0 {
        lines.push(format!(
            "{n}{} more call site(s) bound only by name (not counted; {}{} definitions share the name):",
            if truthy(get(amb, "atLeast")) { "+" } else { "" },
            sg(amb, "candidates"),
            if truthy(get(amb, "candidatesAtLeast")) { "+" } else { "" }
        ));
        for x in list(amb, "shown") {
            lines.push(format!("  {}:{}", sg(x, "file"), sg(x, "line")));
        }
    }
    for (key, what) in [("uniqueName", "bound because the workspace has one definition of the name (PHP; not proven, not counted above)"), ("nameOnly", "by name alone, followed (include_ambiguous; a lead, not counted above)")] {
        let t = get(r, key);
        if get(t, "total").as_u64().unwrap_or(0) > 0 {
            lines.push(format!("{} caller(s) {what} — {} direct, {} call site(s){}:", sg(t, "total"), sg(t, "direct"), sg(t, "sites"), if truthy(get(t, "capped")) { format!(" [CAPPED: at least {}]", sg(t, "atLeast")) } else { String::new() }));
            push_capped(&mut lines, budget, list(t, "callers").iter().map(|c| {
                let ind = "  ".repeat(get(c, "depth").as_u64().unwrap_or(1) as usize);
                format!("{ind}{}  {}:{}  [{}]", sg(c, "caller"), sg(c, "file"), sg(c, "line"), sg(c, "via"))
            }));
        }
    }
    let vals = get(r, "valueReferences");
    if get(vals, "total").as_u64().unwrap_or(0) > 0 {
        lines.push(format!("{} value reference(s) (passed as a value, not called here; not counted as callers):", sg(vals, "sites")));
        push_capped(&mut lines, budget, list(vals, "list").iter().map(|x| {
            let n = get(x, "sites").as_u64().unwrap_or(1);
            format!("  {}  {}:{}{}", sg(x, "from"), sg(x, "file"), sg(x, "line"), if n > 1 { format!("  ({n} sites)") } else { String::new() })
        }));
        if truthy(get(vals, "capped")) {
            lines.push(format!("  … {} functions in all", sg(vals, "total")));
        }
    }
    let uv = get(vals, "uniqueName");
    if get(uv, "total").as_u64().unwrap_or(0) > 0 {
        lines.push(format!("{} value reference(s) by unique name (PHP; not proven):", sg(uv, "sites")));
        push_capped(&mut lines, budget, list(uv, "list").iter().map(|x| format!("  {}  {}:{}  [{}]", sg(x, "from"), sg(x, "file"), sg(x, "line"), sg(x, "via"))));
    }
    let ov = list(r, "overrides");
    if !ov.is_empty() {
        lines.push(format!("{} override(s) in subtypes (a call through the base may land there):", ov.len()));
        push_capped(&mut lines, budget, ov.iter().map(|o| format!("  {}", js_str(o))));
    }
    lines.join("\n")
}

/// code_impact { symbol }, an ok result with levels; `max` = the answer's size budget.
pub fn impact_symbol(r: &Value, max: usize) -> String {
    let mut lines = vec![format!(
        "{} caller(s) of {} within depth {}{}",
        sg(r, "total"),
        sg(r, "symbol"),
        sg(r, "depth"),
        if truthy(get(r, "capped")) { format!(" [CAPPED: at least {}]", sg(r, "atLeast")) } else { String::new() }
    )];
    if truthy(get(r, "note")) {
        lines.push(format!("  ({})", sg(r, "note")));
    }
    if get(r, "declarations").as_u64().unwrap_or(1) > 1 {
        lines.push(format!("  ({} declarations of this path taken together, lines {})", sg(r, "declarations"), list(r, "lines").iter().take(10).map(js_str).collect::<Vec<_>>().join(", ")));
    }
    let mut callers: Vec<String> = Vec::new();
    let mut level = 0;
    for c in list(r, "impacted") {
        let d = get(c, "depth").as_u64().unwrap_or(1);
        if d != level {
            level = d;
            callers.push(format!("level {d}:"));
        }
        callers.push(format!("  {}  {}:{}{}", sg(c, "caller"), sg(c, "file"), sg(c, "line"), if truthy(get(c, "test")) { "  [test]" } else { "" }));
    }
    // Callers take at most half of the size budget, so the rest is always there.
    let mut used = 0;
    let mut shown_callers = 0;
    for l in &callers {
        used += l.len() + 1;
        if used > max / 2 {
            break;
        }
        shown_callers += usize::from(l.starts_with("  "));
        lines.push(l.clone());
    }
    let all = list(r, "impacted").len();
    if shown_callers < all {
        lines.push(format!("  [showing {shown_callers} of {all} callers: pass a smaller depth]"));
    }
    let n = get(r, "nameOnly");
    if get(n, "sites").as_u64().unwrap_or(0) > 0 {
        let shown: Vec<&Value> = list(n, "shown").iter().take(20).collect();
        lines.push(format!(
            "{}{} call site(s) by NAME ONLY (not counted above; {}{} definition(s) carry the name):",
            sg(n, "sites"),
            if truthy(get(n, "atLeast")) { "+" } else { "" },
            sg(n, "definitions"),
            if truthy(get(n, "definitionsAtLeast")) { "+" } else { "" }
        ));
        lines.extend(shown.iter().map(|x| format!("  {}  {}:{}  [name only]", sg(x, "caller"), sg(x, "file"), sg(x, "line"))));
        if get(n, "sites").as_u64().unwrap_or(0) > shown.len() as u64 {
            lines.push(format!("  [showing {} of {}]", shown.len(), sg(n, "sites")));
        }
    }
    let deep = get(n, "deeper");
    if truthy(get(deep, "skipped")) {
        lines.push("call sites by name only of the walked callers: not looked at (the walk stopped at its limit)".to_string());
    } else if get(deep, "sites").as_u64().unwrap_or(0) > 0 {
        lines.push(format!(
            "{}{} call site(s) by NAME ONLY of {} walked caller(s) (not followed)",
            sg(deep, "sites"),
            if truthy(get(deep, "atLeast")) { "+" } else { "" },
            sg(deep, "callers")
        ));
    }
    let un = get(r, "uniqueName");
    let ui = list(un, "impacted");
    if !ui.is_empty() {
        lines.push(format!("{}{} more caller(s) by unique name (PHP; not proven, not counted above):", ui.len(), if truthy(get(un, "capped")) { "+" } else { "" }));
        lines.extend(ui.iter().take(20).map(|c| {
            let ind = "  ".repeat(get(c, "depth").as_u64().unwrap_or(1) as usize);
            format!("{ind}{}  {}:{}  [{}]{}", sg(c, "caller"), sg(c, "file"), sg(c, "line"), sg(c, "via"), if truthy(get(c, "test")) { "  [test]" } else { "" })
        }));
        if ui.len() > 20 {
            lines.push(format!("  [showing 20 of {}]", ui.len()));
        }
    }
    let vals = get(r, "valueReferences");
    for (g, what) in [(vals, "passed as a value"), (get(vals, "uniqueName"), "passed as a value, by unique name (PHP; not proven)")] {
        let vl = list(g, "list");
        if vl.is_empty() {
            continue;
        }
        lines.push(format!("{} site(s) {what} — not calls, not followed:", sg(g, "sites")));
        lines.extend(vl.iter().take(20).map(|x| format!("  {}  {}:{}", sg(x, "from"), sg(x, "file"), sg(x, "line"))));
        if get(g, "total").as_u64().unwrap_or(0) > vl.len().min(20) as u64 {
            lines.push(format!("  [showing {} of {} functions]", vl.len().min(20), sg(g, "total")));
        }
    }
    let ov = list(r, "overrides");
    if !ov.is_empty() {
        lines.push(format!("{} override(s) in subtypes (a call through the base may land there):", ov.len()));
        lines.extend(ov.iter().take(20).map(|o| format!("  {}", js_str(o))));
        if ov.len() > 20 {
            lines.push(format!("  [showing 20 of {}]", ov.len()));
        }
    }
    let up = list(r, "overridden");
    if !up.is_empty() {
        lines.push(format!("overrides {} base member(s) (a call through the base may land here; not followed):", up.len()));
        lines.extend(up.iter().take(20).map(|o| format!("  {}  {} caller(s)", sg(o, "symbol"), sg(o, "callers"))));
    }
    let tests = list(r, "tests");
    let join = |v: &[Value]| v.iter().map(js_str).collect::<Vec<_>>().join(", ");
    lines.push(if tests.is_empty() {
        "tests: no test file among these resolved callers — tests may still reach it (see incomplete / scope)".to_string()
    } else {
        format!("tests to run ({}): {}{}", tests.len(), join(&tests[..tests.len().min(20)]), if tests.len() > 20 { " … [first 20]" } else { "" })
    });
    let mut maybe = |x: &Value, what: &str| {
        let t = list(x, "tests");
        let total = get(x, "testsTotal").as_u64().unwrap_or(t.len() as u64);
        if !t.is_empty() {
            let plus = if truthy(get(x, "testsAtLeast")) { "+" } else { "" };
            lines.push(format!("{what} ({total}{plus}): {}{}", join(t), if total > t.len() as u64 { format!(" … [first {}]", t.len()) } else { String::new() }));
        }
    };
    maybe(n, "tests with name-only calls");
    maybe(deep, "tests with name-only calls of its callers");
    maybe(un, "tests among the callers by unique name");
    for x in up {
        maybe(x, &format!("tests calling {}", sg(x, "symbol")));
    }
    let docs = list(r, "docs");
    if !docs.is_empty() {
        lines.push(format!("docs to update ({}):", list(r, "docFiles").len()));
        if docs.len() > 20 {
            lines.push(format!("  [showing 20 of {} mentions]", docs.len()));
        }
        for d in docs.iter().take(20) {
            let sec = if truthy(get(d, "section")) { format!("  § {}", sg(d, "section")) } else { String::new() };
            lines.push(format!("  {}:{}{sec}  → {}", sg(d, "file"), sg(d, "line"), sg(d, "target")));
        }
    }
    // The scope and the reasons are never what is cut.
    let mut tail = vec![format!("scope: {}", sg(get(r, "scope"), "text"))];
    tail.extend(list(r, "reasons").iter().map(|x| format!("  incomplete: {}", sg(x, "text"))));
    let room = max.saturating_sub(tail.iter().map(|l| l.len() + 1).sum::<usize>() + 60);
    let mut used = 0;
    let keep = lines
        .iter()
        .take_while(|l| {
            used += l.len() + 1;
            used <= room
        })
        .count();
    if keep < lines.len() {
        lines.truncate(keep);
        lines.push("[cut at the size limit: pass a smaller depth]".to_string());
    }
    lines.extend(tail);
    lines.join("\n")
}

/// code_find's rows (definitions, or uses with `uses`), one string.
pub fn find_rows(hits: &[Value], uses: bool) -> String {
    hits.iter()
        .map(|x| {
            if uses {
                format!(
                    "  {}:{}  in {}  [{}{}]  — {}",
                    sg(x, "file"),
                    sg(x, "line"),
                    sg(x, "symbol"),
                    sg(x, "label"),
                    if truthy(get(x, "call")) { ", call" } else { "" },
                    sg(x, "text")
                )
            } else {
                format!(
                    "  {} {}  {}:{}  ({} lines){}{}",
                    sg(x, "kind"),
                    if truthy(get(x, "path")) { sg(x, "path") } else { sg(x, "name") },
                    sg(x, "file"),
                    sg(x, "lines"),
                    sg(x, "span"),
                    if truthy(get(x, "signature")) { format!("\n      {}", sg(x, "signature")) } else { String::new() },
                    if truthy(get(x, "doc")) { format!("\n      {}", sg(x, "doc")) } else { String::new() }
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// code_outline of a file split by symbols / regions / sections / chunks (an ok result). `importers` is the
/// importers({ limit: 8 }) answer when one was asked.
pub fn outline(o: &Value, importers: Option<&Value>, what: &str) -> String {
    let by = get(o, "by").as_str().unwrap_or("");
    let mut importer_line = String::new();
    if let Some(imp) = importers {
        if truthy(get(imp, "ok")) && !list(imp, "importers").is_empty() {
            let l = list(imp, "importers");
            let shown = l
                .iter()
                .map(|i| format!("{}:{}{}", sg(i, "file"), sg(i, "line"), if truthy(get(i, "via")) { format!(" (via {})", sg(i, "via")) } else { String::new() }))
                .collect::<Vec<_>>()
                .join(", ");
            importer_line = format!(
                "\n  used by: {shown}{}",
                if truthy(get(imp, "truncated")) { format!(", … {} more", get(imp, "total").as_i64().unwrap_or(0) - l.len() as i64) } else { String::new() }
            );
        }
    }
    let symbols = list(o, "symbols");
    format!(
        "{} — {} lines in {} {what}{}\n{}{}{importer_line}{}",
        sg(o, "file"),
        sg(o, "lines"),
        sg(o, "total"),
        if truthy(get(o, "library")) { "  (library code, read directly — not indexed)".to_string() } else { format!("  at={}", sg(o, "at")) },
        symbols
            .iter()
            .map(|s| format!(
                "  {}L  {}  {}{}{}",
                pad_start(sg(s, "span"), 4),
                sg(s, "path"),
                sg(s, "name"),
                if truthy(get(s, "signature")) { format!(" {}", sg(s, "signature")) } else { String::new() },
                if truthy(get(s, "doc")) { format!("  — {}", sg(s, "doc")) } else { String::new() }
            ))
            .collect::<Vec<_>>()
            .join("\n"),
        if truthy(get(o, "truncated")) && !get(o, "next").is_null() {
            format!("\n  [{} pieces, showing {} from offset {} — continue with offset={}]", sg(o, "total"), symbols.len(), sg(o, "offset"), sg(o, "next"))
        } else {
            String::new()
        },
        if by == "section" {
            "\n  [read any one with code_read \"<file>:<from>-<to>\", a heading also as \"<file>#<heading>\"]"
        } else {
            "\n  [read any one with code_read \"<file>:<from>-<to>\"]"
        }
    )
}
