//! The compact answer of refs (CLI `refs`, tool `code_find { uses: true }`): per file its label once, per run
//! of one enclosing symbol the symbol once, `c` marking a call. A use's text is shown only where it decides
//! something — a textual hit in code — as about 56 characters around the match; comment lines become
//! `comments 173 178`; a doc / non-code file, or one that only imports it, becomes `path label: lines`.
use super::js::{get, items, js_str, prop, sg, truthy};
use super::sites::rows_note;
use super::View;
use serde_json::Value;

/// Characters of a use's text shown around the match.
const AROUND: usize = 56;

/// Files whose text is code (a doc, config or data file is listed by line only).
fn is_code(file: &str) -> bool {
    let ext = file.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "py" | "pyi" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" | "php" | "phtml" | "inc" | "rs" | "go" | "java" | "cs" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "rb" | "kt" | "swift" | "scala" | "vue" | "svelte"
    )
}

/// A comment line, by its first characters (`#` only where it starts a comment).
fn is_comment(file: &str, text: &str) -> bool {
    let t = text.trim_start();
    let hash = matches!(file.rsplit('.').next().unwrap_or(""), "py" | "pyi" | "php" | "phtml" | "inc" | "rb");
    t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') || (hash && t.starts_with('#'))
}

/// About AROUND characters of `text` around the first `q` (whole text when short), `…` where cut.
pub fn around(text: &str, q: &str) -> String {
    let t = text.trim();
    let chars: Vec<char> = t.chars().collect();
    if chars.len() <= AROUND {
        return t.to_string();
    }
    let at = t.find(q).map(|b| t[..b].chars().count()).unwrap_or(0);
    let qn = q.chars().count();
    // the match a little left of the middle, then as much as fits
    let lead = AROUND.saturating_sub(qn) / 3;
    let mut start = at.saturating_sub(lead).min(chars.len() - AROUND);
    let mut end = (start + AROUND).min(chars.len());
    // cut between words when a boundary is near (never into the match): the start moves back to one, the end
    // back to one
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    if start > 0 && ident(chars[start - 1]) && ident(chars[start]) {
        let back = (start.saturating_sub(12)..start).rev().find(|&k| k == 0 || !ident(chars[k - 1]));
        let fwd = || (start + 1..(start + 12).min(at + 1)).find(|&k| !ident(chars[k - 1]));
        if let Some(k) = back.or_else(fwd) {
            start = k;
        }
    }
    if end < chars.len() && ident(chars[end - 1]) && ident(chars[end]) {
        if let Some(k) = ((end.saturating_sub(12)).max(at + qn)..end).rev().find(|&k| !ident(chars[k])) {
            end = k;
        }
    }
    let mut s: String = chars[start..end].iter().collect();
    if start > 0 {
        s = format!("…{}", s.trim_start_matches(|c: char| c.is_whitespace() || c == ',' || c == ';'));
    }
    if end < chars.len() {
        s = format!("{}…", s.trim_end());
    }
    s
}

fn bare_symbol(h: &Value) -> String {
    let s = sg(h, "symbol");
    if s == "(top level)" || s.is_empty() || s == "null" { "(top)".into() } else { s }
}

/// The rows of one file's uses (`hs` in rank order).
fn file_rows(out: &mut Vec<String>, file: &str, hs: &[&Value], q: &str) {
    let label_of = |h: &Value| sg(h, "label");
    let one_label = hs.iter().all(|h| label_of(h) == label_of(hs[0]));
    let code = is_code(file);
    let no_text = |h: &Value| !code || label_of(h) != "textual" || is_comment(file, &sg(h, "text"));
    // a doc / non-code file, or uses that need no text and no symbol (imports): `path label: lines`
    let imports_only = one_label && label_of(hs[0]) == "imported" && hs.iter().all(|h| !truthy(get(h, "call")));
    if one_label && (!code || imports_only) {
        let lines: Vec<String> = hs.iter().map(|h| format!("{}{}", sg(h, "line"), if truthy(get(h, "call")) { "c" } else { "" })).collect();
        out.push(format!("{file}  {}: {}", label_of(hs[0]), lines.join(" ")));
        return;
    }
    out.push(if one_label { format!("{file}  {}", label_of(hs[0])) } else { file.to_string() });
    // runs of one enclosing symbol (and one label)
    let mut i = 0;
    while i < hs.len() {
        let (sym, label) = (bare_symbol(hs[i]), label_of(hs[i]));
        let mut j = i + 1;
        while j < hs.len() && bare_symbol(hs[j]) == sym && label_of(hs[j]) == label {
            j += 1;
        }
        let run = &hs[i..j];
        let tag = if one_label { String::new() } else { format!(" ({label})") };
        let mark = |h: &Value| format!("{}{}", sg(h, "line"), if truthy(get(h, "call")) { "c" } else { "" });
        let plain: Vec<String> = run.iter().filter(|h| no_text(h) && !(code && label == "textual")).map(|h| mark(h)).collect();
        let comments: Vec<String> = run.iter().filter(|h| code && label == "textual" && is_comment(file, &sg(h, "text"))).map(|h| sg(h, "line")).collect();
        let texts: Vec<&&Value> = run.iter().filter(|h| !no_text(h)).collect();
        let mut head = format!("  {sym}{tag}");
        if !plain.is_empty() {
            head += &format!(" {}", plain.join(" "));
        }
        if !comments.is_empty() {
            head += &format!("  comments {}", comments.join(" "));
        }
        if texts.len() == 1 && comments.is_empty() && plain.is_empty() {
            let h = texts[0];
            out.push(format!("{head} {} {}", mark(h), around(&sg(h, "text"), q)));
        } else {
            out.push(head);
            for h in texts {
                out.push(format!("    {} {}", mark(h), around(&sg(h, "text"), q)));
            }
        }
        i = j;
    }
}

