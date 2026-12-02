//! Pure half of grep and glob (lib/grep.js). Columns are UTF-16 based, as in JS.
use fancy_regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::LazyLock;

static UPPER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Lu}").unwrap());
static WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{N}_]+").unwrap());

// ── JS regex source → fancy-regex ───────────────────────────────────────

fn hex(chars: &[char], i: usize, n: usize) -> Option<u32> {
    if i + n > chars.len() {
        return None;
    }
    let s: String = chars[i..i + n].iter().collect();
    if s.chars().all(|c| c.is_ascii_hexdigit()) {
        u32::from_str_radix(&s, 16).ok()
    } else {
        None
    }
}

fn is_quant(chars: &[char], i: usize) -> bool {
    // {n}, {n,}, {n,m} starting at chars[i]=='{'
    let mut j = i + 1;
    let d0 = j;
    while j < chars.len() && chars[j].is_ascii_digit() {
        j += 1;
    }
    if j == d0 {
        return false;
    }
    if j < chars.len() && chars[j] == ',' {
        j += 1;
        while j < chars.len() && chars[j].is_ascii_digit() {
            j += 1;
        }
    }
    j < chars.len() && chars[j] == '}'
}

/// Translate JS RegExp syntax to something fancy-regex accepts, where it is cheap.
/// `ascii_wb`: emit `\b`/`\B` as regex-syntax's ASCII word boundary `(?-u:\b)` (only the `regex`
/// crate takes that; fancy-regex rejects `(?-u`), instead of a lookaround alternation.
fn translate(src: &str, ignore_case: bool) -> String {
    translate_with(src, ignore_case, false)
}

fn translate_with(src: &str, ignore_case: bool, ascii_wb: bool) -> String {
    let c: Vec<char> = src.chars().collect();
    let mut out = String::new();
    if ignore_case {
        out.push_str("(?i)");
    }
    let mut i = 0;
    let mut in_class = false;
    while i < c.len() {
        let ch = c[i];
        if ch == '\\' && i + 1 < c.len() {
            let e = c[i + 1];
            i += 2;
            match e {
                'd' => out.push_str(if in_class { "0-9" } else { "[0-9]" }),
                'w' => out.push_str(if in_class { "0-9A-Za-z_" } else { "[0-9A-Za-z_]" }),
                'D' if !in_class => out.push_str("[^0-9]"),
                'W' if !in_class => out.push_str("[^0-9A-Za-z_]"),
                'b' if in_class => out.push_str("\\x08"),
                'b' if ascii_wb => out.push_str("(?-u:\\b)"),
                'B' if ascii_wb && !in_class => out.push_str("(?-u:\\B)"),
                'b' => out.push_str("(?:(?<=[0-9A-Za-z_])(?![0-9A-Za-z_])|(?<![0-9A-Za-z_])(?=[0-9A-Za-z_]))"),
                'B' if !in_class => out.push_str("(?:(?<=[0-9A-Za-z_])(?=[0-9A-Za-z_])|(?<![0-9A-Za-z_])(?![0-9A-Za-z_]))"),
                'u' => {
                    if i < c.len() && c[i] == '{' {
                        if let Some(end) = c[i..].iter().position(|&x| x == '}') {
                            let h: String = c[i + 1..i + end].iter().collect();
                            out.push_str(&format!("\\x{{{h}}}"));
                            i += end + 1;
                            continue;
                        }
                    }
                    if let Some(mut v) = hex(&c, i, 4) {
                        i += 4;
                        if (0xD800..0xDC00).contains(&v) && i + 1 < c.len() && c[i] == '\\' && c[i + 1] == 'u' {
                            if let Some(lo) = hex(&c, i + 2, 4) {
                                if (0xDC00..0xE000).contains(&lo) {
                                    v = 0x10000 + ((v - 0xD800) << 10) + (lo - 0xDC00);
                                    i += 6;
                                }
                            }
                        }
                        if char::from_u32(v).is_some() {
                            out.push_str(&format!("\\x{{{v:X}}}"));
                        } else {
                            out.push_str("\\x{FFFD}");
                        }
                    } else {
                        out.push('u');
                    }
                }
                'c' if i < c.len() && c[i].is_ascii_alphabetic() => {
                    out.push_str(&format!("\\x{{{:X}}}", (c[i] as u32) % 32));
                    i += 1;
                }
                '0' if !(i < c.len() && c[i].is_ascii_digit()) => out.push_str("\\x00"),
                'p' | 'P' if i < c.len() && c[i] == '{' && c[i..].contains(&'}') => {
                    let end = c[i..].iter().position(|&x| x == '}').unwrap();
                    out.push('\\');
                    out.push(e);
                    out.extend(&c[i..=i + end]);
                    i += end + 1;
                }
                'n' | 'r' | 't' | 'f' | 'v' | 'x' | 'p' | 'P' | 's' | 'S' | 'D' | 'W' | 'B' | 'k' => {
                    out.push('\\');
                    out.push(e);
                }
                '1'..='9' if !in_class => {
                    out.push('\\');
                    out.push(e);
                }
                _ if e.is_ascii_alphanumeric() => out.push(e),
                _ => {
                    out.push('\\');
                    out.push(e);
                }
            }
            continue;
        }
        if in_class {
            match ch {
                ']' => {
                    in_class = false;
                    out.push(']');
                }
                '[' => out.push_str("\\["),
                '&' => out.push_str("\\&"),
                '~' => out.push_str("\\~"),
                '-' if i + 1 < c.len() && c[i + 1] == '-' => out.push_str("\\-"),
                _ => out.push(ch),
            }
            i += 1;
            continue;
        }
        match ch {
            '[' => {
                if c.get(i + 1) == Some(&'^') && c.get(i + 2) == Some(&']') {
                    out.push_str("[\\s\\S]");
                    i += 3;
                } else if c.get(i + 1) == Some(&']') {
                    out.push_str("(?!)");
                    i += 2;
                } else {
                    in_class = true;
                    out.push('[');
                    i += 1;
                    if c.get(i) == Some(&'^') {
                        out.push('^');
                        i += 1;
                    }
                    // a leading ']' can't occur here (handled above)
                }
            }
            '.' => {
                out.push_str("[^\\n\\r\\u{2028}\\u{2029}]".replace("\\u{", "\\x{").as_str());
                i += 1;
            }
            '{' if !is_quant(&c, i) => {
                out.push_str("\\{");
                i += 1;
            }
            '}' => {
                // a closing brace of a quantifier was consumed with its '{'? no: copy through
                out.push('}');
                i += 1;
            }
            _ => {
                out.push(ch);
                i += 1;
            }
        }
    }
    out
}

