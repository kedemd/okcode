//! The one list of call sites that callers and impact answer with: bound rows, rows bound only by a unique
//! name (`~`, PHP) and name-only rows (`?`) merged, grouped by file (path printed once) and sorted by line.
//!
//! Paging runs in TIER order — every bound row, then every `~` row, then every `?` row — and a page is a
//! contiguous slice of that order: what a size cut leaves out is always `?` before `~` before bound, and the
//! footer's offset is the position in that order. Each page is displayed merged and sorted by file and line.
use super::js::{get, js_str, n_or, sg, truthy};
use super::{Surface, View};
use serde_json::Value;

/// How sure a row is that it calls the definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tag {
    Bound,
    /// bound only because the workspace has one definition of the name (PHP)
    Unique,
    /// name only: not bound to this definition
    Name,
}

impl Tag {
    fn mark(self) -> &'static str {
        match self {
            Tag::Bound => "",
            Tag::Unique => "~",
            Tag::Name => "?",
        }
    }
}

/// One paging unit: a bound / `~` caller, or one name-only call site.
#[derive(Clone, Debug)]
pub struct Unit {
    pub tag: Tag,
    pub file: String,
    pub line: i64,
    /// the caller's qualified name without its file ("(top)" at top level)
    pub caller: String,
    pub sites: u64,
    pub depth: u64,
    pub late: bool,
    pub recv: Option<String>,
}

/// `file#path` (or a bare path, or null) → the bare qualified name.
fn bare(caller: &Value, file: &str) -> String {
    let c = match caller.as_str() {
        Some(c) => c,
        None => return "(top)".into(),
    };
    let c = c.strip_prefix(file).and_then(|r| r.strip_prefix('#')).unwrap_or(c);
    if c.is_empty() || c == "(top level)" {
        "(top)".into()
    } else {
        c.to_string()
    }
}

/// Units of a callers / impacted list (`{ caller, file, line, sites, depth, via }`).
pub fn caller_units(list: &[Value], tag: Tag) -> Vec<Unit> {
    list.iter()
        .map(|c| {
            let file = sg(c, "file");
            Unit {
                tag,
                caller: bare(get(c, "caller"), &file),
                line: get(c, "line").as_i64().unwrap_or(0),
                sites: n_or(c, "sites", 1).max(1),
                depth: n_or(c, "depth", 1),
                late: get(c, "via").as_str() == Some("late-bound"),
                recv: None,
                file,
            }
        })
        .collect()
}

/// Units of name-only sites (`{ file, line, caller, recv }`, one site each).
pub fn site_units(list: &[Value]) -> Vec<Unit> {
    list.iter()
        .map(|a| {
            let file = sg(a, "file");
            Unit {
                tag: Tag::Name,
                caller: bare(get(a, "caller"), &file),
                line: get(a, "line").as_i64().unwrap_or(0),
                sites: 1,
                depth: 1,
                late: false,
                recv: if truthy(get(a, "recv")) { Some(js_str(get(a, "recv"))) } else { None },
                file,
            }
        })
        .collect()
}

/// The legend line of a tag.
pub fn legend(tag: Tag, defs: &str) -> String {
    match tag {
        Tag::Unique => "  ~ = bound only because one definition has this name (PHP; not proven)".into(),
        Tag::Name => format!("  ? = name only, not bound to this definition ({}); (x.) = receiver", defs_phrase(defs)),
        Tag::Bound => String::new(),
    }
}

/// "4 definitions share the name" / "the only definition of the name"
pub fn defs_phrase(defs: &str) -> String {
    if defs == "1" { "the only definition of the name".into() } else { format!("{defs} definitions share the name") }
}

/// The header suffix of a list that is cut or continued: `(rows 101-110)`.
pub fn rows_note(range: Option<(usize, usize)>) -> String {
    range.map(|(a, b)| format!(" (rows {a}-{b})")).unwrap_or_default()
}

