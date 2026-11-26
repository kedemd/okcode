//! Doc → code links: what a documentation file names, resolved and written as `links` rows of kind
//! `mentions` next to the call rows (see calls.rs).
//!
//! A doc (markdown, MDX, reStructuredText, README*, prose under docs/ or an ADR folder) is read for:
//!   - inline code spans that name a symbol: `` `registerSingleton` ``, `` `Foo.bar()` ``,
//!     `` `src/a.ts#name` `` (via `code-span`); a span that is a workspace file path names that file;
//!   - relative links to files: `[x](../src/a.ts)`, `[x](src/a.ts#L10)` (via `link`), normalised against
//!     the doc's folder, `#anchor` / `?query` stripped.
//!
//! Symbols resolve through the store's symbol `name` index: an exact path (`Foo.bar`) or a `.path` suffix,
//! narrowed by a `file#` hint. One definition is `resolved` (target `rel#path`); several are `ambiguous`
//! (no target, never guessed); none drops a bare span (most code spans are not symbols) but keeps an
//! explicit `file#name` as `unresolved`. A link to a file that is not in the workspace is `broken`; its
//! `name` is the normalised path, so the doc is resolved again when that file appears.
//!
//! The row: `{ kind: "mentions", file, line, name, text, caller: section heading path, target, status, via }`.
use crate::error::Result;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Most mentions kept per doc (a generated reference page can name thousands of things).
const MAX_PER_DOC: usize = 2000;
/// Definitions read per name when resolving a span.
const CANDIDATES: usize = 200;

/// A documentation file by path.
pub fn is_doc(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    let ext = base.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if matches!(ext, "md" | "mdx" | "markdown" | "rst") {
        return true;
    }
    if base.starts_with("readme") && matches!(ext, "" | "txt" | "readme") {
        return true;
    }
    let in_docs = lower.split('/').rev().skip(1).any(|d| matches!(d, "docs" | "doc" | "adr" | "adrs" | "decisions"));
    ext == "txt" && in_docs
}

/// One raw mention found in a doc's text (before resolution).
#[derive(Clone, Debug, PartialEq)]
pub struct Raw {
    pub line: i64,
    /// the span's text / the link destination, as written
    pub text: String,
    /// the heading path the mention is under (`A > B`)
    pub section: Option<String>,
    pub link: bool,
}

fn is_ident(s: &str) -> bool {
    let mut c = s.chars();
    matches!(c.next(), Some(ch) if ch.is_alphabetic() || ch == '_' || ch == '$') && c.all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '$')
}

/// A code span's text when it can name a symbol or a file: `a`, `A.b.c`, `a()`, `A::b`, `path/x.ts#A.b`,
/// `path/x.ts`. Normalised (`()` dropped, `::` as `.`).
pub fn symbolish(span: &str) -> Option<String> {
    let s = span.trim();
    if s.is_empty() || s.len() > 200 || s.chars().any(char::is_whitespace) {
        return None;
    }
    let s = s.strip_suffix("()").unwrap_or(s).replace("::", ".");
    if let Some((file, path)) = s.split_once('#') {
        return (!file.is_empty() && !path.is_empty() && path.split('.').all(is_ident)).then(|| s.to_string());
    }
    if s.contains('/') {
        // a file path
        return s.split('/').all(|p| !p.is_empty() && p.chars().all(|c| c.is_alphanumeric() || "._-@+".contains(c))).then(|| s.to_string());
    }
    if s.split('.').all(is_ident) && s.len() > 1 {
        return Some(s);
    }
    // a file name with an extension (`util.ts`) is also `ident.ident`: handled above; anything else no
    None
}

/// The destination of a relative link to a file, or None (a URL, mail, an in-page anchor).
fn link_dest(raw: &str) -> Option<String> {
    let d = raw.trim();
    let d = d.strip_prefix('<').and_then(|x| x.split('>').next()).unwrap_or_else(|| d.split_whitespace().next().unwrap_or(""));
    if d.is_empty() || d.starts_with('#') || d.contains("://") || d.starts_with("mailto:") || d.starts_with("data:") || d.starts_with("//") {
        return None;
    }
    let d = d.split(['#', '?']).next().unwrap_or("");
    (!d.is_empty()).then(|| d.replace("%20", " "))
}