/// V8's structural errors, found before translation: balance of groups/classes and dangling quantifiers.
fn precheck(src: &str) -> Option<&'static str> {
    let c: Vec<char> = src.chars().collect();
    let (mut depth, mut in_class, mut atom, mut lazy_ok) = (0usize, false, false, false);
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch == '\\' {
            let e = c.get(i + 1).copied();
            i += 2;
            if !in_class {
                atom = !matches!(e, Some('b') | Some('B'));
                lazy_ok = false;
            }
            continue;
        }
        if in_class {
            if ch == ']' {
                in_class = false;
                atom = true;
            }
            i += 1;
            continue;
        }
        let quant = match ch {
            '*' | '+' => true,
            '?' if lazy_ok => {
                lazy_ok = false;
                i += 1;
                continue;
            }
            '?' => true,
            '{' => is_quant(&c, i),
            _ => false,
        };
        if quant {
            if !atom {
                return Some("Nothing to repeat");
            }
            atom = false;
            lazy_ok = true;
            if ch == '{' {
                while c[i] != '}' {
                    i += 1;
                }
            }
            i += 1;
            continue;
        }
        lazy_ok = false;
        match ch {
            '[' => in_class = true,
            '(' => {
                depth += 1;
                atom = false;
                i += 1;
                if c.get(i) == Some(&'?') {
                    i += 1;
                    match (c.get(i), c.get(i + 1)) {
                        (Some('<'), Some('=')) | (Some('<'), Some('!')) => i += 2,
                        (Some('<'), _) => {
                            while i < c.len() && c[i] != '>' {
                                i += 1;
                            }
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
                continue;
            }
            ')' => {
                if depth == 0 {
                    return Some("Unmatched ')'");
                }
                depth -= 1;
                atom = true;
            }
            '|' => atom = false,
            '^' | '$' => atom = false,
            _ => atom = true,
        }
        i += 1;
    }
    if in_class {
        Some("Unterminated character class")
    } else if depth > 0 {
        Some("Unterminated group")
    } else {
        None
    }
}

fn reason(msg: &str) -> String {
    let m = msg.to_lowercase();
    if m.contains("unclosed group") || m.contains("unclosed parenthesis") || m.contains("opening parenthesis") {
        "Unterminated group".into()
    } else if m.contains("unclosed character class") || m.contains("unclosed class") {
        "Unterminated character class".into()
    } else if m.contains("unopened group") || m.contains("unmatched closing") || m.contains("unopened parenthesis") {
        "Unmatched ')'".into()
    } else if m.contains("repetition") || m.contains("target of repeat") || m.contains("nothing to repeat") {
        "Nothing to repeat".into()
    } else {
        msg.to_string()
    }
}

/// A compiled JS regex. `slow` is the reference (fancy-regex over `translate`): it decides
/// errors and is the semantics. `fast` is the same pattern on the `regex` crate (`\b` as
/// `(?-u:\b)`), present only when that crate accepts it — i.e. no lookaround/backref.
pub struct JsRe {
    slow: Regex,
    fast: Option<regex::Regex>,
    /// `fast` over a whole text, `^`/`$` at line ends (`(?mR)`), never matching a '\n' (`no_newline`): finds the
    /// lines that may match without a call per line. None = not usable for this pattern (see `whole_text`). Compiled
    /// on first use.
    whole: std::sync::OnceLock<Option<regex_automata::meta::Regex>>,
    /// the source of `fast` (for `whole`), and whether the pattern names inline flags
    fast_src: String,
    /// ignore-case with \b/\B: under (?i) the old `[0-9A-Za-z_]` lookaround class also matches
    /// U+017F ſ and U+212A K (simple case folding), which `(?-u:\b)` does not — lines containing
    /// either go to `slow`.
    fold_hazard: bool,
}

/// The source `whole` is compiled from, or "" when the pattern names inline flags (a `(?-m)` of its own could
/// undo the line mode).
fn whole_src(src: &str, fast_src: &str) -> String {
    if src.contains("(?") {
        String::new()
    } else {
        format!("(?mR){fast_src}")
    }
}

/// `hir` with every '\n' it could consume taken out (classes lose it, a literal holding one never matches). A line
/// never holds a '\n', so what matches within one line is unchanged; and a match can no longer run across lines,
/// which keeps a whole-text search linear (a pattern such as `[^;]+$` would otherwise match from the search start
/// to far down the text, and the next search, a line later, again: quadratic).
fn no_newline(hir: regex_syntax::hir::Hir) -> regex_syntax::hir::Hir {
    use regex_syntax::hir::{Class, ClassBytes, ClassBytesRange, ClassUnicode, ClassUnicodeRange, Hir, HirKind};
    match hir.into_kind() {
        HirKind::Literal(l) if l.0.contains(&b'\n') => Hir::fail(),
        HirKind::Literal(l) => Hir::literal(l.0),
        HirKind::Class(Class::Unicode(mut c)) => {
            c.difference(&ClassUnicode::new([ClassUnicodeRange::new('\n', '\n')]));
            Hir::class(Class::Unicode(c))
        }
        HirKind::Class(Class::Bytes(mut c)) => {
            c.difference(&ClassBytes::new([ClassBytesRange::new(b'\n', b'\n')]));
            Hir::class(Class::Bytes(c))
        }
        HirKind::Repetition(mut r) => {
            r.sub = Box::new(no_newline(*r.sub));
            Hir::repetition(r)
        }
        HirKind::Capture(mut c) => {
            c.sub = Box::new(no_newline(*c.sub));
            Hir::capture(c)
        }
        HirKind::Concat(v) => Hir::concat(v.into_iter().map(no_newline).collect()),
        HirKind::Alternation(v) => Hir::alternation(v.into_iter().map(no_newline).collect()),
        HirKind::Empty => Hir::empty(),
        HirKind::Look(l) => Hir::look(l),
    }
}

fn compile_whole(src: &str) -> Option<regex_automata::meta::Regex> {
    let hir = regex_syntax::ParserBuilder::new().build().parse(src).ok()?;
    regex_automata::meta::Regex::builder().build_from_hir(&no_newline(hir)).ok()
}

impl JsRe {
    /// The whole-text form of `fast` for `text`, where it finds every line `fast` matches on its own: not when `fast`
    /// is missing, not for a text holding a line that goes to `slow` (the fold hazard).
    fn whole_text(&self, text: &str) -> Option<&regex_automata::meta::Regex> {
        if self.fast.is_none() || self.fast_src.is_empty() || (self.fold_hazard && self.pick_fast(text).is_none()) {
            return None;
        }
        self.whole.get_or_init(|| compile_whole(&self.fast_src)).as_ref()
    }

    #[inline]
    fn pick_fast(&self, s: &str) -> Option<&regex::Regex> {
        let f = self.fast.as_ref()?;
        // ſ = C5 BF, K = E2 84 AA: a byte prefilter before the char scan
        if self.fold_hazard && memchr::memchr2(0xC5, 0xE2, s.as_bytes()).is_some() && s.contains(['\u{17F}', '\u{212A}']) {
            return None;
        }
        Some(f)
    }
    pub fn is_match(&self, s: &str) -> bool {
        match self.pick_fast(s) {
            Some(f) => f.is_match(s),
            None => self.slow.is_match(s).unwrap_or(false),
        }
    }
    /// (start, end) byte offsets of the first match.
    pub fn find(&self, s: &str) -> Option<(usize, usize)> {
        match self.pick_fast(s) {
            Some(f) => f.find(s).map(|m| (m.start(), m.end())),
            None => self.slow.find(s).ok().flatten().map(|m| (m.start(), m.end())),
        }
    }
    pub fn find_all(&self, s: &str) -> Vec<(usize, usize)> {
        match self.pick_fast(s) {
            Some(f) => f.find_iter(s).map(|m| (m.start(), m.end())).collect(),
            None => self.slow.find_iter(s).flatten().map(|m| (m.start(), m.end())).collect(),
        }
    }
    #[cfg(test)]
    fn is_fast(&self) -> bool {
        self.fast.is_some()
    }
    #[cfg(test)]
    fn slow_only(&self) -> &Regex {
        &self.slow
    }
}

fn compile_js(src: &str, ignore_case: bool) -> Result<JsRe, String> {
    if let Some(m) = precheck(src) {
        return Err(m.into());
    }
    let slow = Regex::new(&translate(src, ignore_case)).map_err(|e| reason(&e.to_string()))?;
    // supersets: "has \b/\B outside a class", and "folds" = the flag or any inline `(?` group
    // naming flags with i (`(?i)`, `(?i:`, `(?-i)`…); a false positive only costs a scan
    let folds = regex_folds(src, ignore_case);
    let fast_src = translate_with(src, ignore_case, true);
    let fast = regex::Regex::new(&fast_src).ok();
    Ok(JsRe { slow, fast, fold_hazard: folds && (src.contains("\\b") || src.contains("\\B")), whole: Default::default(), fast_src: whole_src(src, &fast_src) })
}

/// The JS regex `src` matches case-insensitively somewhere (Unicode simple case folding: `s` ~ U+017F,
/// `k` ~ U+212A): the flag, or an inline `(?` flag group naming i (a superset: `(?-i)` counts too).
pub fn regex_folds(src: &str, ignore_case: bool) -> bool {
    ignore_case || has_inline_i(src)
}

fn has_inline_i(src: &str) -> bool {
    let b = src.as_bytes();
    (0..b.len().saturating_sub(1)).any(|k| {
        b[k] == b'(' && b[k + 1] == b'?' && {
            let flags = b[k + 2..].iter().take_while(|c| c.is_ascii_alphabetic() || **c == b'-');
            flags.clone().any(|c| *c == b'i')
        }
    })
}

// ── globs ───────────────────────────────────────────────────────────────

fn escape_re(c: char) -> String {
    if "\\^$.|?*+()[]{}/-".contains(c) {
        format!("\\{c}")
    } else {
        c.to_string()
    }
}

fn glob_body(glob: &[char]) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < glob.len() {
        let c = glob[i];
        if c == '*' {
            if glob.get(i + 1) == Some(&'*') {
                let at_start = i == 0 || glob[i - 1] == '/';
                let next = glob.get(i + 2).copied();
                i += 1;
                if at_start && next == Some('/') {
                    out.push_str("(?:[^/]*/)*");
                    i += 1;
                } else if at_start && next.is_none() {
                    out.push_str(".*");
                } else {
                    out.push_str("[^/]*");
                }
            } else {
                out.push_str("[^/]*");
            }
        } else if c == '?' {
            out.push_str("[^/]");
        } else if c == '[' {
            let end = if i + 2 <= glob.len() { glob[i + 2..].iter().position(|&x| x == ']').map(|p| p + i + 2) } else { None };
            match end {
                None => out.push_str("\\["),
                Some(end) => {
                    let mut cls: String = glob[i + 1..end].iter().collect();
                    if cls.starts_with('!') {
                        cls = format!("^{}", &cls[1..]);
                    }
                    out.push('[');
                    out.push_str(&cls.replace('\\', "\\\\"));
                    out.push(']');
                    i = end;
                }
            }
        } else if c == '{' {
            depth += 1;
            out.push_str("(?:");
        } else if c == '}' && depth > 0 {
            depth -= 1;
            out.push(')');
        } else if c == ',' && depth > 0 {
            out.push('|');
        } else if c == '\\' && i + 1 < glob.len() {
            i += 1;
            out.push_str(&escape_re(glob[i]));
        } else {
            out.push_str(&escape_re(c));
        }
        i += 1;
    }
    while depth > 0 {
        depth -= 1;
        out.push(')');
    }
    out
}

