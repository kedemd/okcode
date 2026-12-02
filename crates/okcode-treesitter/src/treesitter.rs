//! One generic tree-sitter extractor, data per language (lib/analysis/treesitter.js).
//!
//! Offsets: JS reports UTF-16 code-unit offsets; tree-sitter here works on UTF-8 bytes. All
//! internal work is in bytes, and every offset that leaves this module is converted with `Src::u`.
//! The custom predicates in the .scm files (#strip!, #select-adjacent!, #set-adjacent!) are
//! unknown to web-tree-sitter and therefore no-ops in the JS; they are left unevaluated here too.
use regex::Regex;
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{OnceLock, RwLock};
use crate::arena::Arena;
use tree_sitter::{Language, Node, Parser, Query, QueryCursor, StreamingIterator};

// ── per-language data ──────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct Comment {
    line: Option<&'static str>,
    open: Option<&'static str>,
    close: Option<&'static str>,
}
const SLASH: Comment = Comment { line: Some("//"), open: None, close: None };
const C_STYLE: Comment = Comment { line: Some("//"), open: Some("/*"), close: Some("*/") };
const HASH: Comment = Comment { line: Some("#"), open: None, close: None };

#[derive(Default, Clone, Copy)]
struct Decorators {
    wrapper: &'static [&'static str],
    sibling: &'static [&'static str],
    leading: &'static [&'static str],
}

struct Cfg {
    id: &'static str,
    exts: &'static [&'static str],
    tsx_exts: &'static [&'static str],
    query_version: u32,
    import_query_version: u32,
    comment: Comment,
    widen: Option<(&'static [&'static str], bool)>,
    decorators: Option<Decorators>,
}

const LANGUAGE_COUNT: usize = 9;
static LANGUAGES: [Cfg; LANGUAGE_COUNT] = [
    Cfg {
        id: "typescript",
        exts: &[".ts", ".mts", ".cts"],
        tsx_exts: &[".tsx"],
        query_version: 10,
        import_query_version: 1,
        comment: C_STYLE,
        widen: Some((&["lexical_declaration", "variable_declaration", "export_statement"], true)),
        decorators: Some(Decorators { wrapper: &[], sibling: &["decorator"], leading: &[] }),
    },
    Cfg {
        id: "python",
        exts: &[".py"],
        tsx_exts: &[],
        query_version: 7,
        import_query_version: 1,
        comment: HASH,
        widen: None,
        decorators: Some(Decorators { wrapper: &["decorated_definition"], sibling: &[], leading: &[] }),
    },
    Cfg { id: "go", exts: &[".go"], tsx_exts: &[], query_version: 6, import_query_version: 1, comment: SLASH, widen: None, decorators: None },
    Cfg {
        id: "rust",
        exts: &[".rs"],
        tsx_exts: &[],
        query_version: 7,
        import_query_version: 1,
        comment: SLASH,
        widen: None,
        decorators: Some(Decorators { wrapper: &[], sibling: &["attribute_item"], leading: &[] }),
    },
    Cfg {
        id: "php",
        exts: &[".php", ".phtml"],
        tsx_exts: &[],
        query_version: 7,
        import_query_version: 2,
        comment: C_STYLE,
        widen: None,
        decorators: Some(Decorators { wrapper: &[], sibling: &[], leading: &["attribute_list"] }),
    },
    Cfg {
        id: "java",
        exts: &[".java"],
        tsx_exts: &[],
        query_version: 3,
        import_query_version: 1,
        comment: C_STYLE,
        widen: None,
        decorators: Some(Decorators { wrapper: &[], sibling: &[], leading: &["modifiers"] }),
    },
    Cfg {
        id: "csharp",
        exts: &[".cs"],
        tsx_exts: &[],
        query_version: 4,
        import_query_version: 1,
        comment: C_STYLE,
        widen: None,
        decorators: Some(Decorators { wrapper: &[], sibling: &[], leading: &["attribute_list"] }),
    },
    Cfg {
        id: "c",
        exts: &[".c"],
        tsx_exts: &[],
        query_version: 6,
        import_query_version: 1,
        comment: C_STYLE,
        widen: Some((&["function_definition"], false)),
        decorators: None,
    },
    Cfg {
        id: "cpp",
        exts: &[".cpp", ".cc", ".cxx", ".h", ".hpp", ".hh", ".hxx", ".ipp"],
        tsx_exts: &[],
        query_version: 7,
        import_query_version: 1,
        comment: C_STYLE,
        widen: Some((&["function_definition"], false)),
        decorators: Some(Decorators { wrapper: &["template_declaration"], sibling: &[], leading: &["attribute_declaration"] }),
    },
];

fn cfg_of(id: &str) -> Option<&'static Cfg> {
    LANGUAGES.iter().find(|c| c.id == id)
}

fn text_of<'a>(n: Node, src: &'a [u8]) -> std::borrow::Cow<'a, str> {
    String::from_utf8_lossy(&src[n.start_byte()..n.end_byte()])
}

/// `Node::parent`, which walks down from the root each time: on a tree thousands of levels deep, asked for every symbol,
/// that is quadratic (minutes on a 512 KiB file of nested classes). On such a tree (deeper than DEEP_TREE: no real file
/// comes near) the parents come from the arena instead, looked up by node id.
pub(crate) struct Up<'t> {
    map: Option<HashMap<usize, Node<'t>>>,
}

/// Tree depth (named nodes) past which `Up` keeps a parent table.
const DEEP_TREE: usize = 512;