/// The one line under a paged list (find, outline, importers, refs): `[rows 1-2 of 9; more: --offset 2]`,
/// `[rows 5-9 of 9; end]` on the last page of a continuation; None when the list is whole on one page.
/// Also gives the header's range.
pub fn paged_line(v: &View, start: usize, shown: usize, total: &str, next: Option<usize>) -> (Option<String>, Option<(usize, usize)>) {
    let range = (start + 1, start + shown);
    match next {
        Some(n) => (Some(format!("[rows {}-{} of {total}; more: {}]", range.0, range.1, offset_hint(v, n))), Some(range)),
        None if start > 0 && shown > 0 => (Some(format!("[rows {}-{} of {total}; end]", range.0, range.1)), Some(range)),
        None if start > 0 => (Some(format!("[offset {start} is past the end; {total} rows in all]")), None),
        None => (None, None),
    }
}

/// An inner list's tail (tests, docs, value sites, overrides): `… 90 more (all: --json)` when the JSON holds
/// the whole list (the CLI), else `… 90 more, not listed`.
pub fn more_tail(v: &View, n: u64, json_has_all: bool) -> String {
    if v.surface == Surface::Cli && json_has_all { format!("… {n} more (all: --json)") } else { format!("… {n} more, not listed") }
}

/// What a row of callers / impact is, said once in its bracketed line: a caller (bound or ~) or a ? site.
fn unit_of(callers: usize, sites: usize) -> &'static str {
    match (callers > 0, sites > 0) {
        (true, true) => "callers and ? sites",
        (false, true) => "? sites",
        _ => "callers",
    }
}

/// The next page of a callers / impact list: the offset, and --names again when this page listed ? sites by it.
pub fn more_hint(v: &View, n: usize) -> String {
    if v.names { format!("{} {}", names_hint(v), offset_hint(v, n)) } else { offset_hint(v, n) }
}

/// How the follow-up of a cut is spelled.
pub fn offset_hint(v: &View, n: usize) -> String {
    match v.surface {
        Surface::Cli => format!("--offset {n}"),
        Surface::Tool => format!("offset={n}"),
    }
}

pub fn names_hint(v: &View) -> &'static str {
    match v.surface {
        Surface::Cli => "--names",
        Surface::Tool => "names=true",
    }
}

/// One page of the list: `units` in tier order, the page from `v.offset`, at most `v.page` units and
/// `budget` characters.
pub struct Page {
    pub lines: Vec<String>,
    /// the one bracketed line under the list, when something is left out or the page continues a list
    pub footer: Option<String>,
    /// 1-based rows of this page, when the list is cut or continued (the header says it)
    pub range: Option<(usize, usize)>,
}