/// RegExp.prototype.source escaping: a '/' outside a class becomes '\/'.
fn js_source(s: &str) -> String {
    let mut out = String::new();
    let mut in_class = false;
    let mut esc = false;
    for c in s.chars() {
        if esc {
            esc = false;
            out.push(c);
            continue;
        }
        match c {
            '\\' => {
                esc = true;
                out.push(c);
            }
            '[' => {
                in_class = true;
                out.push(c);
            }
            ']' => {
                in_class = false;
                out.push(c);
            }
            '/' if !in_class => out.push_str("\\/"),
            _ => out.push(c),
        }
    }
    out
}

/// The regex SOURCE (JS spelling) of a glob.
pub fn glob_to_regexp_source(glob: &str) -> String {
    let mut g = glob.trim().replace('\\', "/");
    if let Some(r) = g.strip_prefix("./") {
        g = r.to_string();
    }
    g = g.trim_start_matches('/').to_string();
    let trailing_dir = g.ends_with('/');
    g = g.trim_end_matches('/').to_string();
    if g.is_empty() {
        return "^.*$".into();
    }
    let anchored = g.contains('/');
    let head = if anchored { "^" } else { "^(?:.*/)?" };
    let chars: Vec<char> = g.chars().collect();
    js_source(&format!("{head}{}{}$", glob_body(&chars), if trailing_dir { "(?=/)" } else { "" }))
}

pub struct GlobRe {
    pub source: String,
    re: JsRe,
}

impl GlobRe {
    pub fn is_match(&self, s: &str) -> bool {
        self.re.is_match(s)
    }
}

pub fn glob_to_regexp(glob: &str) -> Result<GlobRe, String> {
    let source = glob_to_regexp_source(glob);
    let re = compile_js(&source, false).map_err(|e| format!("Invalid regular expression: /{source}/: {e}"))?;
    Ok(GlobRe { source, re })
}

fn prefixes_of(rel: &str) -> Vec<&str> {
    let mut out = vec![];
    for (i, b) in rel.bytes().enumerate() {
        if b == b'/' {
            out.push(&rel[..i]);
        }
    }
    out.push(rel);
    out
}

pub struct PathMatcher {
    roots: Vec<String>,
    any_root: bool,
    inc: Vec<GlobRe>,
    exc: Vec<GlobRe>,
}

impl PathMatcher {
    fn hits(re: &GlobRe, rel: &str) -> bool {
        prefixes_of(rel).iter().any(|p| re.is_match(p))
    }
    pub fn matches(&self, rel: &str) -> bool {
        if !self.roots.is_empty()
            && !self.any_root
            && !self.roots.iter().any(|r| rel == r || (rel.starts_with(r.as_str()) && rel[r.len()..].starts_with('/')))
        {
            return false;
        }
        if !self.inc.is_empty() && !self.inc.iter().any(|re| Self::hits(re, rel)) {
            return false;
        }
        if self.exc.iter().any(|re| Self::hits(re, rel)) {
            return false;
        }
        true
    }
}