impl<'t> Up<'t> {
    fn new(arena: Option<&Arena<'t>>) -> Self {
        let map = arena.and_then(|a| {
            let mut depth = vec![0usize; a.n.len()];
            let mut deep = false;
            for i in 0..a.n.len() {
                let p = a.p[i];
                if p != crate::arena::NONE {
                    depth[i] = depth[p] + 1;
                    deep |= depth[i] > DEEP_TREE;
                }
            }
            deep.then(|| (0..a.n.len()).filter(|&i| a.p[i] != crate::arena::NONE).map(|i| (a.n[i].id(), a.n[a.p[i]])).collect())
        });
        Up { map }
    }
    fn parent(&self, n: Node<'t>) -> Option<Node<'t>> {
        match &self.map {
            Some(m) if n.is_named() => m.get(&n.id()).copied().or_else(|| n.parent()),
            _ => n.parent(),
        }
    }
    /// `Node::prev_sibling` (which also starts from the root), through `parent` on a deep tree.
    fn prev_sibling(&self, n: Node<'t>) -> Option<Node<'t>> {
        if self.map.is_none() {
            return n.prev_sibling();
        }
        let p = self.parent(n)?;
        let mut cur = p.walk();
        let mut prev = None;
        for c in p.children(&mut cur) {
            if c.id() == n.id() {
                return prev;
            }
            prev = Some(c);
        }
        n.prev_sibling()
    }
}

fn has_ancestor_type<'t>(up: &Up<'t>, node: Node<'t>, ty: &str, max_up: usize) -> bool {
    let mut n = up.parent(node);
    let mut i = 0;
    while let Some(x) = n {
        if i >= max_up {
            break;
        }
        if x.kind() == ty {
            return true;
        }
        n = up.parent(x);
        i += 1;
    }
    false
}

fn is_exported<'t>(up: &Up<'t>, id: &str, def: Node<'t>, name: &str, parent: Option<&str>, src: &[u8]) -> bool {
    let kids = || (0..def.child_count()).filter_map(move |i| def.child(i));
    match id {
        "typescript" => def.kind() == "export_statement" || has_ancestor_type(up, def, "export_statement", 2),
        "python" => parent.is_none() && !name.is_empty() && !name.starts_with('_'),
        "go" => name.chars().next().map_or(false, |c| c.is_ascii_uppercase()),
        "rust" => kids().any(|c| c.kind() == "visibility_modifier"),
        "php" => {
            if parent.is_none() {
                return true;
            }
            for c in kids() {
                if c.kind() == "visibility_modifier" {
                    return text_of(c, src) == "public";
                }
            }
            true
        }
        "java" => {
            for c in kids() {
                if c.kind() == "modifiers" {
                    return (0..c.child_count()).filter_map(|j| c.child(j)).any(|m| m.kind() == "public");
                }
            }
            false
        }
        "csharp" => {
            for c in kids() {
                if c.kind() != "modifier" {
                    continue;
                }
                if (0..c.child_count()).filter_map(|j| c.child(j)).any(|m| m.kind() == "public") {
                    return true;
                }
            }
            false
        }
        "c" | "cpp" => {
            if parent.is_some() {
                return false;
            }
            for c in kids() {
                if c.kind() == "storage_class_specifier" && text_of(c, src) == "static" {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

// ── manifest / versions ────────────────────────────────────────────────────

static MANIFEST: &str = include_str!("../queries/manifest.json");

fn manifest_version(id: &str) -> String {
    // the manifest is parsed once (it is asked for every file)
    static M: OnceLock<Value> = OnceLock::new();
    let m = M.get_or_init(|| serde_json::from_str(MANIFEST).unwrap_or(Value::Null));
    let Some(man) = m.get(id) else { return "0".into() };
    let ver = man["version"].as_str().unwrap_or("");
    match man.get("extra") {
        Some(x) if !x.is_null() => format!("{}+{}@{}", ver, x["package"].as_str().unwrap_or(""), x["version"].as_str().unwrap_or("")),
        _ => ver.to_string(),
    }
}

/// `currentVersionFor` (the runtime is always present here, so no `:none` suffix).
pub fn current_version_for(path: &str) -> Option<String> {
    let id = lang_id_for_path(path)?;
    let cfg = cfg_of(id)?;
    Some(format!("{}:q{}.{}", manifest_version(id), cfg.query_version, cfg.import_query_version))
}

fn ext_of(p: &str) -> String {
    // /\.[^./\\]+$/ lowercased
    let bytes = p.as_bytes();
    let mut i = bytes.len();
    while i > 0 {
        let c = bytes[i - 1];
        if c == b'.' {
            return if i == bytes.len() { String::new() } else { p[i - 1..].to_lowercase() };
        }
        if c == b'/' || c == b'\\' {
            break;
        }
        i -= 1;
    }
    String::new()
}

pub fn lang_id_for_path(p: &str) -> Option<&'static str> {
    let e = ext_of(p);
    LANGUAGES.iter().find(|c| c.exts.contains(&e.as_str()) || c.tsx_exts.contains(&e.as_str())).map(|c| c.id)
}

/// parse.js#langOf restricted to the tree-sitter extensions (the only ones this crate handles).
pub fn lang_of(path: &str) -> &'static str {
    match lang_id_for_path(path) {
        Some(id) => id,
        None => "other",
    }
}

// ── grammar cache ──────────────────────────────────────────────────────────

/// A thread's parser for one grammar (a `Parser` is not shared between threads; the queries are: `queries`).
struct Grammar {
    parser: RefCell<Parser>,
    lang: Language,
    id: &'static str,
    tsx: bool,
}

impl Grammar {
    /// The tags and imports queries, compiled once per process when first run (Python's, PHP's and
    /// TypeScript's are not run: pytags.rs, phptags.rs, tstags.rs) and shared by every parse thread.
    fn queries(&self) -> Result<&'static (Query, usize), String> {
        static QUERIES: [OnceLock<Result<(Query, usize), String>>; 2 * LANGUAGE_COUNT] = [const { OnceLock::new() }; 2 * LANGUAGE_COUNT];
        let (id, lang) = (self.id, &self.lang);
        let at = LANGUAGES.iter().position(|c| c.id == id).ok_or_else(|| format!("{id}: no queries"))?;
        QUERIES[2 * at + usize::from(self.tsx)]
            .get_or_init(|| {
                let tags = query_text_for(id, self.tsx);
                let text = format!("{tags}\n{}", import_query_text_for(id));
                let query = Query::new(lang, &text).map_err(|e| format!("{id} tags/imports query: {e}"))?;
                let split = (0..query.pattern_count()).find(|&i| query.start_byte_for_pattern(i) >= tags.len()).unwrap_or(query.pattern_count());
                Ok((query, split))
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

thread_local! {
    static GRAMMARS: RefCell<HashMap<String, Rc<Grammar>>> = RefCell::new(HashMap::new());
}

fn language_for(id: &str, tsx: bool) -> Language {
    match (id, tsx) {
        ("typescript", false) => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        ("typescript", true) => tree_sitter_typescript::LANGUAGE_TSX.into(),
        ("python", _) => tree_sitter_python::LANGUAGE.into(),
        ("go", _) => tree_sitter_go::LANGUAGE.into(),
        ("rust", _) => tree_sitter_rust::LANGUAGE.into(),
        ("php", _) => tree_sitter_php::LANGUAGE_PHP.into(),
        ("java", _) => tree_sitter_java::LANGUAGE.into(),
        ("csharp", _) => tree_sitter_c_sharp::LANGUAGE.into(),
        ("c", _) => tree_sitter_c::LANGUAGE.into(),
        _ => tree_sitter_cpp::LANGUAGE.into(),
    }
}

// upstream tags.scm + (typescript) tags.upstream-js.scm + tags.local.scm, in that order.
fn query_text_for(id: &str, tsx: bool) -> String {
    let (up, extra, local): (&str, &str, &str) = match id {
        "typescript" => (
            include_str!("../queries/typescript/tags.scm"),
            include_str!("../queries/typescript/tags.upstream-js.scm"),
            include_str!("../queries/typescript/tags.local.scm"),
        ),
        "python" => (include_str!("../queries/python/tags.scm"), "", include_str!("../queries/python/tags.local.scm")),
        "go" => (include_str!("../queries/go/tags.scm"), "", include_str!("../queries/go/tags.local.scm")),
        "rust" => (include_str!("../queries/rust/tags.scm"), "", include_str!("../queries/rust/tags.local.scm")),
        "php" => (include_str!("../queries/php/tags.scm"), "", include_str!("../queries/php/tags.local.scm")),
        "java" => (include_str!("../queries/java/tags.scm"), "", include_str!("../queries/java/tags.local.scm")),
        "csharp" => (include_str!("../queries/csharp/tags.scm"), "", include_str!("../queries/csharp/tags.local.scm")),
        "c" => (include_str!("../queries/c/tags.scm"), "", include_str!("../queries/c/tags.local.scm")),
        _ => (include_str!("../queries/cpp/tags.scm"), "", include_str!("../queries/cpp/tags.local.scm")),
    };
    // JSX: a capitalised element (`<Panel />`) renders a component — a call for the caller index.
    // Only the tsx grammar has these node types.
    let jsx = if tsx { include_str!("../queries/typescript/tags.tsx.scm") } else { "" };
    format!("{up}\n{extra}\n{local}\n{jsx}")
}

fn import_query_text_for(id: &str) -> &'static str {
    match id {
        "typescript" => include_str!("../queries/typescript/imports.scm"),
        "python" => include_str!("../queries/python/imports.scm"),
        "go" => include_str!("../queries/go/imports.scm"),
        "rust" => include_str!("../queries/rust/imports.scm"),
        "php" => include_str!("../queries/php/imports.scm"),
        "java" => include_str!("../queries/java/imports.scm"),
        "csharp" => include_str!("../queries/csharp/imports.scm"),
        "c" => include_str!("../queries/c/imports.scm"),
        _ => include_str!("../queries/cpp/imports.scm"),
    }
}

/// `path`'s grammar with its tags and imports query texts: tests/queries.rs checks that the one query extract_for
/// compiles from the two gives each one's matches.
#[doc(hidden)]
pub fn query_texts_for(path: &str) -> Option<(Language, String, &'static str)> {
    let cfg = cfg_of(lang_id_for_path(path)?)?;
    let tsx = cfg.tsx_exts.contains(&ext_of(path).as_str());
    Some((language_for(cfg.id, tsx), query_text_for(cfg.id, tsx), import_query_text_for(cfg.id)))
}

fn grammar_for(id: &str, path: &str) -> Result<Rc<Grammar>, String> {
    let cfg = cfg_of(id).ok_or_else(|| format!("{id} — searchable, no symbol extractor yet"))?;
    let tsx = cfg.tsx_exts.contains(&ext_of(path).as_str());
    let key = format!("{id}{}", if tsx { ":tsx" } else { "" });
    if let Some(g) = GRAMMARS.with(|m| m.borrow().get(&key).cloned()) {
        return Ok(g);
    }
    let lang = language_for(id, tsx);
    let mut parser = Parser::new();
    parser.set_language(&lang).map_err(|e| e.to_string())?;
    let g = Rc::new(Grammar { parser: RefCell::new(parser), lang, id: cfg.id, tsx });
    GRAMMARS.with(|m| m.borrow_mut().insert(key, g.clone()));
    Ok(g)
}

// ── source text helpers (UTF-16 offsets for output, byte offsets inside) ───

struct Src<'a> {
    s: &'a str,
    b: &'a [u8],
    map: Option<Vec<u32>>, // byte index -> utf16 index; None when ASCII
    line_starts: Vec<usize>,
}

impl<'a> Src<'a> {
    fn new(s: &'a str) -> Self {
        let b = s.as_bytes();
        let map = if s.is_ascii() {
            None
        } else {
            let mut m = vec![0u32; b.len() + 1];
            let mut u = 0u32;
            for (i, ch) in s.char_indices() {
                for k in 0..ch.len_utf8() {
                    m[i + k] = u;
                }
                u += ch.len_utf16() as u32;
            }
            m[b.len()] = u;
            Some(m)
        };
        let mut line_starts = vec![0usize];
        for (i, &c) in b.iter().enumerate() {
            if c == b'\n' {
                line_starts.push(i + 1);
            }
        }
        Src { s, b, map, line_starts }
    }
    fn u(&self, byte: usize) -> usize {
        match &self.map {
            None => byte,
            Some(m) => m[byte.min(self.b.len())] as usize,
        }
    }
    fn line_of(&self, offset: usize) -> usize {
        let at = offset.min(self.b.len());
        // last line start <= at
        self.line_starts.partition_point(|&x| x <= at)
    }
    fn col_of(&self, offset: usize) -> usize {
        let ls = self.line_starts[self.line_of(offset) - 1];
        1 + self.u(offset) - self.u(ls)
    }
    fn slice(&self, a: usize, b: usize) -> &str {
        if a >= b || b > self.b.len() {
            return "";
        }
        std::str::from_utf8(&self.b[a..b]).unwrap_or("")
    }
}

fn is_js_ws(c: char) -> bool {
    matches!(c, '\u{9}' | '\u{a}' | '\u{b}' | '\u{c}' | '\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}
fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_ws)
}

fn trunc_u16(s: &str, n: usize) -> String {
    let mut count = 0;
    for (i, ch) in s.char_indices() {
        let l = ch.len_utf16();
        if count + l > n {
            return s[..i].to_string();
        }
        count += l;
    }
    s.to_string()
}
fn len_u16(s: &str) -> usize {
    s.chars().map(|c| c.len_utf16()).sum()
}

// ── regexes derived from the comment style ─────────────────────────────────

struct StyleRe {
    // cleanDocText
    doc_line: Option<Regex>,   // ^<line>!?\s?
    doc_open: Option<Regex>,   // ^<open>\*?\s?
    doc_close: Option<Regex>,  // \s?<close>$
    // commentAbove
    above_line: Option<Regex>, // ^<line>!?/?\s?
    above_open: Option<Regex>, // ^<open>+\s?
    above_close: Option<Regex>, // \s?<close>+$
}

fn esc(s: &str) -> String {
    regex::escape(s)
}

impl StyleRe {
    /// Compiled once per comment style (the styles are a handful of consts), shared by every file.
    fn get(c: &Comment) -> &'static StyleRe {
        type Key = (Option<&'static str>, Option<&'static str>, Option<&'static str>);
        static CACHE: RwLock<Vec<(Key, &'static StyleRe)>> = RwLock::new(Vec::new());
        let key: Key = (c.line, c.open, c.close);
        if let Some(&(_, re)) = CACHE.read().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, _)| *k == key) {
            return re;
        }
        let mut w = CACHE.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&(_, re)) = w.iter().find(|(k, _)| *k == key) {
            return re;
        }
        let re: &'static StyleRe = Box::leak(Box::new(StyleRe::new(c)));
        w.push((key, re));
        re
    }

    fn new(c: &Comment) -> Self {
        let re = |s: String| Some(Regex::new(&s).unwrap());
        StyleRe {
            doc_line: c.line.and_then(|l| re(format!(r"^{}!?\s?", esc(l)))),
            doc_open: c.open.and_then(|o| re(format!(r"^{}\*?\s?", esc(o)))),
            doc_close: c.close.and_then(|x| re(format!(r"\s?{}$", esc(x)))),
            above_line: c.line.and_then(|l| re(format!(r"^{}!?/?\s?", esc(l)))),
            // JS escapes the whole string, then applies `+` to its last char.
            above_open: c.open.and_then(|o| re(format!(r"^{}+\s?", quant_last(o)))),
            above_close: c.close.and_then(|x| re(format!(r"\s?{}+$", quant_last(x)))),
        }
    }
}

// `escapeRe(s) + '+'` applies `+` to the last escaped unit only: all but the last char, then the last, then +.
fn quant_last(s: &str) -> String {
    // return the escaped string without the trailing `+` (the caller appends it)
    esc(s)
}

fn strip_quotes(text: &str) -> String {
    for q in ["\"\"\"", "'''", "\"", "'", "`"] {
        if text.starts_with(q) && text.ends_with(q) && len_u16(text) >= q.len() * 2 {
            return js_trim(&text[q.len()..text.len() - q.len()]).to_string();
        }
    }
    js_trim(text).to_string()
}

fn lead_star(t: &str) -> String {
    // /^\*\s?/
    if let Some(r) = t.strip_prefix('*') {
        let mut it = r.chars();
        match it.next() {
            Some(c) if is_js_ws(c) => it.as_str().to_string(),
            _ => r.to_string(),
        }
    } else {
        t.to_string()
    }
}

fn clean_doc_text(raws: &[String], style: &Comment, re: &StyleRe) -> String {
    let parts: Vec<String> = raws
        .iter()
        .map(|raw| {
            let s = js_trim(raw);
            if s.starts_with(['"', '\'', '`']) {
                return strip_quotes(s);
            }
            // style is always Some in the languages here
            s.split('\n')
                .map(|l| {
                    let t = js_trim(l);
                    if style.line.map_or(false, |x| t.starts_with(x)) {
                        return re.doc_line.as_ref().unwrap().replace(t, "").to_string();
                    }
                    if style.open.map_or(false, |x| t.starts_with(x)) {
                        let a = re.doc_open.as_ref().unwrap().replace(t, "").to_string();
                        return re.doc_close.as_ref().unwrap().replace(&a, "").to_string();
                    }
                    lead_star(t)
                })
                .collect::<Vec<_>>()
                .join(" ")
                .trim_matches(is_js_ws)
                .to_string()
        })
        .collect();
    trunc_u16(js_trim(&parts.join(" ")), 400)
}

fn comment_above(src: &Src, start: usize, prev_end: usize, style: &Comment, re: &StyleRe) -> String {
    let before = src.slice(prev_end, start);
    let lines: Vec<&str> = before.split('\n').map(js_trim).collect();
    let mut doc: Vec<String> = Vec::new();
    for l in lines.iter().rev() {
        let l = *l;
        if l.is_empty() {
            if !doc.is_empty() {
                break;
            }
            continue;
        }
        if style.line.map_or(false, |x| l.starts_with(x)) {
            doc.insert(0, re.above_line.as_ref().unwrap().replace(l, "").to_string());
            continue;
        }
        if let (Some(close), Some(open)) = (style.close, style.open) {
            if l.ends_with(close) || l.starts_with(open) || l.starts_with('*') {
                let a = re.above_open.as_ref().unwrap().replace(l, "").to_string();
                let b = re.above_close.as_ref().unwrap().replace(&a, "").to_string();
                doc.insert(0, lead_star(&b));
                continue;
            }
        }
        break;
    }
    trunc_u16(js_trim(&doc.join(" ")), 400)
}

// ── signature ──────────────────────────────────────────────────────────────

const SIGNATURE_MAX: usize = 300;
const BODY_TYPES: &[&str] = &["statement_block", "block", "class_body", "declaration_list", "field_declaration_list", "compound_statement"];

fn find_body_start(node: Node) -> Option<usize> {
    if let Some(b) = node.child_by_field_name("body") {
        return Some(b.start_byte());
    }
    for i in 0..node.child_count() {
        let c = node.child(i).unwrap();
        if BODY_TYPES.contains(&c.kind()) {
            return Some(c.start_byte());
        }
    }
    for i in 0..node.child_count() {
        let child = node.child(i).unwrap();
        if let Some(n) = child.child_by_field_name("body") {
            return Some(n.start_byte());
        }
        for j in 0..child.child_count() {
            let g = child.child(j).unwrap();
            if BODY_TYPES.contains(&g.kind()) {
                return Some(g.start_byte());
            }
        }
    }
    None
}

struct SigRe {
    open: Regex,
    close: Regex,
    tail: Regex,
}

fn sig_re() -> &'static SigRe {
    static R: OnceLock<SigRe> = OnceLock::new();
    R.get_or_init(|| SigRe {
        open: Regex::new(r"([(\[]) ").unwrap(),
        close: Regex::new(r",? ([)\]])").unwrap(),
        tail: Regex::new(r"\s*[{:]\s*$").unwrap(),
    })
}

fn signature_of(src: &Src, content_start: usize, node: Node, re: &SigRe) -> String {
    let end = find_body_start(node).unwrap_or(node.end_byte());
    let raw = src.slice(content_start, end);
    // JS \s differs slightly from Rust's; collapse by JS whitespace set.
    let mut collapsed = String::with_capacity(raw.len());
    let mut in_ws = false;
    for ch in raw.chars() {
        if is_js_ws(ch) || ch == '\u{2028}' {
            if !in_ws {
                collapsed.push(' ');
            }
            in_ws = true;
        } else {
            collapsed.push(ch);
            in_ws = false;
        }
    }
    let a = re.open.replace_all(&collapsed, "$1").to_string();
    let b = re.close.replace_all(&a, "$1").to_string();
    let c = js_trim(&b).to_string();
    let d = re.tail.replace(&c, "").to_string();
    if len_u16(&d) > SIGNATURE_MAX {
        format!("{}…", trunc_u16(&d, SIGNATURE_MAX))
    } else {
        d
    }
}

// ── decorators / widening ──────────────────────────────────────────────────

fn decorated_span<'t>(up: &Up<'t>, node: Node<'t>, dec: &Option<Decorators>) -> (usize, usize, usize) {
    let mut start = node.start_byte();
    let mut end = node.end_byte();
    let mut content_start = node.start_byte();
    let Some(dec) = dec else { return (start, content_start, end) };
    if !dec.wrapper.is_empty() {
        if let Some(p) = up.parent(node) {
            if dec.wrapper.contains(&p.kind()) {
                start = p.start_byte();
                end = p.end_byte();
            }
        }
    }
    if !dec.sibling.is_empty() {
        let mut prev = up.prev_sibling(node);
        while let Some(p) = prev {
            if !dec.sibling.contains(&p.kind()) {
                break;
            }
            start = p.start_byte();
            prev = up.prev_sibling(p);
        }
    }
    if !dec.leading.is_empty() {
        let mut i = 0usize;
        let mut child = node.child(0);
        while let Some(c) = child {
            if !dec.leading.contains(&c.kind()) {
                break;
            }
            i += 1;
            child = node.child(i);
        }
        if let Some(c) = child {
            content_start = c.start_byte();
        }
    }
    (start, content_start, end)
}