/// `dest` relative to the doc's folder (a leading `/` is the workspace root), `.` / `..` folded.
pub fn normalize(doc: &str, dest: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if !dest.starts_with('/') {
        parts.extend(doc.rsplit_once('/').map(|(d, _)| d).unwrap_or("").split('/').filter(|p| !p.is_empty()));
    }
    for p in dest.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Every candidate mention in a doc's text, in order. Fenced / indented code blocks are skipped (an
/// example is not a reference); markdown ATX headings and RST underlined titles give the section.
pub fn extract(rel: &str, text: &str) -> Vec<Raw> {
    let rst = rel.to_ascii_lowercase().ends_with(".rst");
    let mut out: Vec<Raw> = Vec::new();
    let mut heads: Vec<(usize, String)> = Vec::new();
    let mut fence: Option<String> = None;
    let lines: Vec<&str> = text.lines().collect();
    let section = |heads: &Vec<(usize, String)>| (!heads.is_empty()).then(|| heads.iter().map(|h| h.1.as_str()).collect::<Vec<_>>().join(" > "));
    let mut rst_levels: Vec<char> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        if let Some(f) = &fence {
            if t.starts_with(f.as_str()) && t.trim_end().chars().all(|c| c == f.chars().next().unwrap_or('`')) {
                fence = None;
            }
            continue;
        }
        if t.starts_with("```") || t.starts_with("~~~") {
            let ch = t.chars().next().unwrap_or('`');
            fence = Some(t.chars().take_while(|c| *c == ch).collect());
            continue;
        }
        if line.starts_with("    ") || line.starts_with('\t') {
            continue;
        }
        if !rst && t.starts_with('#') {
            let level = t.chars().take_while(|c| *c == '#').count();
            if level <= 6 && t[level..].starts_with(' ') {
                let title = t[level..].trim().trim_end_matches('#').trim().replace('`', "");
                heads.retain(|h| h.0 < level);
                heads.push((level, title));
                continue;
            }
        }
        if rst {
            // a title: a text line underlined by one repeated punctuation character
            if let Some(next) = lines.get(i + 1) {
                let n = next.trim_end();
                let ch = n.chars().next().unwrap_or(' ');
                if !t.trim().is_empty() && n.len() >= t.trim().len() && n.len() >= 3 && "=-~^\"'*+#:.`_".contains(ch) && n.chars().all(|c| c == ch) {
                    let level = match rst_levels.iter().position(|c| *c == ch) {
                        Some(p) => p + 1,
                        None => {
                            rst_levels.push(ch);
                            rst_levels.len()
                        }
                    };
                    heads.retain(|h| h.0 < level);
                    heads.push((level, t.trim().replace('`', "")));
                    continue;
                }
            }
        }
        let ln = (i + 1) as i64;
        let sec = section(&heads);
        scan_line(line, ln, &sec, &mut out);
        if out.len() >= MAX_PER_DOC {
            out.truncate(MAX_PER_DOC);
            break;
        }
    }
    out
}

fn scan_line(line: &str, ln: i64, sec: &Option<String>, out: &mut Vec<Raw>) {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'`' {
            let run = b[i..].iter().take_while(|c| **c == b'`').count();
            let start = i + run;
            // the closing run of the same length
            let mut j = start;
            let mut close = None;
            while j < b.len() {
                if b[j] == b'`' {
                    let r = b[j..].iter().take_while(|c| **c == b'`').count();
                    if r == run {
                        close = Some(j);
                        break;
                    }
                    j += r;
                } else {
                    j += 1;
                }
            }
            let Some(end) = close else { break };
            let span = &line[start..end];
            if let Some(s) = symbolish(span) {
                out.push(Raw { line: ln, text: s, section: sec.clone(), link: false });
            } else if let Some(t) = rst_link(span) {
                out.push(Raw { line: ln, text: t, section: sec.clone(), link: true });
            }
            i = end + run;
            continue;
        }
        if b[i] == b']' && b.get(i + 1) == Some(&b'(') {
            if let Some(close) = line[i + 2..].find(')') {
                let dest = &line[i + 2..i + 2 + close];
                if let Some(d) = link_dest(dest) {
                    out.push(Raw { line: ln, text: d, section: sec.clone(), link: true });
                }
                i += 2 + close + 1;
                continue;
            }
        }
        i += 1;
    }
}

/// RST `` `text <path>`_ `` (the span between single backticks is `text <path>`).
fn rst_link(span: &str) -> Option<String> {
    let s = span.trim();
    let inner = s.strip_suffix('>')?;
    let (_, dest) = inner.rsplit_once('<')?;
    link_dest(dest)
}

/// What resolution needs from the workspace: does a file exist, and the stored definitions of a name.
pub trait Lookup {
    fn has_file(&self, rel: &str) -> bool;
    /// (file, path) of every definition named `name` (at most CANDIDATES)
    fn defs(&mut self, name: &str) -> Result<Vec<(String, String)>>;
}