/// None when nothing filters.
pub fn path_matcher(glob: &[String], paths: &[String]) -> Result<Option<PathMatcher>, String> {
    let mut inc = vec![];
    let mut exc = vec![];
    for raw in glob {
        let g = raw.trim();
        if g.is_empty() {
            continue;
        }
        if let Some(rest) = g.strip_prefix('!') {
            exc.push(glob_to_regexp(rest.trim_end_matches('/'))?);
        } else {
            inc.push(glob_to_regexp(g.trim_end_matches('/'))?);
        }
    }
    let mut roots: Vec<String> = vec![];
    for p in paths {
        let mut s = p.replace('\\', "/");
        if s == "." {
            s.clear();
        } else if let Some(r) = s.strip_prefix("./") {
            s = r.to_string();
        }
        let s = s.trim_start_matches('/').trim_end_matches('/').to_string();
        if !roots.contains(&s) {
            roots.push(s);
        }
    }
    let any_root = roots.iter().any(|r| r.is_empty());
    if inc.is_empty() && exc.is_empty() && (roots.is_empty() || any_root) {
        return Ok(None);
    }
    Ok(Some(PathMatcher { roots, any_root, inc, exc }))
}

// ── the line matcher ────────────────────────────────────────────────────

fn has_meta(p: &str) -> bool {
    p.chars().any(|c| "\\^$.|?*+()[]{}".contains(c))
}

fn escape_literal(s: &str) -> String {
    s.chars().map(escape_re).collect()
}

pub enum CaseMode {
    Sensitive(bool),
    Smart,
}

fn resolve_case(pattern: &str, cs: &CaseMode) -> bool {
    match cs {
        CaseMode::Smart => UPPER_RE.is_match(pattern).unwrap_or(false),
        CaseMode::Sensitive(b) => *b,
    }
}

pub struct Matcher {
    pub literal: Option<String>,
    pub ignore_case: bool,
    pub regex: bool,
    pub source: String,
    re: JsRe,
}

fn utf16_col(s: &str, byte: usize) -> usize {
    s[..byte].encode_utf16().count()
}

fn find_ascii_ci(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()].eq_ignore_ascii_case(needle))
}

/// Err carries the GREP_BAD_PATTERN message.
pub fn compile_matcher(pattern: &str, regex: bool, cs: &CaseMode) -> Result<Matcher, String> {
    if pattern.is_empty() {
        return Err("an empty pattern matches every line — give the text to look for".into());
    }
    if pattern.contains('\n') {
        return Err("a pattern matches within ONE line — search for one line of it".into());
    }
    let ignore_case = !resolve_case(pattern, cs);
    let literal = if !regex || !has_meta(pattern) { Some(pattern.to_string()) } else { None };
    build(literal, ignore_case, pattern)
}

/// Rebuild a matcher from its public fields (what a caller passes around).
pub fn matcher_from_parts(literal: Option<String>, ignore_case: bool, source: &str) -> Result<Matcher, String> {
    build(literal, ignore_case, source)
}

fn build(literal: Option<String>, ignore_case: bool, p: &str) -> Result<Matcher, String> {
    let re = match &literal {
        Some(l) => {
            let src = format!("{}{}", if ignore_case { "(?i)" } else { "" }, escape_literal(l));
            let slow = Regex::new(&src).map_err(|e| e.to_string())?;
            JsRe { slow, fast: regex::Regex::new(&src).ok(), fold_hazard: false, whole: Default::default(), fast_src: whole_src(l, &src) }
        }
        None => compile_js(p, ignore_case).map_err(|e| {
            format!("invalid regular expression: Invalid regular expression: /{p}/{}: {e}", if ignore_case { "i" } else { "" })
        })?,
    };
    Ok(Matcher { regex: literal.is_none(), literal, ignore_case, source: p.to_string(), re })
}

impl Matcher {
    /// Column (0-based, UTF-16) of the first match, or -1.
    pub fn test(&self, line: &str) -> i64 {
        if let Some(l) = &self.literal {
            if !self.ignore_case {
                return line.find(l.as_str()).map_or(-1, |b| utf16_col(line, b) as i64);
            }
            if l.is_ascii() {
                return find_ascii_ci(line.as_bytes(), l.as_bytes()).map_or(-1, |b| utf16_col(line, b) as i64);
            }
        }
        match self.re.find(line) {
            Some((b, _)) => utf16_col(line, b) as i64,
            None => -1,
        }
    }

    /// Every non-empty matched string of a line, left to right (rg -o).
    pub fn all(&self, line: &str) -> Vec<String> {
        let mut out = vec![];
        for (a, b) in self.re.find_all(line) {
            if b > a {
                out.push(line[a..b].to_string());
            }
        }
        out
    }
}

const LINE_CAP: usize = 300;

/// A line as shown: a minified 20 kB line is cut to a window around the match.
pub fn clip(line: &str, col: usize) -> String {
    let u: Vec<u16> = line.encode_utf16().collect();
    if u.len() <= LINE_CAP {
        return line.to_string();
    }
    let from = (col as i64 - 80).min(u.len() as i64 - LINE_CAP as i64).max(0) as usize;
    let end = (from + LINE_CAP).min(u.len());
    format!("{}{}…", if from > 0 { "…" } else { "" }, String::from_utf16_lossy(&u[from..end]))
}

pub struct MatchOpts {
    pub before: usize,
    pub after: usize,
    pub max_per_file: usize,
    pub skip: usize,
}

impl Default for MatchOpts {
    fn default() -> Self {
        MatchOpts { before: 0, after: 0, max_per_file: usize::MAX, skip: 0 }
    }
}

pub struct Match {
    pub line: usize,
    pub col: usize,
    pub text: String,
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub n: usize,
}

fn split_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.len() > 1 && lines[lines.len() - 1].is_empty() {
        lines.pop();
    }
    lines
}

fn strip(l: &str) -> &str {
    l.strip_suffix('\r').unwrap_or(l)
}

/// Every matching line of one text, with context: (matches, count of matching lines).
/// A plain literal (case-sensitive, or ignore-case ASCII) is searched over the whole buffer with
/// memmem and only the hit lines are cut out; everything else goes line by line. Same output.
pub fn match_text(text: &str, matcher: &Matcher, o: &MatchOpts) -> (Vec<Match>, usize) {
    if let Some(r) = match_text_buffer(text, matcher, o) {
        return r;
    }
    match_text_lines(text, matcher, o)
}

/// The literal a whole-buffer search can use, and whether the haystack is ASCII-lowered first.
fn buffer_literal(matcher: &Matcher) -> Option<(&str, bool)> {
    let l = matcher.literal.as_deref()?;
    // A '\r' in the needle could meet the stripped CR of a CRLF line: leave that to the line matcher.
    if l.is_empty() || l.contains('\r') || l.contains('\n') {
        return None;
    }
    if !matcher.ignore_case {
        return Some((l, false));
    }
    if l.is_ascii() {
        return Some((l, true));
    }
    None
}