fn widen_to_parent<'t>(up: &Up<'t>, node: Node<'t>, widen: &Option<(&'static [&'static str], bool)>) -> Node<'t> {
    let Some((types, sole)) = widen else { return node };
    let mut at = node;
    while let Some(p) = up.parent(at) {
        if !types.contains(&p.kind()) {
            break;
        }
        if *sole {
            let mut cur = p.walk();
            let n = p.named_children(&mut cur).filter(|c| c.kind() == at.kind()).count();
            if n > 1 {
                break;
            }
        }
        at = p;
    }
    at
}

// ── syntax errors ──────────────────────────────────────────────────────────

struct SyntaxError {
    start: usize,
    end: usize,
    is_missing: bool,
}

fn collect_syntax_errors(root: Node) -> Vec<SyntaxError> {
    let mut errors = Vec::new();
    let mut cursor = root.walk();
    // iterative pre-order walk over every node (named and anonymous)
    loop {
        let node = cursor.node();
        if node.kind() == "ERROR" || node.is_missing() {
            let end = node.end_byte();
            errors.push(SyntaxError { start: node.start_byte(), end: if end != 0 { end } else { node.start_byte() + 1 }, is_missing: node.is_missing() });
        }
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return errors;
            }
        }
    }
}

// ── symbol extraction ──────────────────────────────────────────────────────

