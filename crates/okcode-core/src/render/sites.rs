//! The one list of call sites that callers and impact answer with: bound rows, rows bound only by a unique
//! name (`~`, PHP) and name-only rows (`?`) merged, grouped by file (path printed once) and sorted by line.
//!
//! Paging runs in TIER order — every bound row, then every `~` row, then every `?` row — and a page is a
//! contiguous slice of that order: what a size cut leaves out is always `?` before `~` before bound, and the
//! footer's offset is the position in that order. Each page is displayed merged and sorted by file and line.
use super::js::{get, js_str, n_or, sg, truthy};
use super::{Surface, View, LIST_LINES};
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
        Tag::Name if defs == "1" => "  ? = name only, not bound to this definition (the only definition of the name)".into(),
        Tag::Name => format!("  ? = name only, not bound to this definition ({defs} definitions share the name)"),
        Tag::Bound => String::new(),
    }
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
        Surface::Tool => "names: true",
    }
}

/// One page of the list: `units` in tier order, the page from `v.offset`, at most LIST_LINES units and
/// `budget` characters.
pub struct Page {
    pub lines: Vec<String>,
    /// the footer, when something is left out
    pub footer: Option<String>,
}

/// Render the page. `single_tag`: every unit of the whole answer has one tag (said in the header, never on a
/// file or a row). `total`: the units of the whole list; more than `units` holds when the name-only sites
/// were handed over only in part (the rest are always `?`, at the end of tier order).
pub fn page(units: &[Unit], v: &View, budget: usize, single_tag: bool, total: usize) -> Page {
    let start = v.offset.min(units.len());
    // Rows are formatted per unit first, to know what fits; merging happens below on what was taken.
    let mut taken: Vec<&Unit> = Vec::new();
    let mut used = 0usize;
    for u in &units[start..] {
        if taken.len() >= LIST_LINES {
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
    let footer = if end < total {
        let tier_end = |t: Tag| units.iter().filter(|u| u.tag <= t).count();
        let (b, u) = (tier_end(Tag::Bound), tier_end(Tag::Unique));
        let rest = [(b.saturating_sub(end), "bound caller(s)"), (u.saturating_sub(end.max(b)), "~ caller(s)"), (total - end.max(u), "? site(s)")];
        let parts: Vec<String> = rest.iter().filter(|(n, _)| *n > 0).map(|(n, w)| format!("{n} more {w}")).collect();
        if end < units.len() || taken.len() >= LIST_LINES {
            Some(format!("… {} — {}", parts.join(", "), offset_hint(v, end)))
        } else {
            // the page ran out of what was handed over, not out of room: a next page would come back empty
            Some(format!("… {} not listed (this workspace lists the first {})", parts.join(", "), units.len() - u))
        }
    } else {
        None
    };
    Page { lines, footer }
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