fn match_text_buffer(text: &str, matcher: &Matcher, o: &MatchOpts) -> Option<(Vec<Match>, usize)> {
    let (lit, fold) = buffer_literal(matcher)?;
    let lowered;
    let needle_owned;
    let (hay, needle): (&[u8], &[u8]) = if fold {
        // (in place on a copy: `to_ascii_lowercase` maps byte by byte through an iterator, several times slower)
        let mut l = text.as_bytes().to_vec();
        l.make_ascii_lowercase();
        lowered = l;
        needle_owned = lit.as_bytes().to_ascii_lowercase();
        (&lowered, &needle_owned)
    } else {
        (text.as_bytes(), lit.as_bytes())
    };
    let bytes = text.as_bytes();
    let finder = memchr::memmem::Finder::new(needle);
    let mut out = vec![];
    let mut count = 0usize;
    let mut pos = 0usize; // search from here (always a line start)
    let mut line_no = 0usize; // 0-based number of the line starting at `counted_to`
    let mut counted_to = 0usize;
    let mut lines: Option<Vec<&str>> = None;
    while pos < hay.len() {
        let Some(rel) = finder.find(&hay[pos..]) else { break };
        let hit = pos + rel;
        let ls = memchr::memrchr(b'\n', &bytes[..hit]).map_or(0, |i| i + 1);
        let le = memchr::memchr(b'\n', &bytes[hit..]).map_or(bytes.len(), |i| hit + i);
        line_no += memchr::memchr_iter(b'\n', &bytes[counted_to..ls]).count();
        counted_to = ls;
        pos = le + 1;
        let n = count;
        count += 1;
        if n < o.skip || out.len() >= o.max_per_file {
            continue;
        }
        let line = strip(&text[ls..le]);
        let col = utf16_col(line, hit - ls);
        let (b, a) = if o.before == 0 && o.after == 0 {
            (vec![], vec![])
        } else {
            let lines = lines.get_or_insert_with(|| split_lines(text));
            let i = line_no;
            let b = (i.saturating_sub(o.before)..i).map(|j| clip(strip(lines[j]), 0)).collect();
            let hi = (lines.len() - 1).min(i.saturating_add(o.after));
            let a = (i + 1..=hi).map(|j| clip(strip(lines[j]), 0)).collect();
            (b, a)
        };
        out.push(Match { line: line_no + 1, col: col + 1, text: clip(line, col), before: b, after: a, n });
    }
    Some((out, count))
}

/// The line-by-line matcher (any pattern). Where the pattern allows (`JsRe::whole_text`) only the lines a search of
/// the whole text points at are tested, each by the same line matcher; same output.
pub fn match_text_lines(text: &str, matcher: &Matcher, o: &MatchOpts) -> (Vec<Match>, usize) {
    let mut out = vec![];
    let mut count = 0usize;
    let mut lines: Option<Vec<&str>> = None;
    each_candidate_line(text, matcher, |i, line| {
        let col = matcher.test(line);
        if col < 0 {
            return;
        }
        let n = count;
        count += 1;
        if n < o.skip || out.len() >= o.max_per_file {
            return;
        }
        let (b, a) = if o.before == 0 && o.after == 0 {
            (vec![], vec![])
        } else {
            let lines = lines.get_or_insert_with(|| split_lines(text));
            let b = (i.saturating_sub(o.before)..i).map(|j| clip(strip(lines[j]), 0)).collect();
            let hi = (lines.len() - 1).min(i.saturating_add(o.after));
            let a = (i + 1..=hi).map(|j| clip(strip(lines[j]), 0)).collect();
            (b, a)
        };
        out.push(Match { line: i + 1, col: col as usize + 1, text: clip(line, col as usize), before: b, after: a, n });
    });
    (out, count)
}

/// Every line of `text` that may match, in order, as (0-based line number, the line without its '\r'): all of them,
/// or where the pattern allows (`JsRe::whole_text`) only those a search of the whole text points at.
fn each_candidate_line<'a>(text: &'a str, matcher: &Matcher, f: impl FnMut(usize, &'a str)) {
    match matcher.re.whole_text(text) {
        Some(whole) => whole_text_lines(text, whole, f),
        None => {
            let mut f = f;
            for (i, l) in split_lines(text).into_iter().enumerate() {
                f(i, strip(l));
            }
        }
    }
}

/// The reference for `match_text_lines`: every line tested (tests).
#[cfg(test)]
fn match_each_line(text: &str, matcher: &Matcher, o: &MatchOpts) -> (Vec<Match>, usize) {
    let lines = split_lines(text);
    let mut out = vec![];
    let mut count = 0;
    for i in 0..lines.len() {
        let line = strip(lines[i]);
        let col = matcher.test(line);
        if col < 0 {
            continue;
        }
        let n = count;
        count += 1;
        if n < o.skip || out.len() >= o.max_per_file {
            continue;
        }
        let b = (i.saturating_sub(o.before)..i).map(|j| clip(strip(lines[j]), 0)).collect();
        let hi = (lines.len() - 1).min(i.saturating_add(o.after));
        let a = (i + 1..=hi).map(|j| clip(strip(lines[j]), 0)).collect();
        out.push(Match { line: i + 1, col: col as usize + 1, text: clip(line, col as usize), before: b, after: a, n });
    }
    (out, count)
}

/// The lines a search of the whole text points at. The search (`^`/`$` at `\n`, `\r`) finds a match starting in
/// every line the line matcher matches (a line is the same text between the same kind of edges: `\n` or a `\r\n`
/// cut off, never part of the line), and maybe in lines it does not (a `^` or `$` at a lone `\r`): the caller tests
/// each line it is given, which decides. Lines before the next match start hold no match, so nothing is skipped;
/// after a line the search goes on at the next one. The search never matches a '\n' (`no_newline`), so each match
/// lies within one line and the text is scanned about once.
fn whole_text_lines<'a>(text: &'a str, whole: &regex_automata::meta::Regex, mut f: impl FnMut(usize, &'a str)) {
    let bytes = text.as_bytes();
    let mut pos = 0usize; // always a line start
    let mut line_no = 0usize; // of the line starting at `counted_to`
    let mut counted_to = 0usize;
    while pos <= bytes.len() {
        let Some(m) = whole.find(regex_automata::Input::new(text).range(pos..)) else { break };
        let s = m.start();
        if s == bytes.len() && bytes.last() == Some(&b'\n') {
            break; // split_lines drops the empty piece after a final '\n'
        }
        let ls = memchr::memrchr(b'\n', &bytes[pos..s]).map_or(pos, |i| pos + i + 1);
        let le = memchr::memchr(b'\n', &bytes[s..]).map_or(bytes.len(), |i| s + i);
        line_no += memchr::memchr_iter(b'\n', &bytes[counted_to..ls]).count();
        counted_to = ls;
        pos = le + 1;
        f(line_no, strip(&text[ls..le]));
    }
}

#[derive(Clone, Debug, Default)]
pub struct Tally {
    pub count: usize,
    pub lines: usize,
    pub files: usize,
    pub first: Option<String>,
    pub last_file: Option<String>,
}

/// rg -o | sort | uniq -c over one text; returns the number of matching lines.
pub fn tally_text(text: &str, matcher: &Matcher, tally: &mut Vec<(String, Tally)>, file: Option<&str>) -> usize {
    let mut index: HashMap<String, usize> = tally.iter().enumerate().map(|(i, (k, _))| (k.clone(), i)).collect();
    let mut count = 0;
    each_candidate_line(text, matcher, |_, raw| {
        if matcher.test(raw) < 0 {
            return;
        }
        let found = matcher.all(raw);
        if found.is_empty() {
            return;
        }
        count += 1;
        let mut seen: Vec<&str> = vec![];
        for m in &found {
            let idx = *index.entry(m.clone()).or_insert_with(|| {
                tally.push((m.clone(), Tally { first: file.map(str::to_string), ..Default::default() }));
                tally.len() - 1
            });
            let t = &mut tally[idx].1;
            t.count += 1;
            if !seen.contains(&m.as_str()) {
                seen.push(m);
                t.lines += 1;
            }
            if t.last_file.as_deref() != file {
                t.last_file = file.map(str::to_string);
                t.files += 1;
            }
        }
    });
    count
}

