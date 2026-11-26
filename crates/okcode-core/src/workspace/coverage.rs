//! api coverage: what the index did not take, or took without symbols, and why.
//!
//! The answer to "find/callers missed something": every file whose symbols are missing or may be
//! incomplete, with a concrete reason. Read straight off the index under the read lock (no record is
//! cloned, nothing is kept); never reads a symbol.
use super::lookup::FilesOpts;
use super::Workspace;
use crate::error::Result;
use crate::record::FileRecord;
use indexmap::IndexMap;
use serde_json::{json, Value};

/// coverage({ dir, lang, limit, offset }) — the same option shape as files().
pub type CoverageOpts = FilesOpts;

/// The default page of `files` when no limit is given.
const DEFAULT_LIMIT: usize = 100;

/// A file's coverage state, in the order the listing puts them (most actionable first).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum State {
    /// a parser for the language exists, and it failed
    Failed,
    /// parsed, but the parser recovered from syntax errors: symbols past them may be missing
    Partial,
    /// the walk could not take it (a scan warning)
    Skipped,
    /// indexed as text (grep finds it), no symbol extractor for the language
    SearchableOnly,
    /// hashed, never read (binary, oversized, secret)
    Opaque,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Failed => "failed",
            State::Partial => "partial",
            State::Skipped => "skipped",
            State::SearchableOnly => "searchable-only",
            State::Opaque => "opaque",
        }
    }
}

/// The record's lines with syntax errors (`syntaxErrors`, recorded at extract time) — or, for an
/// analyser that reports diagnostics instead (okjs), the lines of its error diagnostics.
fn error_lines(f: &FileRecord) -> Vec<u64> {
    if let Some(Value::Array(a)) = f.extra_get("syntaxErrors") {
        return a.iter().filter_map(Value::as_u64).collect();
    }
    if let Some(Value::Array(a)) = f.extra_get("diagnostics") {
        let mut out: Vec<u64> = Vec::new();
        for d in a.iter().filter(|d| d.get("severity").and_then(Value::as_str) == Some("error")) {
            let l = d.get("line").and_then(Value::as_u64).unwrap_or(0);
            if !out.contains(&l) {
                out.push(l);
            }
        }
        return out;
    }
    Vec::new()
}

/// Whether a parser exists for the file's language (tree-sitter, JavaScript, the okjs extension).
fn has_parser(rel: &str) -> bool {
    okcode_analysis::okjs::matches(rel) || okcode_analysis::treesitter::current_version_for(rel).is_some() || okcode_analysis::lang_of(rel) == "javascript"
}

/// The state of one indexed record; None = fully parsed, nothing missing.
pub fn state_of(f: &FileRecord) -> Option<State> {
    if !f.indexed {
        return Some(State::Opaque);
    }
    if !f.parsed {
        return Some(if has_parser(&f.rel) { State::Failed } else { State::SearchableOnly });
    }
    if !error_lines(f).is_empty() {
        return Some(State::Partial);
    }
    None
}

/// A concrete reason for a record in `state`.
pub fn reason_of(f: &FileRecord, state: State, text_max: u64) -> String {
    match state {
        State::Opaque => {
            if okcode_analysis::is_secret(&f.rel) {
                "secret file \u{2014} may hold credentials, never read".into()
            } else if f.size > text_max {
                format!("over {text_max} bytes ({} bytes)", f.size)
            } else {
                "binary".into()
            }
        }
        State::Failed => match f.reason.as_deref().filter(|r| !r.is_empty()) {
            Some(r) => format!("{} parse failed: {r}", f.lang),
            None => format!("{} parse failed", f.lang),
        },
        State::SearchableOnly => format!("no symbol extractor for {}", f.lang),
        State::Partial => {
            let lines = error_lines(f);
            let shown: Vec<String> = lines.iter().take(10).map(u64::to_string).collect();
            let more = if lines.len() > 10 { format!(" (+{} more)", lines.len() - 10) } else { String::new() };
            let word = if lines.len() == 1 { "line" } else { "lines" };
            format!("syntax errors at {word} {}{more} \u{2014} symbols after them may be missing", shown.join(", "))
        }
        State::Skipped => String::new(),
    }
}

#[derive(Default)]
struct LangCount {
    files: usize,
    parsed: usize,
    failed: usize,
    searchable_only: usize,
}

/// `dir` as a directory prefix (`lib` → `lib/`, `.`/empty → everything).
fn dir_prefix(dir: Option<&str>) -> Option<String> {
    let d = dir.unwrap_or("").replace('\\', "/");
    let d = d.strip_prefix("./").map(String::from).unwrap_or(d);
    let d = d.trim_matches('/');
    if d.is_empty() || d == "." {
        None
    } else {
        Some(format!("{d}/"))
    }
}