const KIND_PRIORITY: &[&str] = &["method", "function", "class", "interface", "enum", "type", "constant", "module"];
fn kind_rank(k: &str) -> usize {
    KIND_PRIORITY.iter().position(|x| *x == k).unwrap_or(KIND_PRIORITY.len())
}

struct Raw<'t> {
    kind: String,
    name: Option<String>,
    node: Node<'t>,
    doc: Option<String>,
    parent: Option<String>,
}

struct Def<'t> {
    name: String,
    kind: String,
    start: usize,
    content_start: usize,
    end: usize,
    explicit_parent: Option<String>,
    doc: Option<String>,
    node: Node<'t>,
    parent_def: Option<usize>,
    parent: Option<String>,
    path: Option<String>, // None until settled (JS: undefined)
}

/// How deep symbols nest in their paths (see build_symbols). The deepest seen in ~26,000 real files of 13 languages: 5.
const MAX_NESTING: usize = 64;

/// For each span (sorted by start, then end descending), the index of the innermost other span containing it: the
/// one of least `len` (ties: the lowest index) among those with start <= its start and end >= its end, identical spans
/// included. Spans may cross. O(n log n): a span earlier in the order has start <= this start, so it contains this one
/// when its end is >= this end (a minimum over ends, kept in a segment tree); a span later in the order contains it only
/// with the same start and end (the next one, if any, is the best of those).
fn innermost_containing(spans: &[(usize, usize)], len: &dyn Fn(usize) -> usize) -> Vec<Option<usize>> {
    let n = spans.len();
    let mut ends: Vec<usize> = spans.iter().map(|s| s.1).collect();
    ends.sort_unstable();
    ends.dedup();
    let size = ends.len().next_power_of_two().max(1);
    // per end position: the least (len, index) seen so far
    let mut tree: Vec<(usize, usize)> = vec![(usize::MAX, usize::MAX); 2 * size];
    let mut out = vec![None; n];
    for i in 0..n {
        let at = ends.partition_point(|&e| e < spans[i].1);
        // min over positions at..size
        let (mut lo, mut hi) = (at + size, 2 * size);
        let mut best = (usize::MAX, usize::MAX);
        while lo < hi {
            if lo & 1 == 1 {
                best = best.min(tree[lo]);
                lo += 1;
            }
            if hi & 1 == 1 {
                hi -= 1;
                best = best.min(tree[hi]);
            }
            lo >>= 1;
            hi >>= 1;
        }
        let mut pick = (best.1 != usize::MAX).then_some(best);
        if i + 1 < n && spans[i + 1] == spans[i] {
            let l = len(i + 1);
            if pick.is_none_or(|(bl, _)| l < bl) {
                pick = Some((l, i + 1));
            }
        }
        out[i] = pick.map(|(_, j)| j);
        let mut x = at + size;
        let v = (len(i), i);
        while x >= 1 {
            if v < tree[x] {
                tree[x] = v;
            }
            x >>= 1;
        }
    }
    out
}

fn truthy(o: &Option<String>) -> bool {
    o.as_ref().map_or(false, |s| !s.is_empty())
}

struct Ref {
    /// the reference node's byte range
    at: (usize, usize),
    name: String,
    kind: String,
    line: usize,
    /// a call's receiver when it is a plain name (`this`, `self`, an identifier)
    recv: Option<String>,
    /// a `bind`'s class (`x = new Foo()` → Foo)
    of: Option<String>,
}

/// One match of a tags query, by capture role (all build_symbols reads of it).
#[derive(Default)]
pub(crate) struct TagCaps<'q, 't> {
    /// `@definition.KIND`: (KIND, node)
    pub def: Option<(&'q str, Node<'t>)>,
    pub name: Option<Node<'t>>,
    pub parent: Option<Node<'t>>,
    /// `@reference.KIND`: (KIND, node)
    pub rf: Option<(&'q str, Node<'t>)>,
    pub recv: Option<Node<'t>>,
    pub of: Option<Node<'t>>,
    pub docs: Vec<Node<'t>>,
}