/// The answer: header counts (with the page's rows when the list is cut or continued), each file
/// (first-seen order, as ranked), the bracketed paging line. `scope` follows the query in the header
/// (" in <workspace>" for the tools); `start` = the offset this page begins at.
pub fn answer(hits: &Value, q: &str, scope: &str, v: &View, start: usize) -> Vec<String> {
    let list = items(hits);
    let mut counts: Vec<(String, usize)> = Vec::new();
    for h in list {
        let l = sg(h, "label");
        match counts.iter_mut().find(|(k, _)| *k == l) {
            Some((_, n)) => *n += 1,
            None => counts.push((l, 1)),
        }
    }
    let calls = list.iter().any(|h| truthy(get(h, "call")));
    let capped = truthy(prop(hits, "capped"));
    let total_v = if capped { prop(hits, "atLeast") } else { prop(hits, "total") };
    let next = if truthy(prop(hits, "truncated")) { prop(hits, "next") } else { &super::js::NULL };
    let (foot, range) = super::defs::paged(v, start, list.len(), total_v, capped, next);
    let total = if total_v.is_null() { (start + list.len()).to_string() } else { js_str(total_v) };
    let mut out = vec![format!(
        "{total}{} uses of \"{q}\"{scope}{}: {}{}{}",
        if capped { "+" } else { "" },
        rows_note(range),
        if range.is_some() { "on this page " } else { "" },
        counts.iter().map(|(l, n)| format!("{n} {l}")).collect::<Vec<_>>().join(", "),
        if calls { "  (c = call)" } else { "" }
    )];
    let mut by_file: Vec<(String, Vec<&Value>)> = Vec::new();
    for h in list {
        let f = sg(h, "file");
        match by_file.iter_mut().find(|(k, _)| *k == f) {
            Some((_, v)) => v.push(h),
            None => by_file.push((f, vec![h])),
        }
    }
    for (f, hs) in &by_file {
        file_rows(&mut out, f, hs, q);
    }
    out.extend(foot);
    out
}

/// refs, CLI: a non-empty result.
pub fn refs_cli(hits: &Value, q: &str, v: &View) -> String {
    answer(hits, q, "", v, v.offset).join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn around_the_match() {
        assert_eq!(around("  except ProtectedError as e:", "ProtectedError"), "except ProtectedError as e:");
        let t = "$theme_json = apply_filters( 'wp_theme_json_data_default', new WP_Theme_JSON_Data( $config, 'default' ) );";
        let a = around(t, "WP_Theme_JSON_Data");
        assert_eq!(a, "…new WP_Theme_JSON_Data( $config, 'default' ) );");
        assert_eq!(around("        with self.assertRaisesMessage(ProtectedError, msg) as cm:  # a long comment here", "ProtectedError"), "…assertRaisesMessage(ProtectedError, msg) as cm:  # a long…");
        assert!(a.chars().count() <= AROUND + 2);
        assert!(around("x".repeat(80).as_str(), "nope").ends_with('…'));
    }

    #[test]
    fn comments_and_code() {
        assert!(is_comment("a.php", "   * @param WP_Theme_JSON_Data $x"));
        assert!(is_comment("a.py", "# ProtectedError"));
        assert!(!is_comment("a.c", "#include <x.h>"));
        assert!(is_code("a/b.tsx") && !is_code("docs/x.txt") && !is_code("README.md"));
    }
}