impl Workspace {
    /// coverage({ dir, lang, limit, offset }) → `{ totals, byLang, files, total, offset, truncated, next }`.
    pub fn coverage(&self, o: CoverageOpts) -> Result<Value> {
        self.ensure_open()?;
        let prefix = dir_prefix(o.dir.as_deref());
        let lang = o.lang.as_deref().filter(|l| !l.is_empty());
        let limit = if o.limit > 0 { o.limit } else { DEFAULT_LIMIT };
        let off = o.offset;
        let within = |rel: &str| prefix.as_deref().map_or(true, |p| rel.starts_with(p));
        let ix = self.read_ix();
        let (mut files, mut parsed, mut searchable_only, mut opaque, mut failed, mut partial, mut skipped) = (0usize, 0, 0, 0, 0, 0, 0);
        let mut by_lang: IndexMap<&str, LangCount> = IndexMap::new();
        // Borrowed from the index: (state, rel, the record — None for a scan warning).
        let mut listed: Vec<(State, &str, Option<&FileRecord>)> = Vec::new();
        for f in ix.files.values() {
            if !within(&f.rel) || lang.map_or(false, |l| f.lang != l) {
                continue;
            }
            files += 1;
            let c = by_lang.entry(f.lang.as_str()).or_default();
            c.files += 1;
            if f.parsed {
                parsed += 1;
                c.parsed += 1;
            }
            let Some(st) = state_of(f) else { continue };
            match st {
                State::Opaque => opaque += 1,
                State::Failed => {
                    failed += 1;
                    c.failed += 1;
                }
                State::SearchableOnly => {
                    searchable_only += 1;
                    c.searchable_only += 1;
                }
                State::Partial => partial += 1,
                State::Skipped => {}
            }
            listed.push((st, f.rel.as_str(), Some(f)));
        }
        for (rel, _) in ix.scan_warnings.iter() {
            if within(rel) && lang.map_or(true, |l| okcode_analysis::lang_of(rel) == l) {
                skipped += 1;
                listed.push((State::Skipped, rel.as_str(), None));
            }
        }
        listed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        let total = listed.len();
        let page: Vec<Value> = listed
            .iter()
            .skip(off)
            .take(limit)
            .map(|(st, rel, f)| {
                let (lang, reason) = match f {
                    Some(f) => (f.lang.clone(), reason_of(f, *st, self.text_max)),
                    None => {
                        let why = ix.scan_warnings.get(*rel).map(String::as_str).unwrap_or("");
                        (okcode_analysis::lang_of(rel).to_string(), format!("unreadable: {why}"))
                    }
                };
                json!({"file": rel, "lang": lang, "state": st.as_str(), "reason": reason})
            })
            .collect();
        let mut langs: Vec<(&str, LangCount)> = by_lang.into_iter().collect();
        langs.sort_by(|a, b| b.1.files.cmp(&a.1.files).then_with(|| a.0.cmp(b.0)));
        let truncated = off + page.len() < total;
        Ok(json!({
            "id": self.id,
            "dir": prefix,
            "totals": {
                "files": files,
                "parsed": parsed,
                "partial": partial,
                "searchableOnly": searchable_only,
                "opaque": opaque,
                "failed": failed,
                "skipped": skipped,
            },
            "byLang": langs.iter().map(|(l, c)| json!({
                "lang": l, "files": c.files, "parsed": c.parsed, "failed": c.failed, "searchableOnly": c.searchable_only,
            })).collect::<Vec<_>>(),
            "total": total,
            "offset": off,
            "truncated": truncated,
            "next": if truncated { json!(off + page.len()) } else { Value::Null },
            "files": page,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(rel: &str, v: Value) -> FileRecord {
        let Value::Object(o) = v else { unreachable!() };
        FileRecord::from_map(rel, o, Vec::new())
    }

    #[test]
    fn states_and_reasons() {
        let ok = rec("a.ts", json!({"lang": "typescript", "parsed": true, "indexed": true}));
        assert_eq!(state_of(&ok), None);
        let part = rec("b.ts", json!({"lang": "typescript", "parsed": true, "indexed": true, "syntaxErrors": [12, 40]}));
        assert_eq!(state_of(&part), Some(State::Partial));
        assert!(reason_of(&part, State::Partial, 100).starts_with("syntax errors at lines 12, 40"));
        let failed = rec("c.js", json!({"lang": "javascript", "parsed": false, "indexed": true, "reason": "Unexpected token (1:4)"}));
        assert_eq!(state_of(&failed), Some(State::Failed));
        assert_eq!(reason_of(&failed, State::Failed, 100), "javascript parse failed: Unexpected token (1:4)");
        let toml = rec("d.toml", json!({"lang": "toml", "parsed": false, "indexed": true}));
        assert_eq!(state_of(&toml), Some(State::SearchableOnly));
        assert_eq!(reason_of(&toml, State::SearchableOnly, 100), "no symbol extractor for toml");
        let big = rec("e.bin", json!({"lang": "unknown", "size": 500, "parsed": false, "indexed": false}));
        assert_eq!(state_of(&big), Some(State::Opaque));
        assert_eq!(reason_of(&big, State::Opaque, 100), "over 100 bytes (500 bytes)");
        let env = rec(".env", json!({"lang": "unknown", "size": 5, "parsed": false, "indexed": false}));
        assert!(reason_of(&env, State::Opaque, 100).starts_with("secret file"));
        let bin = rec("f.png", json!({"lang": "unknown", "size": 5, "parsed": false, "indexed": false}));
        assert_eq!(reason_of(&bin, State::Opaque, 100), "binary");
    }

    #[test]
    fn treesitter_records_syntax_error_lines() {
        let v = okcode_analysis::extract("x.ts", Some("export function a() {}\nfunction (\nexport const b = 1;\n"));
        assert_eq!(v["parsed"], true);
        let lines = v["syntaxErrors"].as_array().cloned().unwrap_or_default();
        assert!(!lines.is_empty(), "{v}");
        let clean = okcode_analysis::extract("y.ts", Some("export function a() {}\n"));
        assert!(clean.get("syntaxErrors").is_none());
    }

    #[test]
    fn dir_prefixes() {
        assert_eq!(dir_prefix(None), None);
        assert_eq!(dir_prefix(Some("./")), None);
        assert_eq!(dir_prefix(Some("./src/")), Some("src/".into()));
    }
}