/// The tags and imports queries' matches (one query: patterns before `split` are the tags query's), each in the
/// cursor's order.
fn query_both<'q, 't>(query: &'q Query, split: usize, root: Node<'t>, src: &[u8]) -> (Vec<TagCaps<'q, 't>>, Vec<ImportCaps<'q, 't>>) {
    let names = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, root, src);
    let (mut tags, mut imports) = (Vec::new(), Vec::new());
    while let Some(m) = matches.next() {
        if m.pattern_index < split {
            tags.push(tag_caps(names, m.captures));
        } else if let Some(i) = import_caps(names, m.captures) {
            imports.push(i);
        }
    }
    (tags, imports)
}

fn tag_caps<'q, 't>(names: &[&'q str], captures: &[tree_sitter::QueryCapture<'t>]) -> TagCaps<'q, 't> {
    let mut t = TagCaps::default();
    for c in captures {
        let cn: &'q str = names[c.index as usize];
        if let Some(k) = cn.strip_prefix("definition.") {
            t.def = Some((k, c.node));
        } else if cn == "name" {
            t.name = Some(c.node);
        } else if cn == "doc" {
            t.docs.push(c.node);
        } else if cn == "parent" {
            t.parent = Some(c.node);
        } else if let Some(k) = cn.strip_prefix("reference.") {
            t.rf = Some((k, c.node));
        } else if cn == "recv" {
            t.recv = Some(c.node);
        } else if cn == "of" {
            t.of = Some(c.node);
        }
    }
    t
}

fn build_symbols<'t>(cfg: &Cfg, src: &Src, matches: Vec<TagCaps<'_, 't>>, arena: Option<&Arena<'t>>) -> (Vec<Value>, Vec<Ref>) {
    let up = Up::new(arena);
    let style = cfg.comment;
    let sre = StyleRe::get(&style);

    let mut raw: Vec<Raw> = Vec::new();
    let mut standalone: Vec<(usize, usize, String)> = Vec::new();
    let mut refs: Vec<Ref> = Vec::new();

    let mut ref_at: HashMap<(usize, usize, String), usize> = HashMap::new();
    for m in matches {
        let TagCaps { def, name, parent, rf, recv, of, docs } = m;
        let doc_texts = |docs: &[Node]| -> Vec<String> { docs.iter().map(|n| text_of(*n, src.b).into_owned()).collect() };
        if let Some((kind, node)) = def {
            raw.push(Raw {
                kind: kind.to_string(),
                name: name.map(|n| text_of(n, src.b).into_owned()),
                node,
                doc: if docs.is_empty() { None } else { Some(clean_doc_text(&doc_texts(&docs), &style, sre)) },
                parent: parent.map(|n| text_of(n, src.b).into_owned()),
            });
        } else if let Some((kind, node)) = rf {
            let kind = kind.to_string();
            let recv = recv.map(|n| text_of(n, src.b).into_owned());
            // Two patterns over the same node (upstream's and the local one with a receiver) are one
            // reference: keep the first, add the receiver the other one saw.
            let key = (node.start_byte(), node.end_byte(), kind.clone());
            if let Some(&i) = ref_at.get(&key) {
                let r: &mut Ref = &mut refs[i];
                if r.recv.is_none() {
                    r.recv = recv;
                }
                continue;
            }
            ref_at.insert(key, refs.len());
            refs.push(Ref {
                at: (node.start_byte(), node.end_byte()),
                name: name.map(|n| text_of(n, src.b).into_owned()).unwrap_or_else(|| text_of(node, src.b).into_owned()),
                kind,
                line: src.line_of(node.start_byte()),
                recv,
                of: of.map(|n| text_of(n, src.b).into_owned()),
            });
        } else if !docs.is_empty() && name.is_none() {
            let start = docs.iter().map(|n| n.start_byte()).min().unwrap();
            let end = docs.iter().map(|n| n.end_byte()).max().unwrap();
            standalone.push((start, end, clean_doc_text(&doc_texts(&docs), &style, sre)));
        }
    }

    // Merge same-range matches.
    let mut order: Vec<Raw> = Vec::new();
    let mut by_range: HashMap<(usize, usize), usize> = HashMap::new();
    for d in raw {
        if d.name.is_none() {
            continue;
        }
        let key = (d.node.start_byte(), d.node.end_byte());
        match by_range.get(&key) {
            None => {
                by_range.insert(key, order.len());
                order.push(d);
            }
            Some(&i) => {
                let ex = &mut order[i];
                if kind_rank(&d.kind) < kind_rank(&ex.kind) {
                    ex.kind = d.kind.clone();
                }
                if !truthy(&ex.doc) && truthy(&d.doc) {
                    ex.doc = d.doc.clone();
                }
                if !truthy(&ex.parent) && truthy(&d.parent) {
                    ex.parent = d.parent.clone();
                }
            }
        }
    }
    let mut defs: Vec<Def> = order
        .into_iter()
        .map(|d| {
            let node = widen_to_parent(&up, d.node, &cfg.widen);
            let (start, content_start, end) = decorated_span(&up, node, &cfg.decorators);
            Def {
                name: d.name.unwrap(),
                kind: d.kind,
                start,
                content_start,
                end,
                explicit_parent: d.parent,
                doc: d.doc,
                node,
                parent_def: None,
                parent: None,
                path: None,
            }
        })
        .collect();

    // Widening can land two captures of one definition on the same span: one symbol, best kind.
    let mut seen: HashMap<(usize, usize, String), usize> = HashMap::new();
    let mut remove = vec![false; defs.len()];
    for i in (0..defs.len()).rev() {
        let key = (defs[i].start, defs[i].end, defs[i].name.clone());
        match seen.get(&key) {
            None => {
                seen.insert(key, i);
            }
            Some(&o) => {
                let (dk, dd, dp) = (defs[i].kind.clone(), defs[i].doc.clone(), defs[i].explicit_parent.clone());
                let other = &mut defs[o];
                if kind_rank(&dk) < kind_rank(&other.kind) {
                    other.kind = dk;
                }
                if !truthy(&other.doc) && truthy(&dd) {
                    other.doc = dd;
                }
                if !truthy(&other.explicit_parent) && truthy(&dp) {
                    other.explicit_parent = dp;
                }
                remove[i] = true;
            }
        }
    }
    let mut it = remove.iter();
    defs.retain(|_| !*it.next().unwrap());

    // Nesting.
    defs.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    let n = defs.len();
    let spans: Vec<(usize, usize)> = defs.iter().map(|d| (d.start, d.end)).collect();
    let parents = innermost_containing(&spans, &|i| src.u(spans[i].1) - src.u(spans[i].0));
    for i in 0..n {
        if truthy(&defs[i].explicit_parent) {
            defs[i].parent = defs[i].explicit_parent.clone();
            continue;
        }
        defs[i].parent_def = parents[i];
        defs[i].parent = None;
    }
    // A symbol's path names all its ancestors: past MAX_NESTING levels (no real file comes near) the deeper symbols
    // hang off the ancestor at that level, so a pathological file (thousands of nested classes) makes paths of
    // bounded length instead of a quadratic amount of text.
    let mut level = vec![0usize; n];
    for i in 0..n {
        if truthy(&defs[i].explicit_parent) {
            defs[i].path = Some(format!("{}.{}", defs[i].explicit_parent.as_ref().unwrap(), defs[i].name));
        } else if let Some(mut p) = defs[i].parent_def {
            if level[p] >= MAX_NESTING {
                // p sits below the cap: its own parent is the ancestor at the cap
                if let Some(q) = defs[p].parent_def.filter(|_| level[p] > MAX_NESTING) {
                    p = q;
                }
                defs[i].parent_def = Some(p);
            }
            level[i] = level[p] + 1;
            let pp = defs[p].path.clone();
            defs[i].parent = pp.clone();
            defs[i].path = Some(format!("{}.{}", pp.as_deref().unwrap_or("undefined"), defs[i].name));
        } else {
            defs[i].path = Some(defs[i].name.clone());
        }
    }

    // Doc fallback.
    for (s, e, text) in &standalone {
        let mut owner: Option<usize> = None;
        for (j, d) in defs.iter().enumerate() {
            if *s >= d.start && *e <= d.end {
                let better = match owner {
                    None => true,
                    Some(o) => (src.u(d.end) - src.u(d.start)) < (src.u(defs[o].end) - src.u(defs[o].start)),
                };
                if better {
                    owner = Some(j);
                }
            }
        }
        if let Some(o) = owner {
            if !truthy(&defs[o].doc) {
                defs[o].doc = Some(text.clone());
            }
        }
    }
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by_key(|&i| defs[i].start); // stable
    let mut prev_end = 0usize;
    for i in idx {
        if !truthy(&defs[i].doc) {
            let c = comment_above(src, defs[i].start, prev_end, &style, sre);
            defs[i].doc = if c.is_empty() { None } else { Some(c) };
        }
        prev_end = defs[i].end;
    }

    let sig_re = sig_re();
    let symbols = defs
        .iter()
        .map(|d| {
            let mut o = Map::new();
            o.insert("name".into(), json!(d.name));
            o.insert("kind".into(), json!(d.kind));
            o.insert("path".into(), json!(d.path.clone().unwrap_or_else(|| "undefined".into())));
            if truthy(&d.parent) {
                o.insert("parent".into(), json!(d.parent));
            }
            o.insert("start".into(), json!(src.u(d.start)));
            o.insert("end".into(), json!(src.u(d.end)));
            o.insert("lineStart".into(), json!(src.line_of(d.start)));
            o.insert("lineEnd".into(), json!(src.line_of(d.end)));
            o.insert("signature".into(), json!(signature_of(src, d.content_start, d.node, sig_re)));
            o.insert("doc".into(), json!(d.doc.clone().unwrap_or_default()));
            if is_exported(&up, cfg.id, d.node, &d.name, d.parent.as_deref().filter(|s| !s.is_empty()), src.b) {
                o.insert("exported".into(), json!(true));
            }
            Value::Object(o)
        })
        .collect();
    (symbols, refs)
}