/// The reference for `tally_text`: every line tested (tests).
#[cfg(test)]
fn tally_each_line(text: &str, matcher: &Matcher, tally: &mut Vec<(String, Tally)>, file: Option<&str>) -> usize {
    let mut index: HashMap<String, usize> = tally.iter().enumerate().map(|(i, (k, _))| (k.clone(), i)).collect();
    let mut count = 0;
    for raw in split_lines(text) {
        let raw = strip(raw);
        if matcher.test(raw) < 0 {
            continue;
        }
        let found = matcher.all(raw);
        if found.is_empty() {
            continue;
        }
        count += 1;
        let mut seen: Vec<&str> = vec![];
        for m in &found {
            let idx = *index.entry(m.clone()).or_insert_with(|| {
                tally.push((m.clone(), Tally { first: file.map(str::to_string), ..Default::default() }));
                tally.len() - 1
            });
            let t = &mut tally[idx].1;
            t.count += 1;
            if !seen.contains(&m.as_str()) {
                seen.push(m);
                t.lines += 1;
            }
            if t.last_file.as_deref() != file {
                t.last_file = file.map(str::to_string);
                t.files += 1;
            }
        }
    }
    count
}

// ── index pre-filter rules ──────────────────────────────────────────────

/// Terms every file containing `literal` must have (the index pre-filter).
pub fn index_terms(literal: &str, stopwords: &[String], min_len: usize, max_len: usize) -> Vec<String> {
    if literal.is_empty() {
        return vec![];
    }
    let stop: Vec<String> = stopwords.iter().map(|s| s.to_lowercase()).collect();
    let mut out: Vec<String> = vec![];
    for m in WORD_RE.find_iter(literal).flatten() {
        let run = m.as_str();
        let left_bounded = m.start() > 0;
        let right_bounded = m.end() < literal.len();
        if !left_bounded || !run.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }
        let lower = run.to_lowercase();
        let t: String = lower.chars().take(max_len).collect();
        if t.len() < min_len || stop.contains(&t) {
            continue;
        }
        if !right_bounded && stop.iter().any(|s| *s != t && s.starts_with(&t)) {
            continue;
        }
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { js_string(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
        other => other.to_string(),
    }
}

/// A list argument: an array, or one string with commas (split outside braces). None when empty.
pub fn split_list(v: &Value) -> Option<Vec<String>> {
    let items: Vec<String> = match v {
        Value::Null => return None,
        Value::String(s) if s.is_empty() => return None,
        Value::Bool(true) => return None,
        Value::Array(a) => a.iter().map(js_string).collect(),
        other => vec![js_string(other)],
    };
    let mut out = vec![];
    for s in items {
        let mut depth = 0;
        let mut cur = String::new();
        for c in s.chars() {
            if c == '{' {
                depth += 1;
            } else if c == '}' && depth > 0 {
                depth -= 1;
            }
            if c == ',' && depth == 0 {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.push(c);
            }
        }
        out.push(cur);
    }
    let clean: Vec<String> = out.into_iter().map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

// ── JS-name dispatch ────────────────────────────────────────────────────

fn str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a.iter().map(js_string).collect(),
        Some(o) => vec![js_string(o)],
    }
}

fn glob_list(v: Option<&Value>) -> Vec<String> {
    match v {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => vec![],
    }
}

fn path_list(v: Option<&Value>) -> Vec<String> {
    match v {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a.iter().map(|x| if x.is_null() { String::new() } else { js_string(x) }).collect(),
        Some(o) => vec![js_string(o)],
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64().map_or(true, |f| f != 0.0),
        _ => true,
    }
}

fn matcher_arg(v: &Value) -> Result<Matcher, String> {
    let literal = v.get("literal").and_then(|x| x.as_str()).map(str::to_string);
    let ic = v.get("ignoreCase").map_or(false, truthy);
    let src = v.get("source").and_then(|x| x.as_str()).unwrap_or("");
    matcher_from_parts(literal, ic, src)
}

fn num(v: Option<&Value>) -> Option<usize> {
    v.and_then(|x| x.as_f64()).map(|f| if f < 0.0 { 0 } else { f as usize })
}

pub fn dispatch(name: &str, args: &[Value]) -> Result<Value, String> {
    let name = name.strip_prefix("grep.").unwrap_or(name);
    let null = Value::Null;
    let arg = |i: usize| args.get(i).unwrap_or(&null);
    match name {
        "globToRegExp" => {
            let g = glob_to_regexp(&js_string(arg(0)))?;
            Ok(json!({ "$re": g.source, "flags": "" }))
        }
        "pathMatcher" => {
            let o = arg(0);
            let m = path_matcher(&glob_list(o.get("glob")), &path_list(o.get("paths")))?;
            Ok(if m.is_some() { json!("[function]") } else { Value::Null })
        }
        "compileMatcher" => {
            let pat = if arg(0).is_null() { String::new() } else { js_string(arg(0)) };
            let o = arg(1);
            let regex = o.get("regex").map_or(false, truthy);
            let cs = match o.get("caseSensitive") {
                Some(Value::String(s)) if s == "smart" => CaseMode::Smart,
                Some(v) => CaseMode::Sensitive(truthy(v)),
                None => CaseMode::Sensitive(false),
            };
            let m = compile_matcher(&pat, regex, &cs)?;
            Ok(json!({ "literal": m.literal, "ignoreCase": m.ignore_case, "regex": m.regex, "source": m.source }))
        }
        "matchText" => {
            let m = matcher_arg(arg(1))?;
            let o = arg(2);
            let ctx = num(o.get("context")).unwrap_or(0);
            let opts = MatchOpts {
                // JS default applies to undefined only: an explicit null means 0 lines.
                before: if o.get("before").map_or(false, Value::is_null) { 0 } else { num(o.get("before")).unwrap_or(ctx) },
                after: if o.get("after").map_or(false, Value::is_null) { 0 } else { num(o.get("after")).unwrap_or(ctx) },
                max_per_file: num(o.get("maxPerFile")).unwrap_or(usize::MAX),
                skip: num(o.get("skip")).unwrap_or(0),
            };
            let (ms, count) = match_text(&js_string(arg(0)), &m, &opts);
            let arr: Vec<Value> = ms
                .into_iter()
                .map(|x| json!({ "line": x.line, "col": x.col, "text": x.text, "before": x.before, "after": x.after, "n": x.n }))
                .collect();
            Ok(json!({ "matches": arr, "count": count }))
        }
        "tallyText" => {
            let m = matcher_arg(arg(1))?;
            let mut tally: Vec<(String, Tally)> = vec![];
            if let Some(Value::Array(entries)) = arg(2).get("$map") {
                for e in entries {
                    if let (Some(k), Some(t)) = (e.get(0).and_then(|k| k.as_str()), e.get(1)) {
                        tally.push((
                            k.to_string(),
                            Tally {
                                count: num(t.get("count")).unwrap_or(0),
                                lines: num(t.get("lines")).unwrap_or(0),
                                files: num(t.get("files")).unwrap_or(0),
                                first: t.get("first").and_then(|x| x.as_str()).map(str::to_string),
                                last_file: t.get("lastFile").and_then(|x| x.as_str()).map(str::to_string),
                            },
                        ));
                    }
                }
            }
            let file = arg(3).as_str();
            Ok(json!(tally_text(&js_string(arg(0)), &m, &mut tally, file)))
        }
        "indexTerms" => {
            let o = arg(1);
            let stop = str_list(o.get("stopwords"));
            let min = num(o.get("minLen")).unwrap_or(2);
            let max = num(o.get("maxLen")).unwrap_or(64);
            Ok(match arg(0) {
                Value::String(s) => json!(index_terms(s, &stop, min, max)),
                _ => json!([]),
            })
        }
        "splitList" => Ok(match split_list(arg(0)) {
            Some(v) => json!(v),
            None => Value::Null,
        }),
        _ => Err(format!("unknown fn {name}")),
    }
}



