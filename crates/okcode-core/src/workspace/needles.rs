//! Required literals of a grep pattern, for okdb's trigram `contains` (which folds case itself, with
//! Unicode simple case folding: the literals are passed as written, case-sensitive or not).
//!
//! `required_literals` → alternatives of needles: a matching LINE contains every needle of at least one
//! alternative (as a substring, case-folded when the match ignores case). None = nothing can be required
//! soundly: do not narrow.
//!
//! The regex source is okcode's JS syntax (`okcode_grep::compile_js` translates it). Only what is
//! certainly literal is kept; anything doubtful ends a run (losing a requirement only widens):
//!   - top-level alternatives split at `|` outside groups and classes;
//!   - per alternative, the runs of plain chars and escaped punctuation OUTSIDE groups and classes;
//!   - `?`, `*`, `{` drop the char before them; `+ . ^ $` end the run;
//!   - an escape that takes an argument (`\x \u \c \p \P \k \N`, a digit: backreference / octal) or an
//!     inline-flag group `(?i)`/`(?x)` or a comment group `(?#..)` (transparent: a quantifier after it
//!     applies to the char before it) gives up on the whole pattern;
//!   - `\<` / `\>` (word boundaries in okcode's matcher) end the run.

/// The longest needle wanted from one alternative is at least this long; shorter runs are dropped
/// unless nothing longer exists (okdb answers 2-char pairs, 1-char → unknown).
const MIN_CHARS: usize = 2;

pub fn required_literals(literal: Option<&str>, source: &str) -> Option<Vec<Vec<String>>> {
    let alts = required_runs(literal, source)?;
    alts.into_iter()
        .map(|runs| {
            let longest = runs.iter().map(|r| r.chars().count()).max().unwrap_or(0);
            if longest < MIN_CHARS {
                return None;
            }
            // Pair (2-char) needles only when nothing longer exists: they cost range scans in okdb.
            let min = if longest >= 3 { 3 } else { 2 };
            Some(runs.into_iter().filter(|r| r.chars().count() >= min).collect())
        })
        .collect()
}

/// Every literal run of every alternative, unfiltered (any length): `containsQuery` drops what it
/// cannot answer inside an AND itself. None = nothing can be required soundly.
pub fn required_runs(literal: Option<&str>, source: &str) -> Option<Vec<Vec<String>>> {
    if let Some(l) = literal {
        return Some(vec![vec![l.to_string()]]);
    }
    let c: Vec<char> = source.chars().collect();
    // inline flags: `(?` followed by a flag letter (JS has none; fancy-regex would honour `(?x)`).
    for w in c.windows(3) {
        if w[0] == '(' && w[1] == '?' && (w[2].is_ascii_alphabetic() || w[2] == '-' || w[2] == '#') {
            return None;
        }
    }
    let mut alts = vec![];
    for branch in top_level_branches(&c) {
        alts.push(branch_needles(&branch)?);
    }
    Some(alts)
}

/// `c` split at '|' outside groups and classes.
fn top_level_branches(c: &[char]) -> Vec<Vec<char>> {
    let (mut out, mut cur, mut depth, mut i) = (vec![], vec![], 0usize, 0usize);
    let mut in_class = false;
    while i < c.len() {
        let ch = c[i];
        if ch == '\\' && i + 1 < c.len() {
            cur.push(ch);
            cur.push(c[i + 1]);
            i += 2;
            continue;
        }
        match ch {
            '[' if !in_class => in_class = true,
            ']' if in_class => in_class = false,
            '(' if !in_class => depth += 1,
            ')' if !in_class => depth = depth.saturating_sub(1),
            '|' if !in_class && depth == 0 => {
                out.push(std::mem::take(&mut cur));
                i += 1;
                continue;
            }
            _ => {}
        }
        cur.push(ch);
        i += 1;
    }
    out.push(cur);
    out
}