/// Render the page. `single_tag`: every unit of the whole answer has one tag (said in the header, never on a
/// file or a row). `total`: the units of the whole list; more than `units` holds when the name-only sites
/// were handed over only in part (the rest are always `?`, at the end of tier order).
pub fn page(units: &[Unit], v: &View, budget: usize, single_tag: bool, total: usize, total_more: bool) -> Page {
    let start = v.offset.min(units.len());
    // Rows are formatted per unit first, to know what fits; merging happens below on what was taken.
    let mut taken: Vec<&Unit> = Vec::new();
    let mut used = 0usize;
    for u in &units[start..] {
        if taken.len() >= v.page {
            break;
        }
        // at most: its own file line and its row
        let cost = u.file.len() + u.caller.len() + 24;
        if used + cost > budget && !taken.is_empty() {
            break;
        }
        used += cost;
        taken.push(u);
    }
    let end = start + taken.len();
    // merge: name-only sites of one caller on one line become one row ×n
    let mut rows: Vec<Unit> = Vec::new();
    let mut recvs: Vec<Vec<Option<String>>> = Vec::new();
    for u in &taken {
        if u.tag == Tag::Name {
            if let Some(i) = rows.iter().position(|r| r.tag == Tag::Name && r.file == u.file && r.line == u.line && r.caller == u.caller) {
                rows[i].sites += 1;
                recvs[i].push(u.recv.clone());
                continue;
            }
        }
        rows.push((*u).clone());
        recvs.push(vec![u.recv.clone()]);
    }
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by(|&a, &b| (rows[a].file.as_str(), rows[a].line, rows[a].tag).cmp(&(rows[b].file.as_str(), rows[b].line, rows[b].tag)));
    let mut lines = Vec::new();
    let mut i = 0;
    while i < order.len() {
        let file = rows[order[i]].file.clone();
        let mut j = i;
        while j < order.len() && rows[order[j]].file == file {
            j += 1;
        }
        let group = &order[i..j];
        let first = rows[group[0]].tag;
        let file_tag = !single_tag && group.iter().all(|&k| rows[k].tag == first);
        lines.push(if file_tag && first != Tag::Bound { format!("{file}  {}", first.mark()) } else { file.clone() });
        for &k in group {
            let r = &rows[k];
            let mut s = format!("  {} {}", r.line, r.caller);
            if r.sites > 1 {
                s += &format!(" ×{}", r.sites);
            }
            if r.depth > 1 {
                s += &format!(" d{}", r.depth);
            }
            if r.late {
                s += " late-bound";
            }
            if !single_tag && !file_tag && r.tag != Tag::Bound {
                s += &format!(" {}", r.tag.mark());
            }
            // receivers: all of them when every site has one, else none
            let rv = &recvs[k];
            if rv.iter().all(Option::is_some) {
                let mut names: Vec<String> = Vec::new();
                for x in rv.iter().flatten() {
                    let n = format!("{x}.");
                    if !names.contains(&n) {
                        names.push(n);
                    }
                }
                s += &format!(" ({})", names.join(", "));
            }
            lines.push(s);
        }
        i = j;
    }
    let range = Some((start + 1, end)).filter(|_| end > start && (start > 0 || end < total));
    let footer = if v.offset >= total && v.offset > 0 {
        Some(format!("[offset {} is past the end; {total} rows in all]", v.offset))
    } else if end < total {
        let tier_end = |t: Tag| units.iter().filter(|u| u.tag <= t).count();
        let (b, u) = (tier_end(Tag::Bound), tier_end(Tag::Unique));
        let unit = unit_of(b, total - b);
        let rest = [(b.saturating_sub(end), "bound"), (u.saturating_sub(end.max(b)), "~"), (total - end.max(u), "?")];
        let parts: Vec<String> = rest.iter().filter(|(n, _)| *n > 0).map(|(n, w)| format!("{n} {w}")).collect();
        if end < units.len() || taken.len() >= v.page {
            Some(format!("[rows {}-{end} of {total}{more} {unit}; not shown: {}; more: {}]", start + 1, parts.join(", "), more_hint(v, end), more = if total_more { "+" } else { "" }))
        } else {
            // the page ran out of what was handed over, not out of room: a next page would come back empty
            Some(format!("[not shown: {} ? sites; this workspace lists only the first {}, no further page]", total - end.max(u), units.len() - u))
        }
    } else if start > 0 {
        let b = units.iter().filter(|u| u.tag != Tag::Name).count();
        Some(format!("[rows {}-{end} of {total} {}; end]", start + 1, unit_of(b, total - b)))
    } else {
        None
    };
    Page { lines, footer, range }
}

/// "a site(s) — 2 bound, 14 ?" counts: (count, tag) pairs with a count; the breakdown is only said when a
/// tag other than bound occurs.
pub fn breakdown(parts: &[(u64, &str, Tag)]) -> String {
    let shown: Vec<String> = parts.iter().filter(|(n, _, _)| *n > 0).map(|(n, w, _)| format!("{n}{w}")).collect();
    if parts.iter().any(|(n, _, t)| *n > 0 && *t != Tag::Bound) {
        format!(" — {}", shown.join(", "))
    } else {
        String::new()
    }
}