// ── imports ────────────────────────────────────────────────────────────────

struct ImportGroup {
    family: String,
    start: usize,
    source: Option<String>,
    names: Vec<(String, String)>,
}

/// One match of an imports query: the statement and its family, `@F.source`, `@F.name`, `@F.importedName`.
pub(crate) struct ImportCaps<'q, 't> {
    pub stmt: (Node<'t>, &'q str),
    pub source: Option<Node<'t>>,
    pub local: Option<Node<'t>>,
    pub imported: Option<Node<'t>>,
}

/// An imports match's statement and its family, `@F.source`, `@F.name`, `@F.importedName` (None: no statement).
fn import_caps<'q, 't>(cn: &[&'q str], captures: &[tree_sitter::QueryCapture<'t>]) -> Option<ImportCaps<'q, 't>> {
    let mut stmt: Option<(Node, &'q str)> = None;
    let mut source: Option<Node> = None;
    let mut local: Option<Node> = None;
    let mut imported: Option<Node> = None;
    for c in captures {
        let name: &'q str = cn[c.index as usize];
        let (fam, role) = match name.rfind('.') {
            Some(d) => (&name[..d], &name[d + 1..]),
            None => (name, name),
        };
        match role {
            "stmt" => stmt = Some((c.node, fam)),
            "source" => source = Some(c.node),
            "name" => local = Some(c.node),
            "importedName" => imported = Some(c.node),
            _ => {}
        }
    }
    Some(ImportCaps { stmt: stmt?, source, local, imported })
}

fn build_imports(src: &Src, matches: Vec<ImportCaps>) -> Vec<(usize, Value)> {
    let mut groups: Vec<ImportGroup> = Vec::new();
    let mut index: HashMap<(String, usize, usize), usize> = HashMap::new();
    for m in matches {
        let ImportCaps { stmt: (snode, family), source, local, imported } = m;
        let family = family.to_string();
        let mut names = Vec::new();
        if let Some(l) = local {
            let lt = text_of(l, src.b).into_owned();
            names.push((lt.clone(), imported.map(|i| text_of(i, src.b).into_owned()).unwrap_or(lt)));
        } else if let Some(i) = imported {
            let t = text_of(i, src.b).into_owned();
            names.push((t.clone(), t));
        }
        let key = (family.clone(), snode.start_byte(), snode.end_byte());
        let gi = *index.entry(key).or_insert_with(|| {
            groups.push(ImportGroup { family: family.clone(), start: snode.start_byte(), source: None, names: vec![] });
            groups.len() - 1
        });
        let g = &mut groups[gi];
        if let Some(s) = source {
            if g.source.is_none() {
                g.source = Some(text_of(s, src.b).into_owned());
            }
        }
        g.names.extend(names);
    }
    groups
        .into_iter()
        .map(|g| {
            (g.start, json!({
                "local": null,
                "from": g.source,
                "line": src.line_of(g.start),
                "kind": g.family,
                "reexport": g.family == "reexport",
                "names": if g.names.is_empty() { Value::Null } else { Value::Array(g.names.iter().map(|(l, i)| json!({"local": l, "imported": i})).collect()) },
            }))
        })
        .collect()
}

/// Everything read from one parse: (symbols, imports, references).
fn read_tree(id: &str, path: &str, cfg: &Cfg, src: &Src, root: Node, g: &Grammar) -> Result<(Vec<Value>, Vec<Value>, Vec<Value>), String> {
    // Python, PHP, TypeScript/TSX: both queries (and the scope pass) from one walk over one arena (pytags.rs,
    // phptags.rs, tstags.rs); the other languages run the queries. TypeScript can be sent back to the cursor or
    // checked against it: `ts_walk`.
    let walk = if id == "typescript" { ts_walk() } else { TsWalk::Direct };
    let arena = (matches!(id, "python" | "php" | "typescript") && walk != TsWalk::Cursor && !by_queries()).then(|| Arena::new(root));
    let (tags, import_matches) = match (&arena, id) {
        (Some(a), "python") => (crate::pytags::tags(a), crate::pytags::imports(a)),
        (Some(a), "typescript") => {
            let mut direct = crate::tstags::tags_and_imports(a, src.b, g.tsx);
            if walk == TsWalk::Verify {
                if TS_WALK_SABOTAGE.with(|s| s.get()) {
                    direct.0.pop();
                }
                let (query, split) = g.queries()?;
                let cursor = query_both(query, *split, root, src.b);
                if show_matches(&direct.0, &direct.1) != show_matches(&cursor.0, &cursor.1) {
                    TS_WALK_MISMATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    eprintln!("okcode: OKCODE_TS_WALK=verify: the TypeScript walk (tstags.rs) differs from the query cursor in {path}; the cursor's result is used");
                    direct = cursor;
                }
            }
            direct
        }
        (Some(a), _) => (crate::phptags::tags(a, src.b), crate::phptags::imports(a)),
        (None, _) => {
            let (query, split) = g.queries()?;
            query_both(query, *split, root, src.b)
        }
    };
    let (symbols, mut refs) = build_symbols(cfg, src, tags, arena.as_ref());
    let mut imports = build_imports(src, import_matches);
    let mut binds: Vec<(usize, String, String)> = Vec::new();
    match id {
        "php" => {
            let f = crate::php::facts(arena.unwrap_or_else(|| Arena::new(root)), src.b);
            refs.retain(|r| r.kind != "call" || !f.not_calls.contains(&r.at));
            for r in refs.iter_mut().filter(|r| r.kind == "call") {
                if let Some(v) = f.recv.get(&r.at) {
                    r.recv = Some(v.clone());
                }
            }
            imports.extend(f.includes.into_iter().map(|(at, kind, from)| {
                (at, json!({ "local": null, "from": from, "line": src.line_of(at), "kind": kind, "reexport": false, "names": null }))
            }));
            imports.sort_by_key(|x| x.0);
            binds = f.binds;
            if !f.table.is_empty() {
                let paths: HashMap<(&str, u64), &str> = symbols
                    .iter()
                    .filter(|x| x["kind"] != "constant")
                    .filter_map(|x| Some(((x["name"].as_str()?, x["start"].as_u64()?), x["path"].as_str()?)))
                    .collect();
                let path_of = |n: &str, at: usize| paths.get(&(n, src.u(at) as u64)).map_or(n, |p| *p).to_string();
                binds.push((0, "php".into(), format!("=php:{}", f.table.json(&path_of))));
            }
        }
        "python" => binds = crate::pyvalues::facts(root, arena.unwrap_or_else(|| Arena::new(root)), src.b),
        _ => {}
    }
    refs.extend(binds.into_iter().map(|(at, name, of)| Ref { at: (at, at), name, kind: "bind".into(), line: src.line_of(at), recv: None, of: Some(of) }));
    Ok((symbols, imports.into_iter().map(|x| x.1).collect(), refs.iter().map(ref_json).collect()))
}

fn ref_json(r: &Ref) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("name".into(), json!(r.name));
    m.insert("kind".into(), json!(r.kind));
    m.insert("line".into(), json!(r.line));
    if let Some(v) = &r.recv {
        m.insert("recv".into(), json!(v));
    }
    if let Some(v) = &r.of {
        m.insert("of".into(), json!(v));
    }
    Value::Object(m)
}