/// The rows of one doc from its raw mentions.
pub fn rows_of(doc: &str, raws: Vec<Raw>, look: &mut dyn Lookup) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let mut seen: std::collections::HashSet<(i64, String, bool)> = std::collections::HashSet::new();
    for r in raws {
        if !seen.insert((r.line, r.text.clone(), r.link)) {
            continue;
        }
        let row = |name: &str, target: Option<String>, status: &str, via: &str| {
            let mut m = Map::new();
            m.insert("kind".into(), json!("mentions"));
            m.insert("file".into(), json!(doc));
            m.insert("line".into(), json!(r.line));
            m.insert("name".into(), json!(name));
            m.insert("text".into(), json!(r.text));
            if let Some(s) = &r.section {
                m.insert("caller".into(), json!(s));
            }
            if let Some(t) = target {
                m.insert("target".into(), json!(t));
            }
            m.insert("status".into(), json!(status));
            m.insert("via".into(), json!(via));
            Value::Object(m)
        };
        if r.link {
            let Some(p) = normalize(doc, &r.text) else { continue };
            if p == doc {
                continue;
            }
            out.push(if look.has_file(&p) { row(&p, Some(p.clone()), "resolved", "link") } else { row(&p, None, "broken", "link") });
            continue;
        }
        // a file named in a code span (root-relative or doc-relative)
        if !r.text.contains('#') && r.text.contains(['/', '.']) {
            let file = [Some(r.text.clone()), normalize(doc, &r.text)].into_iter().flatten().find(|p| look.has_file(p) && p != doc);
            if let Some(p) = file {
                out.push(row(&p, Some(p.clone()), "resolved", "code-span"));
                continue;
            }
            if r.text.contains('/') {
                continue;
            }
        }
        let (hint, path) = match r.text.split_once('#') {
            Some((f, p)) => (Some(f.trim_start_matches("./").to_string()), p.to_string()),
            None => (None, r.text.clone()),
        };
        let name = path.rsplit('.').next().unwrap_or(&path).to_string();
        let defs: Vec<(String, String)> = look
            .defs(&name)?
            .into_iter()
            .filter(|(f, _)| !is_doc(f))
            .filter(|(f, _)| hint.as_deref().map_or(true, |h| f == h || f.ends_with(&format!("/{h}")) || normalize(doc, h).as_deref() == Some(f.as_str())))
            .collect();
        let mut hits: Vec<&(String, String)> = defs.iter().filter(|d| d.1 == path).collect();
        if hits.is_empty() && path.contains('.') {
            hits = defs.iter().filter(|d| d.1.ends_with(&format!(".{path}"))).collect();
        }
        let mut uniq = std::collections::HashSet::new();
        hits.retain(|d| uniq.insert(format!("{}#{}", d.0, d.1)));
        match hits.len() {
            0 if hint.is_some() => out.push(row(&name, None, "unresolved", "code-span")),
            0 => {}
            1 => out.push(row(&name, Some(format!("{}#{}", hits[0].0, hits[0].1)), "resolved", "code-span")),
            _ => out.push(row(&name, None, "ambiguous", "code-span")),
        }
    }
    Ok(out)
}