#[cfg(test)]
mod fast_path_tests {
    //! Differential: the `regex`-crate fast path must agree with the fancy-regex reference
    //! (the pre-existing translation) on every line, for every pattern it accepts.
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
            &xs[(self.next() % xs.len() as u64) as usize]
        }
    }

    const TOKENS: &[&str] = &[
        "\\b", "\\B", "\\b", "\\B", "\\w", "\\W", "\\d", "\\D", "\\s", "\\S", ".", "a", "Z", "k", "s", "K", "S", "_",
        "1", "é", "É", "ſ", "\u{212A}", "ß", "ä", "中", "😀", " ", "-", "\\.", "[a-z]", "[^a-z]", "[\\w]", "[\\b]", "[^\\w]",
        "[\\d_]", "[^]", "[]", "\\u00e9", "\\x41", "\\u{1F600}", "\\t", "\\r", "^", "$", "+", "*", "?", "+?", "*?",
        "{2}", "{1,3}", "(", ")", "(?:", "|", "(?=a)", "(?!\\w)", "(?<=\\d)", "(?<!_)", "\\1", "(a)", "\\p{L}",
        "\\p{Lu}", "\\P{L}", "(?i)", "(?i:", "\\<", "\\>", "\\cJ", "\\0", "I[A-Z]\\w+Service", "class \\w+Mixin", "\\$", "\\/", "{", "}",
    ];
    const LINE_PARTS: &[&str] = &[
        "a", "A", "z", "Z", "k", "K", "s", "S", "_", "0", "9", " ", "  ", "\t", "\r", "-", ".", "é", "É", "ſ", "\u{212A}",
        "ß", "ẞ", "ä", "Ä", "中", "😀", "\u{2028}", "\u{0301}", "IFooService", "class FooMixin:", "Mixin", "__init__",
        "x1_y", "$", "/", "\u{0}", "\u{8}", "İ", "ı", "Ω", "\u{2126}",
    ];

    fn reference(re: &Regex, s: &str) -> (bool, Option<(usize, usize)>, Vec<(usize, usize)>) {
        (
            re.is_match(s).unwrap_or(false),
            re.find(s).ok().flatten().map(|m| (m.start(), m.end())),
            re.find_iter(s).flatten().map(|m| (m.start(), m.end())).collect(),
        )
    }

    fn check(pat: &str, ic: bool, lines: &[String]) -> bool {
        let Ok(js) = compile_js(pat, ic) else { return false };
        for l in lines {
            let want = reference(js.slow_only(), l);
            let got = (js.is_match(l), js.find(l), js.find_all(l));
            assert_eq!(got, want, "pattern {pat:?} ic={ic} line {l:?} (fast={})", js.is_fast());
        }
        js.is_fast()
    }

    fn lines(r: &mut Rng, n: usize) -> Vec<String> {
        (0..n)
            .map(|_| {
                let k = r.next() % 9;
                (0..k).map(|_| *r.pick(LINE_PARTS)).collect::<String>()
            })
            .collect()
    }

    #[test]
    fn fuzz_fast_equals_reference() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut fast, mut total) = (0, 0);
        for _ in 0..8000 {
            let k = 1 + r.next() % 6;
            let pat: String = (0..k).map(|_| *r.pick(TOKENS)).collect();
            let ls = lines(&mut r, 24);
            for ic in [false, true] {
                if compile_js(&pat, ic).is_ok() {
                    total += 1;
                    if check(&pat, ic, &ls) {
                        fast += 1;
                    }
                }
            }
        }
        assert!(total > 4000 && fast > total / 3, "fast {fast} of {total}");
    }

    #[test]
    fn targeted_word_boundaries() {
        let ls: Vec<String> = [
            "", "a", "é", "aé", "éa", "a_é", "_", "1", "1é", "é1", "x\r", "\rx", "foo bar", "fooébar", "中a中", "a😀b",
            "K", "aK", "\u{212A}", "a\u{212A}", "\u{212A}a", "ſ", "aſ", "ſa", "s\u{17F}s", "IFooService", "IFooServiceé",
            "IFooService_", "IFooService1", "class FooMixin(", "class FooMixinX", "class FooMixin", "ä\u{0301}b",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for p in [
            "\\b", "\\B", "\\ba", "a\\b", "\\Ba", "a\\B", "\\b\\w+\\b", "\\B\\w\\B", "\\bk\\b", "\\bs\\b", "\\bK", "K\\b",
            "\\b.", ".\\b", "\\b\\W", "^\\b", "\\b$", "I[A-Z]\\w+Service\\b", "class \\w+Mixin\\b", "[\\b]", "é\\b",
            "\\bé", "\\b1", "_\\b", "\\B$", "^\\B",
        ] {
            for ic in [false, true] {
                assert!(check(p, ic, &ls), "{p} ic={ic} should take the fast path");
            }
        }
        // JS-visible semantics, pinned (JS without the u flag: \w and \b are ASCII-only).
        let m = compile_js("\\bfoo\\b", false).unwrap();
        assert_eq!(m.find("éfooé"), Some((2, 5)));
        assert_eq!(m.find("_foo"), None);
        assert_eq!(m.find("1foo"), None);
        let m = compile_js("\\Bfoo", false).unwrap();
        assert_eq!(m.find("éfoo"), None);
        // the fold hazard: (?i) [0-9A-Za-z_] matches U+212A, so the reference sees no boundary in
        // "a\u{212A}"; the fast engine alone would — such lines go to the reference.
        let m = compile_js("a\\b", true).unwrap();
        assert_eq!(m.find("a\u{212A}"), None);
        // the same via inline flags (reviewer repros)
        assert_eq!(compile_js("(?i)\\b", false).unwrap().find(">ſ\u{feff}ß_").map(|m| m.0), Some(1));
        assert_eq!(compile_js("(?i:a\\b)", false).unwrap().find("a\u{212A}"), None);
        assert_eq!(regex::Regex::new(&translate_with("a\\b", true, true)).unwrap().find("a\u{212A}").map(|m| m.start()), Some(0));
    }

    type Flat = (Vec<(usize, usize, String, Vec<String>, Vec<String>, usize)>, usize);
    fn flat(r: (Vec<Match>, usize)) -> Flat {
        (r.0.into_iter().map(|m| (m.line, m.col, m.text, m.before, m.after, m.n)).collect(), r.1)
    }

    /// The whole-text search finds exactly the lines the line-by-line matcher does (texts with `\n` / `\r\n` / lone
    /// `\r`, empty lines, with and without a final newline; context, skip and caps).
    #[test]
    fn fuzz_whole_text_equals_each_line() {
        let mut r = Rng(0x2545_F491_4F6C_DD1D);
        let (mut used, mut total) = (0, 0);
        let extra = ["^", "$", "^$", "\\s*$", "^\\s", "[^a]", "\\n", "\\r", "[\\s\\S]", "a|^", "$|b", ".*", "x*", "\\b$", "^\\B"];
        // whole patterns that could run across lines
        let crossing = ["[^;]+$", "[\\s\\S]*?a", "[^\"]*\"", "[^x]+$", "\\s+K", "[^a]*\\n?b", "(?:.|\\n)+?$", "\\W+\\w"];
        for round in 0..7000 {
            let k = 1 + r.next() % 5;
            let mut pat: String = (0..k).map(|_| *r.pick(TOKENS)).collect();
            if round % 3 == 0 {
                pat.push_str(r.pick(&extra));
            }
            // one round in seven: a long text (hundreds of lines), half of them with a pattern that could cross lines
            let long = round % 7 == 6;
            if long && round % 2 == 0 {
                pat = r.pick(&crossing).to_string();
            }
            let n = if long { 100 + (r.next() % 400) as usize } else { (r.next() % 7) as usize };
            let mut text = String::new();
            for (i, l) in lines(&mut r, n).into_iter().enumerate() {
                if i > 0 {
                    text.push_str(*r.pick(&["\n", "\n", "\r\n", "\n\n"]));
                }
                text.push_str(&l);
            }
            if r.next() % 2 == 0 {
                text.push_str(*r.pick(&["\n", "\r\n", "\n\n"]));
            }
            let o = MatchOpts { before: (r.next() % 3) as usize, after: (r.next() % 3) as usize, skip: (r.next() % 3) as usize, max_per_file: [0, 1, 2, usize::MAX][(r.next() % 4) as usize] };
            for ic in [false, true] {
                let Ok(m) = compile_matcher(&pat, true, &CaseMode::Sensitive(!ic)) else { continue };
                total += 1;
                if m.re.whole_text(&text).is_none() {
                    continue;
                }
                used += 1;
                assert_eq!(flat(match_text_lines(&text, &m, &o)), flat(match_each_line(&text, &m, &o)), "pattern {pat:?} ic={ic} text {text:?}");
                let (mut a, mut b) = (vec![], vec![]);
                let (na, nb) = (tally_text(&text, &m, &mut a, Some("f")), tally_each_line(&text, &m, &mut b, Some("f")));
                assert_eq!((na, format!("{a:?}")), (nb, format!("{b:?}")), "tally {pat:?} ic={ic} text {text:?}");
            }
        }
        for (pat, text) in [("^$", "a\n\nb\n"), ("^$", "\n"), ("^$", ""), ("$", "a\r\nb"), ("^b", "a\rb\n"), ("a$", "a\r\n"), ("\\s*$", "x \n\n"), ("\\n", "a\nb")] {
            let m = compile_matcher(pat, true, &CaseMode::Sensitive(true)).unwrap();
            let o = MatchOpts::default();
            assert_eq!(flat(match_text_lines(text, &m, &o)), flat(match_each_line(text, &m, &o)), "{pat:?} {text:?}");
        }
        assert!(total > 3000 && used > total / 3, "used {used} of {total}");
    }

    /// Patterns that could match across a newline cost no more over a long text than the every-line matcher (the
    /// whole-text form matches within one line only): bounded time per file, same counts.
    #[test]
    fn newline_crossing_patterns_stay_linear() {
        let mut texts = vec![];
        // 10k lines without ';' / '"' / 'x' (262 kB), the same with CRLF, and 560 kB of longer lines
        texts.push((0..10_000).map(|i| format!("line {i} of text with words and more {}", i * 7)).collect::<Vec<_>>().join("\n") + "\n");
        texts.push((0..10_000).map(|i| format!("line {i} with words")).collect::<Vec<_>>().join("\r\n") + "\r\n");
        texts.push((0..12_000).map(|i| format!("  const value{i} = compute(alpha, beta) + {i};")).collect::<Vec<_>>().join("\n"));
        for pat in ["[^;]+$", "[\\s\\S]*?x", "[^\"]*\"", "[^x]+$", "[\\s\\S]*?TODO", "\\s+$", "[^a]*b", "(?:.|\\n)*z"] {
            let m = compile_matcher(pat, true, &CaseMode::Sensitive(true)).unwrap();
            for text in &texts {
                let o = MatchOpts { max_per_file: 0, ..Default::default() };
                let t = std::time::Instant::now();
                let (_, n) = match_text_lines(text, &m, &o);
                let took = t.elapsed();
                let t = std::time::Instant::now();
                let (_, want) = match_each_line(text, &m, &o);
                let base = t.elapsed();
                assert_eq!(n, want, "{pat:?}");
                assert!(took < base * 4 + std::time::Duration::from_millis(50), "{pat:?}: {took:?} vs every line {base:?}");
            }
        }
    }

    #[test]
    fn lookaround_and_backref_stay_on_reference() {
        for p in ["(?=a)", "(?<!_)x", "(a)\\1", "\\b(?=x)"] {
            assert!(!compile_js(p, false).unwrap().is_fast(), "{p}");
        }
    }
}