// ── public entry points ────────────────────────────────────────────────────

thread_local! {
    static BY_QUERIES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
fn by_queries() -> bool {
    BY_QUERIES.with(|q| q.get())
}

/// How TypeScript/TSX files are read. `OKCODE_TS_WALK` (read once per process) is a diagnostic switch, not a user
/// setting: unset (or anything else) = tstags.rs's direct walk; `cursor` = the query cursor, as before tstags.rs (a
/// way out should the walk ever be found to differ: the analyzer version is the same either way, so rows already
/// stored are not re-analysed by it); `verify` = both on every file: a difference is reported on stderr with the file's path,
/// and the cursor's result is used. Unset costs one `OnceLock` read per file.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TsWalk {
    Direct,
    Cursor,
    Verify,
}

static TS_WALK_MISMATCHES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
thread_local! {
    /// tests: a mode in place of the environment's
    static TS_WALK_OVERRIDE: std::cell::Cell<Option<TsWalk>> = const { std::cell::Cell::new(None) };
    /// tests: `verify` drops the walk's last tags match, to see a difference reported
    static TS_WALK_SABOTAGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[doc(hidden)]
pub fn ts_walk() -> TsWalk {
    static ENV: OnceLock<TsWalk> = OnceLock::new();
    TS_WALK_OVERRIDE.with(|o| o.get()).unwrap_or_else(|| {
        *ENV.get_or_init(|| match std::env::var("OKCODE_TS_WALK").as_deref() {
            Ok("cursor") => TsWalk::Cursor,
            Ok("verify") => TsWalk::Verify,
            _ => TsWalk::Direct,
        })
    })
}

/// Tests: this thread's TypeScript mode (None: the environment's), and whether `verify` sabotages the walk.
#[doc(hidden)]
pub fn set_ts_walk(mode: Option<TsWalk>, sabotage: bool) {
    TS_WALK_OVERRIDE.with(|o| o.set(mode));
    TS_WALK_SABOTAGE.with(|s| s.set(sabotage));
}

/// How many files `verify` found different, in this process.
#[doc(hidden)]
pub fn ts_walk_mismatches() -> usize {
    TS_WALK_MISMATCHES.load(std::sync::atomic::Ordering::Relaxed)
}

/// tags and imports matches as text (node ranges, kinds, roles): what `verify` and tests/tstags.rs compare.
fn show_matches(tags: &[TagCaps], imports: &[ImportCaps]) -> (Vec<String>, Vec<String>) {
    let r = |n: &Node| format!("{}-{}", n.start_byte(), n.end_byte());
    let o = |n: &Option<Node>| n.as_ref().map_or("-".into(), r);
    let k = |x: &Option<(&str, Node)>| x.as_ref().map_or("-".into(), |(k, n)| format!("{k}@{}", r(n)));
    let t = tags.iter().map(|m| {
        format!("def={} rf={} name={} recv={} of={} parent={} docs={:?}", k(&m.def), k(&m.rf), o(&m.name), o(&m.recv), o(&m.of), o(&m.parent), m.docs.iter().map(r).collect::<Vec<_>>())
    });
    let i = imports.iter().map(|m| format!("{}@{} source={} local={} imported={}", m.stmt.1, r(&m.stmt.0), o(&m.source), o(&m.local), o(&m.imported)));
    (t.collect(), i.collect())
}

/// `extract_for` with every language read by the query cursors, Python, PHP and TypeScript too instead of
/// pytags.rs, phptags.rs and tstags.rs: what tests/{pytags,phptags,tstags}.rs hold the two to.
#[doc(hidden)]
pub fn extract_for_by_queries(id: &str, path: &str, text: &str) -> Result<Value, String> {
    // reset on the way out, a panic included (tests catch them and go on on the same thread)
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BY_QUERIES.with(|q| q.set(false));
        }
    }
    BY_QUERIES.with(|q| q.set(true));
    let _reset = Reset;
    extract_for(id, path, text)
}

/// A TypeScript/TSX file's tags and imports matches as text, from tstags.rs (`direct`) or from the query cursor: what
/// tests/tstags.rs compares match by match (extract_for's result hides some differences, e.g. a dropped duplicate).
#[doc(hidden)]
pub fn ts_matches(path: &str, text: &str, direct: bool) -> Result<(Vec<String>, Vec<String>), String> {
    let g = grammar_for("typescript", path)?;
    let tree = g.parser.borrow_mut().parse(text, None).ok_or("tree-sitter parse failed")?;
    let root = tree.root_node();
    if direct {
        let a = Arena::new(root);
        let (t, i) = crate::tstags::tags_and_imports(&a, text.as_bytes(), g.tsx);
        Ok(show_matches(&t, &i))
    } else {
        let (query, split) = g.queries()?;
        let (t, i) = query_both(query, *split, root, text.as_bytes());
        Ok(show_matches(&t, &i))
    }
}

/// `extractFor`: the symbols/imports/exports/references/analyzerVersion object.
pub fn extract_for(id: &str, path: &str, text: &str) -> Result<Value, String> {
    let cfg = cfg_of(id).ok_or_else(|| format!("{id} — searchable, no symbol extractor yet"))?;
    let g = grammar_for(id, path)?;
    let tree = g.parser.borrow_mut().parse(text, None).ok_or("tree-sitter parse failed")?;
    let src = Src::new(text);
    let root = tree.root_node();
    let (symbols, imports, references) = read_tree(id, path, cfg, &src, root, &g)?;
    let exports: Vec<Value> = symbols.iter().filter(|s| s.get("exported").is_some() && s.get("parent").is_none()).map(|s| s["name"].clone()).collect();
    // (built by hand: `json!` would serialize a copy of each list)
    let mut out = Map::with_capacity(6);
    out.insert("symbols".into(), Value::Array(symbols));
    out.insert("imports".into(), Value::Array(imports));
    out.insert("exports".into(), Value::Array(exports));
    out.insert("references".into(), Value::Array(references));
    out.insert("analyzerVersion".into(), Value::String(format!("{}:q{}.{}", manifest_version(id), cfg.query_version, cfg.import_query_version)));
    let mut out = Value::Object(out);
    // The lines of the ERROR/MISSING nodes (1-based, distinct, first SYNTAX_ERROR_LINES): a parse that
    // recovered — symbols past an error may be missing. Absent on a clean parse.
    let lines = syntax_error_lines(&src, root);
    if !lines.is_empty() {
        out["syntaxErrors"] = json!(lines);
    }
    Ok(out)
}

/// How many syntax-error lines a record keeps.
pub const SYNTAX_ERROR_LINES: usize = 20;

fn syntax_error_lines(src: &Src, root: Node) -> Vec<usize> {
    if !root.has_error() {
        return Vec::new();
    }
    let mut lines: Vec<usize> = Vec::new();
    for e in collect_syntax_errors(root) {
        let l = src.line_of(e.start);
        if lines.last() != Some(&l) && !lines.contains(&l) {
            lines.push(l);
            if lines.len() >= SYNTAX_ERROR_LINES {
                break;
            }
        }
    }
    lines
}