fn branch_needles(c: &[char]) -> Option<Vec<String>> {
    let mut runs: Vec<String> = vec![];
    let mut cur = String::new();
    let mut depth = 0usize;
    let mut i = 0usize;
    let flush = |cur: &mut String, runs: &mut Vec<String>| {
        if !cur.is_empty() {
            runs.push(std::mem::take(cur));
        }
    };
    while i < c.len() {
        let ch = c[i];
        if ch == '\\' {
            let e = *c.get(i + 1)?;
            i += 2;
            if matches!(e, 'x' | 'u' | 'c' | 'p' | 'P' | 'k' | 'N') || e.is_ascii_digit() {
                return None;
            }
            // `\<` / `\>` are word-boundary assertions in okcode's matcher, not text: they end the run.
            if depth == 0 && e.is_ascii_punctuation() && e != '<' && e != '>' {
                cur.push(e);
            } else {
                flush(&mut cur, &mut runs);
            }
            continue;
        }
        if ch == '[' {
            // JS: the class ends at the first unescaped ']' (`[]` is empty, `[^]` is any char).
            flush(&mut cur, &mut runs);
            i += 1;
            while i < c.len() && c[i] != ']' {
                if c[i] == '\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        match ch {
            '(' => {
                flush(&mut cur, &mut runs);
                depth += 1;
            }
            '|' => return None,
            ')' => {
                flush(&mut cur, &mut runs);
                depth = depth.saturating_sub(1);
            }
            '?' | '*' => {
                cur.pop();
                flush(&mut cur, &mut runs);
            }
            '{' => {
                // a quantifier (or a literal brace): drop the char before it and skip to the '}'
                cur.pop();
                flush(&mut cur, &mut runs);
                while i < c.len() && c[i] != '}' {
                    i += 1;
                }
            }
            '+' | '.' | '^' | '$' | '}' | ']' => flush(&mut cur, &mut runs),
            _ if depth == 0 => cur.push(ch),
            _ => {}
        }
        i += 1;
    }
    flush(&mut cur, &mut runs);
    Some(runs)
}

/// May `needle` also be required of the WORD index (`{lit, index: 'text'}`)? That index promises ASCII
/// folding only: sound for an ASCII needle unless the match folds beyond ASCII — a regex under Unicode
/// simple case folding matches `ſ` for `s`/`S` and U+212A for `k`/`K`. A plain literal matcher folds
/// ASCII only (`find_ascii_ci`), so it may always.
/// `literal`: the matcher is a plain literal; `folds`: `okcode_grep::regex_folds(source, ignore_case)`.
pub fn word_ok(needle: &str, literal: bool, folds: bool) -> bool {
    needle.is_ascii() && (literal || !folds || !needle.contains(['s', 'S', 'k', 'K']))
}

/// okdb `containsQuery` limits.
pub const TREE_LEAVES: usize = 64;

/// The `containsQuery` tree for `alts` (OR of ANDs of needles on the trigram index): one alternative →
/// its AND, one needle → the bare string. `word(needle)`: also require it of the word index `text`
/// (`{and: [needle, {lit: needle, index: 'text'}]}`; the caller gates which needles may).
/// 1-char runs are left out (always unknown to okdb: a dropped AND conjunct). None = scan: an
/// alternative without a ≥ 2-char needle (an OR with an unknown branch is unknown), or no fit in
/// 64 leaves after cutting every AND to its longest needles (dropping conjuncts only widens; an OR
/// branch is never dropped) and then dropping the word conjuncts.
pub fn contains_tree(alts: &[Vec<String>], word: &dyn Fn(&str) -> bool) -> Option<serde_json::Value> {
    use serde_json::{json, Value};
    let mut sorted: Vec<Vec<&String>> = vec![];
    for a in alts {
        let mut v: Vec<&String> = a.iter().filter(|n| n.chars().count() >= MIN_CHARS).collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by_key(|n| std::cmp::Reverse(n.chars().count()));
        sorted.push(v);
    }
    let longest = sorted.iter().map(Vec::len).max()?;
    for use_word in [true, false] {
        let leaves = |n: &str| 1 + usize::from(use_word && word(n));
        for k in (1..=longest).rev() {
            let total: usize = sorted.iter().map(|a| a.iter().take(k).map(|n| leaves(n)).sum::<usize>()).sum();
            if total > TREE_LEAVES {
                continue;
            }
            let leaf = |n: &str| -> Value {
                if use_word && word(n) {
                    json!({ "and": [n, { "lit": n, "index": crate::store::FTS_NAME }] })
                } else {
                    json!(n)
                }
            };
            let mut ors: Vec<Value> = sorted
                .iter()
                .map(|a| {
                    let mut ands: Vec<Value> = a.iter().take(k).map(|n| leaf(n)).collect();
                    if ands.len() == 1 {
                        ands.pop().unwrap()
                    } else {
                        json!({ "and": ands })
                    }
                })
                .collect();
            return Some(if ors.len() == 1 { ors.pop().unwrap() } else { json!({ "or": ors }) });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn one(v: &[&str]) -> Option<Vec<Vec<String>>> {
        Some(vec![v.iter().map(|s| s.to_string()).collect()])
    }
    #[test]
    fn needles() {
        let r = |s: &str| required_literals(None, s);
        assert_eq!(r(r"foo\.bar\("), one(&["foo.bar("]));
        assert_eq!(r(r"ab?cdef"), one(&["cdef"]));
        assert_eq!(r(r"a|bcde"), None);
        assert_eq!(r(r"TODO|FIXME"), Some(vec![vec!["TODO".into()], vec!["FIXME".into()]]));
        assert_eq!(r(r"(TODO|FIXME)"), None);
        assert_eq!(r(r"[|]abcd"), one(&["abcd"]));
        assert_eq!(r(r"def\s+(\w+)_init"), one(&["def", "_init"]));
        assert_eq!(r(r"(foo)?barbaz"), one(&["barbaz"]));
        assert_eq!(r(r"maskable"), one(&["maskable"]));
        assert_eq!(r(r"[abc]xyz{2}"), one(&["xy"]));
        assert_eq!(r(r"abcd{2,3}efgh"), one(&["abc", "efgh"]));
        assert_eq!(r(r"ab\d"), one(&["ab"]));
        assert_eq!(r(r"a\d"), None);
        // escapes with arguments: give up rather than read their argument as text
        assert_eq!(r(r"\x41BCD"), None);
        assert_eq!(r(r"\u0041BCD"), None);
        assert_eq!(r(r"\cJabc"), None);
        assert_eq!(r(r"\p{L}abc"), None);
        assert_eq!(r(r"(a)\1bcd"), None);
        assert_eq!(r(r"(?i)abcd"), None);
        assert_eq!(r(r"abc=(?#)*"), None);
        assert_eq!(r(r"\<hello"), one(&["hello"]));
        assert_eq!(r(r"foobar\>"), one(&["foobar"]));
        assert_eq!(r(r"\<value\d"), one(&["value"]));
        assert_eq!(r(r"(?:ab)cdef"), one(&["cdef"]));
        assert_eq!(r(r"[]abcd"), one(&["abcd"]));
        assert_eq!(r(r"[^]abcd"), one(&["abcd"]));
        assert_eq!(r(r"KΣσς+x"), one(&["KΣσς"]));
        assert_eq!(required_literals(Some("übermath"), "übermath"), one(&["übermath"]));
    }

    #[test]
    fn tree_shapes() {
        use serde_json::json;
        let no = |_: &str| false;
        let ascii = |n: &str| n.is_ascii();
        let t = |s: &str, w: &dyn Fn(&str) -> bool| contains_tree(&required_runs(None, s).unwrap(), w);
        // single needle → bare string; word conjunct on → {and: [n, {lit, index}]}
        assert_eq!(t("maskable", &no), Some(json!("maskable")));
        assert_eq!(t("maskable", &ascii), Some(json!({"and": ["maskable", {"lit": "maskable", "index": "text"}]})));
        assert_eq!(t("über", &ascii), Some(json!("über")));
        // multi-AND, 2-char needles kept, longest first, 1-char runs left out
        assert_eq!(t(r"def\s+(\w+)_init\s+ab\s+x", &no), Some(json!({"and": ["_init", "def", "ab"]})));
        // multi-alternative OR
        assert_eq!(t("TODO|FIXME", &no), Some(json!({"or": ["TODO", "FIXME"]})));
        assert_eq!(t(r"foo\s+bar|baz", &no), Some(json!({"or": [{"and": ["foo", "bar"]}, "baz"]})));
        // an alternative with only short needles → scan (no call at all)
        assert_eq!(t(r"TODO|x", &no), None);
        assert_eq!(t(r"a\sb", &no), None);
        // > 64 leaves: every AND cut to its longest needles, OR branches kept
        let many: Vec<Vec<String>> = (0..8).map(|i| (0..20).map(|j| format!("n{i}_{}", "x".repeat(j))).collect()).collect();
        let tree = contains_tree(&many, &no).unwrap();
        let ors = tree["or"].as_array().unwrap();
        assert_eq!(ors.len(), 8);
        assert!(ors.iter().all(|a| a["and"].as_array().unwrap().len() == 8));
        assert_eq!(ors[0]["and"][0], json!(format!("n0_{}", "x".repeat(19))));
        // word conjuncts double the leaves: halved k
        let tree = contains_tree(&many, &ascii).unwrap();
        assert!(tree["or"].as_array().unwrap().iter().all(|a| a["and"].as_array().unwrap().len() == 4));
        // 65 alternatives: never dropped → scan
        let wide: Vec<Vec<String>> = (0..65).map(|i| vec![format!("alt{i}")]).collect();
        assert_eq!(contains_tree(&wide, &no), None);
        // 40 alternatives with word conjuncts: fits only without them
        let w40: Vec<Vec<String>> = (0..40).map(|i| vec![format!("alt{i}")]).collect();
        assert_eq!(contains_tree(&w40, &ascii).unwrap()["or"][0], json!("alt0"));
    }

    /// Differential fuzz (reviewer's): random hostile patterns compiled with okcode's REAL matcher; every
    /// line it matches must contain all needles of some alternative. ITERS / SEED override.
    #[test]
    fn fuzz_vs_matcher() {
        fuzz(50_000);
    }

    #[test]
    #[ignore = "long: cargo test -- --ignored"]
    fn fuzz_vs_matcher_long() {
        fuzz(1_000_000);
    }

    /// simple case folding, enough for the fuzz alphabet
    fn fold(s: &str) -> String {
        s.chars().map(|c| match c { 'ſ' => 's', '\u{212A}' => 'k', c => c.to_lowercase().next().unwrap() }).collect()
    }

    fn eval_tree(t: &serde_json::Value, has: &dyn Fn(&str) -> bool, has_word: &dyn Fn(&str) -> bool) -> bool {
        if let Some(s) = t.as_str() { return has(s) }
        if let Some(s) = t.get("lit").and_then(|v| v.as_str()) { return has_word(s) }
        if let Some(a) = t.get("and").and_then(|v| v.as_array()) { return a.iter().all(|x| eval_tree(x, has, has_word)) }
        if let Some(a) = t.get("or").and_then(|v| v.as_array()) { return a.iter().any(|x| eval_tree(x, has, has_word)) }
        panic!("bad tree {t}")
    }

    fn fuzz(default_iters: usize) {
        use okcode_analysis::grep::{compile_matcher, CaseMode};
        let toks: &[&str] = &["a","b","c","ab","abc","A","B","x","s","k","se","Sk","ask","-","<",">","/","&","~","#","!","=",":",",","\"","'","@","%","_",
            "\\<","\\>","\\-","\\/","\\.","\\(","\\)","\\[","\\]","\\{","\\}","\\|","\\^","\\$","\\*","\\+","\\?","\\\\","\\&","\\~","\\#","\\!","\\=","\\:","\\,","\\_","\\@","\\%","\\`","\\'","\\\"","\\;",
            "\\b","\\B","\\d","\\w","\\s","\\a","\\e","\\h","\\z","\\A","\\Z","\\G","\\K","\\n","\\t","\\ ",
            "(","(",")",")","(?:","(?=","(?!","(?<=","(?<!","(?<n>","(?#","(?>","(?",
            "[","[","]","]","[^","[]","[^]","{","}","{2}","{1,2}","{,2}","{0}","{0,}","{a}","|","|",".","^","$","*","+","?","??","+?","*?"," ","ab","abc","abc","bca","cab"];
        let lt: &[&str] = &["a","b","c","ab","abc","A","B","C","x","-","<",">","/","(",")","[","]","{","}","|",".","^","$","*","+","?","\\"," ","&","~","#","!","=",":",",","_","@","%","`","'","\"",";","2","1","n","e","K","G","h","z","Z","\u{8}","\t","ſ","\u{212A}","s","S","k"];
        let mut st: u64 = std::env::var("SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(0x9E3779B97F4A7C15);
        let mut rnd = move |n: usize| { st ^= st << 13; st ^= st >> 7; st ^= st << 17; (st % n as u64) as usize };
        let iters: usize = std::env::var("ITERS").ok().and_then(|s| s.parse().ok()).unwrap_or(default_iters);
        let (mut compiled, mut matched, mut narrowed, mut trees, mut bad) = (0usize, 0usize, 0usize, 0usize, std::collections::BTreeMap::new());
        for _ in 0..iters {
            let n = 1 + rnd(7);
            let pat: String = (0..n).map(|_| toks[rnd(toks.len())]).collect();
            let ic = rnd(2) == 0;
            let Ok(m) = compile_matcher(&pat, true, &CaseMode::Sensitive(!ic)) else { continue };
            compiled += 1;
            let folds = okcode_analysis::grep::regex_folds(&m.source, ic);
            let lit = m.literal.is_some();
            let tree = required_runs(m.literal.as_deref(), &m.source).and_then(|a| contains_tree(&a, &|n: &str| word_ok(n, lit, folds)));
            if tree.is_some() { trees += 1; }
            let Some(alts) = required_literals(m.literal.as_deref(), &m.source) else {
                // no per-literal answer: the tree must not answer either (an alternative without a needle)
                assert!(tree.is_none(), "tree without needles for {pat:?}");
                continue
            };
            narrowed += 1;
            for _ in 0..40 {
                let ln = rnd(9);
                let line: String = (0..ln).map(|_| lt[rnd(lt.len())]).collect();
                if m.test(&line) < 0 { continue }
                matched += 1;
                // trigram leaves: Unicode simple case folding (ſ ~ s, K ~ k); word leaves: ASCII folding only
                let has = |nd: &str| if ic { fold(&line).contains(&fold(nd)) } else { line.contains(nd) };
                let has_word = |nd: &str| line.to_ascii_lowercase().contains(&nd.to_ascii_lowercase());
                let ok = alts.iter().any(|a| a.iter().all(|nd| has(nd)));
                if !ok { bad.entry(pat.clone()).or_insert((line.clone(), alts.clone(), ic)); }
                // the tree path: okdb's answer is a superset of the docs where the tree holds on some line
                // (a word leaf: a superset of its substring), so the tree must hold on every matching line
                if let Some(t) = &tree {
                    if !eval_tree(t, &has, &has_word) { bad.entry(format!("TREE {pat}")).or_insert((line.clone(), alts.clone(), ic)); }
                }
            }
        }
        eprintln!("compiled {compiled} narrowed {narrowed} trees {trees} matched {matched} bad {}", bad.len());
        assert!(trees > narrowed / 2);
        for (p, (l, a, ic)) in bad.iter().take(60) { eprintln!("BAD /{p}/ ic={ic} line={l:?} needles={a:?}"); }
        assert!(bad.is_empty());
    }
}