#[cfg(test)]
mod fast_path_bench {
    /// `OKCODE_BENCH_LINES=file-of-lines cargo test --release -p okcode-grep fast_path_bench -- --ignored --nocapture`
    /// Interleaves the reference (fancy-regex) and the JsRe dispatch on the same lines.
    #[test]
    #[ignore]
    fn ab() {
        let Ok(path) = std::env::var("OKCODE_BENCH_LINES") else { return };
        let text = std::fs::read_to_string(path).unwrap();
        let lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
        let pats = std::env::var("OKCODE_BENCH_PATS").unwrap();
        for spec in pats.split('\n').filter(|s| !s.is_empty()) {
            let (p, ic) = match spec.strip_suffix("\t/i") { Some(p) => (p, true), None => (spec, false) };
            let js = super::compile_js(p, ic).unwrap();
            let (mut ts, mut tf, mut ns, mut nf) = (vec![], vec![], 0, 0);
            for _ in 0..5 {
                let t = std::time::Instant::now();
                ns = lines.iter().filter(|l| js.slow_only().find(l).ok().flatten().is_some()).count();
                ts.push(t.elapsed().as_secs_f64() * 1e3);
                let t = std::time::Instant::now();
                nf = lines.iter().filter(|l| js.find(l).is_some()).count();
                tf.push(t.elapsed().as_secs_f64() * 1e3);
            }
            assert_eq!(ns, nf);
            ts.sort_by(f64::total_cmp);
            tf.sort_by(f64::total_cmp);
            println!("{p:?}{} fast={} lines={ns}: before {:.0} ms, after {:.0} ms", if ic { " /i" } else { "" }, js.is_fast(), ts[2], tf[2]);
        }
    }
}