fn diagnostics_of(text: &str, tree: &tree_sitter::Tree) -> Vec<Value> {
    let src = Src::new(text);
    collect_syntax_errors(tree.root_node())
        .into_iter()
        .map(|e| {
            json!({
                "source": "treesitter-syntax",
                "code": if e.is_missing { "MISSING" } else { "ERROR" },
                "severity": "error",
                "message": if e.is_missing { "expected syntax is missing" } else { "unexpected syntax" },
                "start": src.u(e.start),
                "end": src.u(e.end),
                "line": src.line_of(e.start),
                "column": src.col_of(e.start),
                "endLine": src.line_of(e.end),
            })
        })
        .collect()
}

/// ERROR/MISSING nodes as diagnostics in the shared shape (`syntaxDiagnostics`).
pub fn syntax_diagnostics(path: &str, text: &str) -> Vec<Value> {
    let Some(id) = lang_id_for_path(path) else { return vec![] };
    let Ok(g) = grammar_for(id, path) else { return vec![] };
    let Some(tree) = g.parser.borrow_mut().parse(text, None) else { return vec![] };
    diagnostics_of(text, &tree)
}

/// `jsxSyntaxDiagnostics`: the forced-TSX parse's ERROR/MISSING nodes for a JS-family candidate.
pub fn jsx_syntax_diagnostics(text: &str) -> Vec<Value> {
    let Ok(g) = grammar_for("typescript", "x.tsx") else { return vec![] };
    let Some(tree) = g.parser.borrow_mut().parse(text, None) else { return vec![] };
    diagnostics_of(text, &tree)
}

/// `extractJsxFallback`: extractFor over the forced-TSX grammar, plus `hasErrors`.
pub fn extract_jsx_fallback(text: &str) -> Result<Value, String> {
    let cfg = cfg_of("typescript").ok_or("typescript")?;
    let g = grammar_for("typescript", "x.tsx")?;
    let tree = g.parser.borrow_mut().parse(text, None).ok_or("tree-sitter parse failed")?;
    let src = Src::new(text);
    let root = tree.root_node();
    let has_errors = !collect_syntax_errors(root).is_empty();
    let (symbols, imports, references) = read_tree("typescript", "(JSX fallback)", cfg, &src, root, &g)?;
    let exports: Vec<Value> = symbols.iter().filter(|s| s.get("exported").is_some() && s.get("parent").is_none()).map(|s| s["name"].clone()).collect();
    Ok(json!({
        "symbols": symbols, "imports": imports, "exports": exports, "references": references,
        "analyzerVersion": format!("{}:q{}.{}", manifest_version("typescript"), cfg.query_version, cfg.import_query_version),
        "hasErrors": has_errors,
    }))
}

/// `jsxFallbackVersionTag` (the runtime is always present: no `:none`).
pub fn jsx_fallback_version_tag() -> String {
    let cfg = cfg_of("typescript").unwrap();
    format!("{}:q{}.{}", manifest_version("typescript"), cfg.query_version, cfg.import_query_version)
}

/// `LANGUAGES` as plain data (id -> { id, exts, tsxExts, queryVersion, importQueryVersion }).
pub fn languages_json() -> Value {
    let mut o = serde_json::Map::new();
    for c in &LANGUAGES {
        o.insert(c.id.into(), json!({
            "id": c.id, "exts": c.exts, "tsxExts": c.tsx_exts,
            "queryVersion": c.query_version, "importQueryVersion": c.import_query_version,
        }));
    }
    Value::Object(o)
}

fn is_secret(path: &str) -> bool {
    let p = path.replace('\\', "/");
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        [
            r"(?i)(^|/)\.env($|\.)",
            r"(?i)(^|/)\.(npmrc|netrc|pgpass|htpasswd)$",
            r"(?i)(^|/)(id_rsa|id_dsa|id_ecdsa|id_ed25519)(\.pub)?$",
            r"(?i)(^|/)(credentials|secrets?)(\.[\w-]+)?\.(json|ya?ml|ini|txt)$",
            r"(?i)\.(pem|key|p12|pfx|keystore|jks|license)$",
        ]
        .iter()
        .map(|r| Regex::new(r).unwrap())
        .collect()
    })
    .iter()
    .any(|r| r.is_match(&p))
}

/// parse.js#extract for a path whose language is handled by tree-sitter (any other path: Err).
pub fn extract(path: &str, src: Option<&str>) -> Result<Value, String> {
    let id = lang_id_for_path(path).ok_or_else(|| format!("not a tree-sitter path: {path}"))?;
    let lang = id;
    let Some(text) = src else {
        return Ok(json!({
            "path": path, "lang": lang, "lines": 0, "symbols": [], "imports": [], "exports": [],
            "parsed": false, "indexed": false,
            "reason": if is_secret(path) { "may hold credentials — hashed, never read" } else { "binary or oversized — hashed, not read" },
        }));
    };
    let lines = text.split('\n').count();
    let version = current_version_for(path);
    match extract_for(id, path, text) {
        Ok(Value::Object(mut o)) => {
            o.insert("path".into(), json!(path));
            o.insert("lang".into(), json!(lang));
            o.insert("lines".into(), json!(lines));
            o.insert("analyzerVersion".into(), json!(version));
            o.insert("parsed".into(), json!(true));
            o.insert("indexed".into(), json!(true));
            Ok(Value::Object(o))
        }
        Ok(_) => Err("unreachable".into()),
        Err(e) => Ok(json!({
            "path": path, "lang": lang, "lines": lines, "symbols": [], "imports": [], "exports": [],
            "parsed": false, "indexed": true, "analyzerVersion": version,
            "reason": trunc_u16(&e, 160),
        })),
    }
}

/// The tree-sitter branch of validate.js#validateSource (no palette: the convention-color check lives elsewhere).
pub fn validate_source(rel: &str, text: &str) -> Result<Value, String> {
    if lang_id_for_path(rel).is_none() {
        return Err(format!("not a tree-sitter path: {rel}"));
    }
    let found = syntax_diagnostics(rel, text);
    let full = len_u16(text);
    Ok(json!({
        "validators": [{
            "validator": "treesitter-syntax",
            "status": if found.is_empty() { "passed" } else { "failed" },
            "covers": [{"start": 0, "end": full}],
        }],
        "diagnostics": found,
        "coverage": "structural",
    }))
}

pub fn dispatch(name: &str, args: &[Value]) -> Result<Value, String> {
    match name {
        "extract" => {
            let path = args.first().and_then(|v| v.as_str()).ok_or("path")?;
            let src = args.get(1).and_then(|v| v.as_str());
            extract(path, src)
        }
        "validateSource" => {
            let a = args.first().ok_or("arg")?;
            let rel = a["rel"].as_str().ok_or("rel")?;
            let text = a["text"].as_str().ok_or("text")?;
            if a["palette"].as_array().map_or(false, |p| !p.is_empty()) {
                return Err("palette (convention-color) not handled in this crate".into());
            }
            validate_source(rel, text)
        }
        _ => Err(format!("unknown fn {name}")),
    }
}

#[cfg(test)]
mod nesting_tests {
    use super::innermost_containing;

    /// The search innermost_containing replaced: every pair.
    fn by_pairs(spans: &[(usize, usize)], len: &dyn Fn(usize) -> usize) -> Vec<Option<usize>> {
        (0..spans.len())
            .map(|i| {
                let mut parent: Option<usize> = None;
                for j in 0..spans.len() {
                    if j != i && spans[j].0 <= spans[i].0 && spans[j].1 >= spans[i].1 && parent.is_none_or(|p| len(j) < len(p)) {
                        parent = Some(j);
                    }
                }
                parent
            })
            .collect()
    }

    #[test]
    fn same_as_every_pair() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n) as usize
        };
        for round in 0..3000 {
            let n = 1 + rnd(40);
            let width = 2 + rnd(if round % 2 == 0 { 8 } else { 200 }) as u64;
            let mut spans: Vec<(usize, usize)> = (0..n)
                .map(|_| {
                    let a = rnd(width);
                    (a, a + rnd(width))
                })
                .collect();
            spans.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
            // lengths as the UTF-16 measure gives them: monotone in the span, with equal lengths for different spans
            let squash = |x: usize| x / 2;
            let len = |i: usize| squash(spans[i].1) - squash(spans[i].0);
            assert_eq!(innermost_containing(&spans, &len), by_pairs(&spans, &len), "{spans:?}");
        }
    }
}