/// The store-backed lookup used by calls_sync: files from the in-memory index, definitions from the
/// symbol `name` index, cached per name for one round.
pub(crate) struct StoreLookup<'a> {
    pub files: &'a dyn Fn(&str) -> bool,
    pub store: &'a crate::store::Store,
    pub cache: HashMap<String, Vec<(String, String)>>,
}
impl Lookup for StoreLookup<'_> {
    fn has_file(&self, rel: &str) -> bool {
        (self.files)(rel)
    }
    fn defs(&mut self, name: &str) -> Result<Vec<(String, String)>> {
        if let Some(v) = self.cache.get(name) {
            return Ok(v.clone());
        }
        let (rows, _) = self.store.symbols_named(name, CANDIDATES)?;
        let v: Vec<(String, String)> = rows
            .iter()
            .filter_map(|r| {
                let f = r.get("file")?.as_str()?.to_string();
                let p = r.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()).or(r.get("name").and_then(Value::as_str))?.to_string();
                Some((f, p))
            })
            .collect();
        self.cache.insert(name.to_string(), v.clone());
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        files: Vec<&'static str>,
        defs: Vec<(&'static str, &'static str)>,
    }
    impl Lookup for Fake {
        fn has_file(&self, rel: &str) -> bool {
            self.files.contains(&rel)
        }
        fn defs(&mut self, name: &str) -> Result<Vec<(String, String)>> {
            Ok(self.defs.iter().filter(|(_, p)| p.rsplit('.').next() == Some(name)).map(|(f, p)| (f.to_string(), p.to_string())).collect())
        }
    }
    fn fake() -> Fake {
        Fake {
            files: vec!["src/a.ts", "src/b.ts", "docs/guide.md", "README.md"],
            defs: vec![("src/a.ts", "registerSingleton"), ("src/a.ts", "Foo"), ("src/a.ts", "Foo.bar"), ("src/a.ts", "run"), ("src/b.ts", "run"), ("README.md", "Intro")],
        }
    }
    fn rows(doc: &str, text: &str) -> Vec<Value> {
        rows_of(doc, extract(doc, text), &mut fake()).unwrap()
    }
    fn find<'a>(rs: &'a [Value], name: &str) -> &'a Value {
        rs.iter().find(|r| r["name"] == name).unwrap_or_else(|| panic!("no row {name}: {rs:?}"))
    }

    #[test]
    fn docs_by_path() {
        for d in ["README.md", "docs/a.md", "x/y.mdx", "a.rst", "docs/notes.txt", "README", "doc/adr/0001.md"] {
            assert!(is_doc(d), "{d}");
        }
        for d in ["src/a.ts", "notes.txt", "data/x.json"] {
            assert!(!is_doc(d), "{d}");
        }
    }

    #[test]
    fn code_spans() {
        let rs = rows("docs/guide.md", "# Guide\n## Setup\nCall `registerSingleton` then `Foo.bar()`, see `src/a.ts#Foo`.\n`npm install` and `true` are not symbols.\n");
        let r = find(&rs, "registerSingleton");
        assert_eq!(r["target"], "src/a.ts#registerSingleton");
        assert_eq!(r["caller"], "Guide > Setup");
        assert_eq!(r["line"], 3);
        assert_eq!(r["via"], "code-span");
        assert_eq!(find(&rs, "bar")["target"], "src/a.ts#Foo.bar");
        assert_eq!(rs.iter().filter(|r| r["name"] == "Foo").count(), 1);
        assert_eq!(find(&rs, "Foo")["target"], "src/a.ts#Foo");
        assert_eq!(rs.len(), 3, "{rs:?}");
    }

    #[test]
    fn fenced_blocks_skipped() {
        let rs = rows("README.md", "```js\nregisterSingleton()\n`Foo`\n```\n`run`x\n");
        assert_eq!(rs.len(), 1);
        assert_eq!(rs[0]["line"], 5);
    }

    #[test]
    fn ambiguity_is_never_guessed() {
        let rs = rows("README.md", "`run` and `src/b.ts#run` and `nope.ts#run`\n");
        let amb = rs.iter().find(|r| r["text"] == "run").unwrap();
        assert_eq!(amb["status"], "ambiguous");
        assert!(amb.get("target").is_none());
        assert_eq!(rs.iter().find(|r| r["text"] == "src/b.ts#run").unwrap()["target"], "src/b.ts#run");
        assert_eq!(rs.iter().find(|r| r["text"] == "nope.ts#run").unwrap()["status"], "unresolved");
    }

    #[test]
    fn links_and_anchors() {
        let rs = rows("docs/guide.md", "See [a](../src/a.ts), [b](../src/b.ts#L10), [web](https://x.y/a.ts), [top](#setup), [gone](missing.ts), [self](guide.md), `../src/a.ts`\n");
        let a: Vec<&Value> = rs.iter().filter(|r| r["target"] == "src/a.ts").collect();
        assert_eq!(a.len(), 2, "link and code span");
        assert!(a.iter().any(|r| r["via"] == "link") && a.iter().any(|r| r["via"] == "code-span"));
        assert_eq!(find(&rs, "src/b.ts")["target"], "src/b.ts");
        let gone = find(&rs, "docs/missing.ts");
        assert_eq!(gone["status"], "broken");
        assert!(gone.get("target").is_none());
        assert_eq!(rs.len(), 4, "{rs:?}");
        assert_eq!(normalize("README.md", "/src/a.ts").as_deref(), Some("src/a.ts"));
        assert_eq!(normalize("README.md", "../x"), None);
    }

    #[test]
    fn rst_titles_and_links() {
        let rs = rows("docs/x.rst", "Title\n=====\n\nUse ``registerSingleton`` and `the code <../src/a.ts>`_.\n");
        assert_eq!(find(&rs, "registerSingleton")["caller"], "Title");
        assert_eq!(find(&rs, "src/a.ts")["via"], "link");
    }
}
