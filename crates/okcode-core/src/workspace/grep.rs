//! grep and glob.
//!
//! indexReady/warmUp/grepUniverse/narrow/grepTexts, grepAll; api grep, glob. Matching itself is okcode-grep
//! (compile_matcher, match_text, tally_text, path_matcher, index_terms); content candidates come
//! from the store (`Store::content_candidates`) and the facade (`files_containing`).
//! A library path / unindexed workspace is listed and read directly (library.rs helpers). A workspace not indexed
//! (yet) on the native local filesystem is scanned: each file read, decoded and counted once, in parallel, with no
//! pre-filter pass; `at` is hashed only for the files the answer carries.
use super::Workspace;
use super::library::LibPath;
use crate::error::{Error, Result};
use okcode_analysis::grep::{compile_matcher, match_text, path_matcher, CaseMode, MatchOpts, Matcher, Tally};
use okcode_analysis::access::common::par_map;
use okcode_analysis::{is_secret, is_textual, lang_of};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// Files per chunk of a direct scan (only the matching ones' texts are kept until the chunk's lines are cut).
const SCAN_CHUNK: usize = 1024;

#[derive(Default)]
pub struct GrepState {
    /// the sorted ready universe at an index generation (re-sorting 20k paths per grep is not free)
    universe: std::sync::Mutex<Option<(u64, std::sync::Arc<Vec<String>>)>>,
    /// what the last trigram narrowing asked and got (grep `timing`)
    last_tri: std::sync::Mutex<Option<Value>>,
    /// a listing its caller just made (`prelisted`), taken by the next not-ready universe instead of listing again
    prelisted: std::sync::Mutex<Option<Vec<super::scan::Row>>>,
}

/// JS string order (UTF-16 code units).
fn cmp_js(a: &str, b: &str) -> Ordering {
    // UTF-8 byte order is code point order; it differs from UTF-16 order only past a non-ASCII byte
    // (U+E000..U+FFFF vs astral). Decide on bytes when the first difference is ASCII on both sides.
    let (x, y) = (a.as_bytes(), b.as_bytes());
    match x.iter().zip(y).position(|(p, q)| p != q) {
        None => x.len().cmp(&y.len()),
        Some(i) if x[i] < 0x80 && y[i] < 0x80 => x[i].cmp(&y[i]),
        Some(_) => a.encode_utf16().cmp(b.encode_utf16()),
    }
}

/// A file's text as grep sees it, and where its `at` (the SHA-1 of the bytes read) comes from.
struct Got {
    text: Text,
    /// the record's hash (a text served from the records)
    at: Option<String>,
    /// the bytes read, kept only when the text is not those very bytes (a lossy decode)
    raw: Option<Vec<u8>>,
    /// read directly (not from the records): `at` is the hash of the bytes read, taken only for a file that is answered
    direct: bool,
}

enum Text {
    Shared(std::sync::Arc<str>),
    Owned(String),
}

impl Got {
    fn text(&self) -> &str {
        match &self.text {
            Text::Shared(t) => t,
            Text::Owned(t) => t,
        }
    }

    /// The bytes as read: decoded without loss (the text's own bytes, not copied) or kept beside a lossy text.
    fn read(buf: Vec<u8>) -> Got {
        let (text, raw) = match String::from_utf8(buf) {
            Ok(t) => (t, None),
            Err(e) => {
                let buf = e.into_bytes();
                (okcode_analysis::text::text::decode(&buf).0, Some(buf))
            }
        };
        Got { text: Text::Owned(text), at: None, raw, direct: true }
    }

    fn at(&self) -> Option<String> {
        if self.at.is_some() || !self.direct {
            return self.at.clone();
        }
        Some(super::state::sha1_upper(self.raw.as_deref().unwrap_or(self.text().as_bytes())))
    }
}

/// Number(v) for the option values grep reads.
fn js_number(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                let low = t.to_ascii_lowercase();
                let radix = |p: &str, r: u32| low.strip_prefix(p).map(|d| u64::from_str_radix(d, r).map_or(f64::NAN, |n| n as f64));
                if let Some(n) = radix("0x", 16).or_else(|| radix("0o", 8)).or_else(|| radix("0b", 2)) {
                    n
                } else if low.contains("inf") || low.contains("nan") {
                    if t == "Infinity" || t == "+Infinity" { f64::INFINITY } else if t == "-Infinity" { f64::NEG_INFINITY } else { f64::NAN }
                } else {
                    t.parse::<f64>().unwrap_or(f64::NAN)
                }
            }
        }
        Value::Bool(b) => *b as u8 as f64,
        Value::Null => 0.0,
        _ => f64::NAN,
    }
}

fn int(v: Option<&Value>, dflt: usize, lo: usize, hi: usize) -> usize {
    let Some(v) = v else { return dflt };
    if v.is_null() || v.as_str() == Some("") {
        return dflt;
    }
    let n = js_number(v);
    if !n.is_finite() {
        return dflt;
    }
    n.floor().max(lo as f64).min(hi as f64) as usize
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().map_or(true, |f| f != 0.0 && !f.is_nan()),
        Some(_) => true,
    }
}

fn js_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Object(o) if o.contains_key("$re") => {
            let src = o.get("$re").and_then(Value::as_str).unwrap_or("");
            let flags = o.get("flags").and_then(Value::as_str).unwrap_or("");
            format!("/{src}/{flags}")
        }
        Value::Object(_) => "[object Object]".into(),
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { js_string(x) }).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

/// `[].concat(v == null ? [] : v)`
fn as_list(v: Option<&Value>) -> Vec<Value> {
    match v {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a.clone(),
        Some(o) => vec![o.clone()],
    }
}

fn only_strings(v: Option<&Value>) -> Vec<String> {
    as_list(v).into_iter().filter_map(|x| x.as_str().map(String::from)).collect()
}

/// String(p || '') for a `paths` entry
fn path_string(v: &Value) -> String {
    if truthy(Some(v)) {
        js_string(v)
    } else {
        String::new()
    }
}

fn row_str(r: &Value, k: &str) -> String {
    r.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn lib_rows(listed: &Value) -> Vec<(String, Value)> {
    listed
        .get("rows")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|r| (row_str(r, "rel"), r.get("size").cloned().unwrap_or(Value::Null))).collect())
        .unwrap_or_default()
}

fn str_vec(v: Option<&Value>) -> Option<Vec<String>> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
}

impl Workspace {
    /// grepUniverse(ready) → the rels a grep may consider
    pub fn grep_universe(&self, ready: bool) -> Result<Vec<String>> {
        let mut out: Vec<String>;
        if ready {
            let t = std::time::Instant::now();
            self.ensure_open_files()?;
            let t_open = t.elapsed();
            let ix = self.read_ix();
            let gen = ix.generation;
            let mut cache = self.grep.universe.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((g, u)) = cache.as_ref() {
                if *g == gen {
                    let u = u.clone();
                    drop(cache);
                    drop(ix);
                    if std::env::var("OKCODE_TRACE_GREP").is_ok() {
                        eprintln!("TRACE universe open {:?} cached total {:?}", t_open, t.elapsed());
                    }
                    return Ok((*u).clone());
                }
            }
            out = ix.files.values().filter(|f| f.indexed && !is_secret(&f.rel)).map(|f| f.rel.clone()).collect();
            out.sort_by(|a, b| cmp_js(a, b));
            *cache = Some((gen, std::sync::Arc::new(out.clone())));
            return Ok(out);
        } else {
            if self.opts.warm_up {
                self.warm_up();
            }
            let pre = self.grep.prelisted.lock().unwrap_or_else(|e| e.into_inner()).take();
            let rows = match pre {
                Some(r) => r,
                None => self.list_tree(&|_: &str| {})?,
            };
            out = rows.into_iter().filter(|r| is_textual(&r.path, Some(r.size))).map(|r| r.path).collect();
        }
        out.sort_by(|a, b| cmp_js(a, b));
        Ok(out)
    }

    /// The rels that moved since they were recorded (one stat of `rels`), or nothing when the
    /// workspace is trusted fresh (`trust_fresh`). None = the facade could not be reached.
    fn moved_set(&self, rels: &[String]) -> Option<HashSet<String>> {
        // The check this very call made just now already brought the index up to date.
        if self.opts.trust_fresh || self.just_checked() {
            return Some(HashSet::new());
        }
        self.moved_of_list(rels).map(|v| v.into_iter().collect())
    }

    /// narrow(rels, matcher, ready) → (the superset to read, `via`, the moved set when it was
    /// established here: those are the only candidates that still need verifying). Every
    /// accelerator returns a superset of the matching files or nothing at all.
    fn narrow(&self, rels: Vec<String>, matcher: &Matcher, ready: bool) -> (Vec<String>, &'static str, Option<HashSet<String>>) {
        let fallback = if ready { "scan" } else { "direct" };
        *self.grep.last_tri.lock().unwrap_or_else(|e| e.into_inner()) = None; // `timing` tells of THIS grep only
        if rels.is_empty() {
            return (rels, fallback, None);
        }
        // okdb's trigram index: a sound superset for any literal (case-sensitive, ASCII or Unicode ignore-case:
        // okdb folds with the same simple case folding as okcode's regex-syntax) and for a regex's required
        // literals. Unknown (a needle too short, not ready, lagging) → the chain below.
        if ready && self.opts.trigram != crate::store::TriMode::Off {
            if let Some(store) = self.store.as_ref().filter(|s| s.content_tri()) {
                if let Some((cand, via)) = self.trigram_narrow(store, matcher) {
                    if let Some(moved) = self.moved_set(&rels) {
                        let mut keep = cand;
                        keep.extend(moved.iter().cloned());
                        {
                            let ix = self.read_ix();
                            keep.extend(ix.pending.keys().cloned());
                            keep.extend(ix.flushing.keys().cloned());
                            keep.extend(ix.store_errors.keys().cloned());
                        }
                        let kept = rels.into_iter().filter(|r| keep.contains(r)).collect();
                        return (kept, via, Some(moved));
                    }
                }
            }
        }
        let Some(literal) = matcher.literal.as_deref() else { return (rels, fallback, None) };
        // A ready index narrows HERE, for free; the target's pre-filter would re-grep every file over the
        // transport on every call. The target is the fallback for what the index cannot answer.
        if ready {
            if let Some(store) = &self.store {
                // Deliberately lenient: a store error falls back to a plain scan (JS would reject).
                if let Ok(Some(fts)) = store.content_candidates(literal) {
                    if let Some(moved) = self.moved_set(&rels) {
                        let mut keep: HashSet<String> = fts.into_iter().collect();
                        keep.extend(moved.iter().cloned());
                        {
                            let ix = self.read_ix();
                            keep.extend(ix.pending.keys().cloned());
                            keep.extend(ix.flushing.keys().cloned());
                            keep.extend(ix.store_errors.keys().cloned());
                        }
                        let kept = rels.into_iter().filter(|r| keep.contains(r)).collect();
                        return (kept, "index", Some(moved));
                    }
                }
            }
        }
        // No index to narrow with (regex-only literal, `fts: symbols`, not ready yet): a facade that can
        // search on its own side (the local one, natively) still returns a superset without the files
        // being read into okcode.
        {
            if let Ok(Some(hit)) = self.access.files_containing(&rels, literal, matcher.ignore_case) {
                let kept = rels.into_iter().filter(|r| hit.contains(r)).collect();
                return (kept, "target", None);
            }
        }
        (rels, fallback, None)
    }

    /// The files okdb's trigram index says may hold a matching line: per alternative of required
    /// literals the intersection of each literal's `contains`, the union over alternatives. None = no
    /// sound answer (an alternative with no answerable literal). `trigram_and`: a case-sensitive or ASCII
    /// ignore-case literal with more than `trigram_and_min` trigram candidates also asks the word index
    /// and keeps the intersection (two sound supersets).
    fn trigram_narrow(&self, store: &crate::store::Store, matcher: &Matcher) -> Option<(HashSet<String>, &'static str)> {
        if store.tri_query() {
            return self.trigram_tree(store, matcher);
        }
        let alts = super::needles::required_literals(matcher.literal.as_deref(), &matcher.source)?;
        let (mut nk, mut nu, mut np, mut asked) = (0usize, 0usize, 0usize, Vec::new());
        let mut out: HashSet<String> = HashSet::new();
        let mut answered = true;
        for alt in &alts {
            let mut acc: Option<HashSet<String>> = None;
            for lit in alt {
                let got = store.trigram_candidates(lit);
                asked.push(json!([lit, got.as_ref().map(|g| g.keys.len() + g.unvouched.len() + g.pending.len())]));
                let Some(g) = got else { continue };
                nk += g.keys.len();
                nu += g.unvouched.len();
                np += g.pending.len();
                let set: HashSet<String> = g.keys.into_iter().chain(g.unvouched).chain(g.pending).collect();
                acc = Some(match acc {
                    None => set,
                    Some(a) => a.into_iter().filter(|k| set.contains(k)).collect(),
                });
            }
            match acc {
                Some(a) => out.extend(a),
                None => {
                    answered = false;
                    break;
                }
            }
        }
        let mut word_n = Value::Null;
        // The word index's fts.contains is often tighter for identifiers (position-free trigrams are inherently
        // weakly selective: a file holding every gram of `PhaseData` in unrelated places is a candidate): intersect, but only when the trigram answer is large enough that reading it costs more than
        // a second okdb query (bench: vscode `PhaseData` 471 → 19 candidates, 159 → 12 ms; a ≤ 35-file answer
        // reads in ~3 ms while the word query costs ~4-10 ms).
        if answered && self.opts.trigram_and && out.len() > self.opts.trigram_and_min {
            if let Some(l) = matcher.literal.as_deref().filter(|l| !matcher.ignore_case || l.is_ascii()) {
                if let Ok(Some(w)) = store.word_candidates(l) {
                    word_n = json!(w.len());
                    out.retain(|k| w.contains(k));
                }
            }
        }
        *self.grep.last_tri.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(json!({ "asked": asked, "keys": nk, "unvouched": nu, "pending": np, "word": word_n, "answered": answered }));
        answered.then_some((out, "trigram"))
    }

    /// okdb with `containsQuery`: the whole needle tree (`needles::contains_tree`) in ONE call, okdb
    /// intersecting / uniting and stopping an AND at `stop_at` candidates. Word conjuncts (`trigram_and`)
    /// only where `needles::word_ok` (ASCII folding is enough for the match), and only when the trigram tree alone
    /// answers with more than `trigram_and_min` candidates (as in `trigram_narrow`: a word leaf makes okdb load the
    /// word index, ~25 ms on django the first time, more than reading a small answer costs). None = scan.
    fn trigram_tree(&self, store: &crate::store::Store, matcher: &Matcher) -> Option<(HashSet<String>, &'static str)> {
        let lit = matcher.literal.is_some();
        let folds = okcode_analysis::grep::regex_folds(&matcher.source, matcher.ignore_case);
        let alts = super::needles::required_runs(matcher.literal.as_deref(), &matcher.source);
        // okdb stops narrowing an AND at `stopAt` candidates. On the local filesystem a candidate costs
        // a cheap read, so a few more okdb steps are not worth it past 64; behind any other facade
        // (shell / ssh / docker / a JS facade such as brain) every candidate is fetched over a transport:
        // okdb's default 8. The signal: `Access::kind()` — "localFs" (lib/access/local-fs.js, the native
        // local facade) and "memory" (lib/access/fn.js, in-process) are local; "shell" and any custom
        // JS facade kind are not.
        let stop_at = if matches!(self.access.kind(), "localFs" | "memory") { 64 } else { 8 };
        // `word`: how many word-index conjuncts a tree carries
        fn lits(t: &Value) -> usize {
            if t.get("lit").is_some() {
                return 1;
            }
            ["and", "or"].iter().filter_map(|k| t.get(*k).and_then(Value::as_array)).flatten().map(lits).sum()
        }
        let record = |tree: &Option<Value>, got: &Option<crate::store::TriCandidates>, n: usize, used: bool| {
            let (nk, nu, np) = got.as_ref().map_or((0, 0, 0), |g| (g.keys.len(), g.unvouched.len(), g.pending.len()));
            let word_leaves = if n > 0 { json!(n) } else { Value::Null };
            *self.grep.last_tri.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(json!({ "query": tree, "keys": nk, "unvouched": nu, "pending": np, "word": word_leaves, "answered": got.is_some(), "used": used }));
        };
        let keys_of = |g: crate::store::TriCandidates| -> HashSet<String> { g.keys.into_iter().chain(g.unvouched).chain(g.pending).collect() };
        // 1. the trigram leaves alone
        let tri_tree = alts.as_ref().and_then(|a| super::needles::contains_tree(a, &|_: &str| false));
        let tri_got = tri_tree.as_ref().and_then(|t| store.trigram_query(t, stop_at));
        let word_wanted = |n: usize| self.opts.trigram_and && n > self.opts.trigram_and_min;
        if let Some(g) = tri_got.as_ref().filter(|g| !word_wanted(g.keys.len() + g.unvouched.len() + g.pending.len())) {
            let _ = g;
            record(&tri_tree, &tri_got, 0, true);
            return tri_got.map(|g| (keys_of(g), "trigram"));
        }
        // 2. with word conjuncts: a large trigram answer narrowed, or no trigram answer (the word index may answer alone)
        // files the word index may have missed (before and after the answer: `word_unread`): added to one it took part in
        let missed = if self.opts.trigram_and { store.word_unread() } else { None };
        let word = missed.is_some();
        let tree = alts.as_ref().and_then(|a| super::needles::contains_tree(a, &|n: &str| word && super::needles::word_ok(n, lit, folds)));
        let n = tree.as_ref().map_or(0, lits);
        if n == 0 {
            // no word leaf can be added: the trigram answer (or none) as it is
            record(&tri_tree, &tri_got, 0, tri_got.is_some());
            return tri_got.map(|g| (keys_of(g), "trigram"));
        }
        let got = tree.as_ref().and_then(|t| store.trigram_query(t, stop_at));
        let Some(got) = got else {
            // the word leaves made it unanswerable: the trigram answer stands
            record(&tri_tree, &tri_got, 0, tri_got.is_some());
            return tri_got.map(|g| (keys_of(g), "trigram"));
        };
        // With word leaves in the tree okdb may have answered from the word index alone (a trigram index that
        // cannot answer makes its leaves unknown, and an AND drops those): `trigram` only if it took part — it did when
        // it answered alone above; otherwise as before (needles of 3+ chars are answerable by any working index, so
        // one absent literal tells; a 2-char one may be too common, so the tree is asked again without word leaves).
        let used = tri_got.is_some()
            || match alts.as_ref() {
                Some(a) if a.iter().all(|alt| alt.iter().any(|s| s.chars().count() >= 3)) => store.trigram_candidates("\u{1}okcode-probe").is_some(),
                Some(a) => super::needles::contains_tree(a, &|_: &str| false).and_then(|t| store.trigram_query(&t, stop_at)).is_some(),
                None => false,
            };
        let got = Some(got);
        record(&tree, &got, n, used);
        let mut unread = missed.unwrap_or_default();
        unread.extend(store.word_unread()?); // (too many only just now: not narrowed, this once)
        got.map(|g| (keys_of(g).into_iter().chain(unread).collect(), if used { "trigram" } else { "index" }))
    }

    /// grepTexts(rels, ready) → the text of each readable rel. Ready: verified first, then served
    /// from the records. Direct: read as-is, nothing recorded.
    fn grep_texts(&self, rels: &[String], ready: bool, moved: Option<&HashSet<String>>) -> Result<HashMap<String, Got>> {
        let mut out = HashMap::new();
        if ready {
            let mut put = |f: &crate::record::FileRecord, _: &str| {
                if let Some(t) = &f.content {
                    out.insert(f.rel.clone(), Got { text: Text::Shared(t.clone()), at: f.hash.clone(), raw: None, direct: false });
                }
                true
            };
            // Verified and collected batch by batch, so nothing in `rels` is lost to the text cache's eviction.
            // A moved set from narrow() (one stat already made) leaves only those to verify; trusted
            // fresh: none.
            match moved {
                Some(m) => {
                    let (stale, fresh): (Vec<String>, Vec<String>) = rels.iter().cloned().partition(|r| m.contains(r));
                    self.each_text(&stale, true, &mut put)?;
                    self.each_text(&fresh, false, &mut put)?;
                }
                None => self.each_text(rels, !self.opts.trust_fresh, &mut put)?,
            }
            return Ok(out);
        }
        let noop = |_: &str, _: &str| {};
        let got = self.read_many(rels, &|_: &str| 0, Some(&noop))?;
        // (decoded in parallel)
        let got: Vec<std::sync::Mutex<Option<(String, Vec<u8>)>>> = got.into_iter().map(|x| std::sync::Mutex::new(Some(x))).collect();
        let texts = par_map(&got, |m| {
            let (rel, buf) = m.lock().unwrap_or_else(|e| e.into_inner()).take()?;
            Some((rel, Got::read(buf)))
        });
        Ok(texts.into_iter().flatten().collect())
    }

    /// grepAll(pattern, o) — `o` is the JS options object as given (paths, glob, regex,
    /// caseSensitive, context, limit, offset, count, …); parse it in this file.
    pub fn grep_all(&self, pattern: &Value, o: &Value) -> Result<Value> {
        let t0 = std::time::Instant::now();
        let none = Value::Null;
        let o = if o.is_object() { o } else { &none };
        let g = |k: &str| o.get(k);
        let cs = match g("caseSensitive") {
            Some(Value::String(s)) if s == "smart" => CaseMode::Smart,
            None | Some(Value::Null) => CaseMode::Sensitive(false),
            v => CaseMode::Sensitive(truthy(v)),
        };
        let matcher = compile_matcher(&js_string(pattern), truthy(g("regex")), &cs)
            .map_err(|m| Error::code("GREP_BAD_PATTERN", m))?;
        let output = match g("output").and_then(Value::as_str) {
            Some("files") => "files",
            Some("matches") => "matches",
            _ => "lines",
        };
        let context = int(g("context"), 0, 0, 50);
        let before = int(g("before"), context, 0, 50);
        let after = int(g("after"), context, 0, 50);
        let max_matches = int(g("maxMatches"), 200, 1, 100000);
        let max_per_file = int(g("maxPerFile"), 50, 1, 100000);
        let max_files_opt = if g("maxFiles").map_or(true, |v| v.is_null() || v.as_str() == Some("")) || !js_number(g("maxFiles").unwrap()).is_finite() {
            None
        } else {
            Some(int(g("maxFiles"), 1, 1, usize::MAX))
        };
        let max_files = max_files_opt.unwrap_or(usize::MAX);
        let offset = int(g("offset"), 0, 0, 9007199254740991);
        let page = int(g("page"), 1, 1, 9007199254740991);
        let ready = self.index_ready();
        let timing = truthy(g("timing"));
        // `countsAt: false`: the caller does not use the `at` of the files counted but not shown (a text answer)
        let counts_at = !matches!(g("countsAt"), Some(Value::Bool(false)));

        let given: Vec<String> = as_list(g("paths")).iter().map(path_string).collect();
        // `paths` entries are strings in practice; keep the raw JS list for the matcher
        let named_in: Vec<String> = if self.unindexed && given.is_empty() { vec![String::new()] } else { given.clone() };
        let mut named: Vec<(String, Option<String>)> = Vec::new();
        for p in &named_in {
            match self.library_path_ex(p) {
                LibPath::No => named.push((p.clone(), None)),
                LibPath::Rel(r) => named.push((p.clone(), Some(r))),
                LibPath::Error(m) => return Err(Error::code("OKCODE_BAD_PATH", format!("{p}: {m}"))),
            }
        }
        let lib_roots: Vec<(String, String)> = named.iter().filter_map(|(p, l)| l.clone().map(|l| (p.clone(), l))).collect();
        let globs = only_strings(g("glob"));
        // Not ready on the native local filesystem: the files are scanned here (read once, in parallel).
        let scan_here = !ready && lib_roots.is_empty() && self.access.local();

        let mut universe_n: usize;
        let mut rels: Vec<String>;
        let mut via: &'static str;
        let moved: Option<HashSet<String>>;
        let t_narrow = std::time::Instant::now();
        let mut universe_ns = 0u64;
        let mut lib_set: Option<HashSet<String>> = None;
        let mut lib_list: Option<Value> = None;
        let mut lib_files = 0usize;
        let mut lib_roots_out: Vec<String> = vec![];
        if lib_roots.is_empty() {
            let in_path = path_matcher(&globs, &given).map_err(Error::msg)?;
            let uni: Vec<String> = self.grep_universe(ready)?.into_iter().filter(|r| in_path.as_ref().map_or(true, |m| m.matches(r))).collect();
            universe_ns = t_narrow.elapsed().as_nanos() as u64;
            universe_n = uni.len();
            (rels, via, moved) = if scan_here {
                // every file is read once below; a pre-filter would read it twice
                *self.grep.last_tri.lock().unwrap_or_else(|e| e.into_inner()) = None;
                (uni, "direct", None)
            } else {
                self.narrow(uni, &matcher, ready)
            };
        } else {
            let own: Vec<String> = named.iter().filter(|(_, l)| l.is_none()).map(|(p, _)| p.clone()).collect();
            let in_path = if own.is_empty() { None } else { path_matcher(&globs, &own).map_err(Error::msg)? };
            let uni: Vec<String> = if own.is_empty() {
                vec![]
            } else {
                self.grep_universe(ready)?.into_iter().filter(|r| in_path.as_ref().map_or(true, |m| m.matches(r))).collect()
            };
            universe_n = uni.len();
            (rels, via, moved) = self.narrow(uni, &matcher, ready);
            let roots: Vec<String> = lib_roots.iter().map(|(_, l)| l.clone()).collect();
            let listed = self.list_library(&roots, self.opts.library_files.max(1))?;
            let in_glob = path_matcher(&globs, &[]).map_err(Error::msg)?;
            let lib_universe: Vec<String> =
                lib_rows(&listed).into_iter().map(|(r, _)| r).filter(|r| in_glob.as_ref().map_or(true, |m| m.matches(r))).collect();
            lib_files = lib_universe.len();
            let (lib_rels, lib_via, _) = self.narrow(lib_universe, &matcher, false);
            lib_set = Some(lib_rels.iter().cloned().collect());
            rels.extend(lib_rels);
            rels.sort_by(|a, b| cmp_js(a, b));
            if own.is_empty() {
                via = lib_via;
            }
            universe_n += lib_files;
            lib_roots_out = str_vec(listed.get("roots")).unwrap_or_else(|| {
                let mut u: Vec<String> = vec![];
                for r in &roots {
                    if !u.contains(r) {
                        u.push(r.clone());
                    }
                }
                u
            });
            lib_list = Some(listed);
        }

        let narrow_ns = t_narrow.elapsed().as_nanos() as u64;
        let (mut read_ns, mut match_ns, mut bytes_matched) = (0u64, 0u64, 0usize);
        let mut scanned_bytes = 0usize;
        // Every candidate is read to the end: the counts are exact whatever is shown. Only the
        // lines of the requested page are materialized (the pager: see `grep_all`).
        struct Count {
            file: String,
            count: usize,
            at: Option<String>,
        }
        let mut counts: Vec<Count> = vec![];
        let mut tally: Option<Vec<(String, Tally)>> = if output == "matches" { Some(vec![]) } else { None };
        let mut tally_ix: HashMap<String, usize> = HashMap::new();
        let mut matches: Vec<Value> = vec![];
        let mut per_file: Vec<Value> = vec![];
        let mut stream = 0usize;
        let mut pg = 1usize;
        let mut in_page = 0usize;
        let mut files_in_page = 0usize;
        let mut page_start: Option<usize> = None;
        let mut page_end: Option<usize> = None;
        let mut begun = false;
        let b = self.opts.read_batch_files.max(1);
        let count_opts = MatchOpts { max_per_file: 0, ..Default::default() };
        // The `at` of each answered file, hashed in parallel at the end of its chunk: (file, its `counts` row, its
        // `files` row on the page).
        let mut need_at: Vec<(String, usize, Option<usize>)> = vec![];
        // `matches`: each file tallied alone (in parallel), then folded in, in order (same order and counts as one Map)
        let tallying = tally.is_some();
        type Local = Vec<(String, Tally)>;
        let count_one = |rel: &String, got: &Got| -> (usize, Option<Local>) {
            if tallying {
                let mut local: Local = vec![];
                let n = okcode_analysis::grep::tally_text(got.text(), &matcher, &mut local, Some(rel));
                (n, Some(local))
            } else {
                (match_text(got.text(), &matcher, &count_opts).1, None)
            }
        };
        for chunk in rels.chunks(if scan_here { b.max(SCAN_CHUNK) } else { b }) {
            let mut texts: HashMap<String, Got>;
            // Each file's line count (and tally), worked out in parallel (every candidate is read to the end anyway);
            // the pages are cut from them in order below.
            let mut counted: Vec<Option<(usize, Option<Local>)>>;
            if scan_here {
                // Read, decoded and counted in one pass per file on the leaf pool; only a file that matches is kept.
                // A file gone since the listing is passed over; a chunk no file of which could be read is an error
                // (as `read_many` treats a batch).
                let t = std::time::Instant::now();
                // (bytes read, the count and text of a file that matches: one that does not is dropped right there)
                type Read = Option<(usize, Option<(usize, Option<Local>, Got)>)>;
                let got = par_map(chunk, |rel| -> std::result::Result<Read, String> {
                    let Some((_, buf)) = self.access.read(std::slice::from_ref(rel))?.into_iter().next() else { return Ok(None) };
                    let got = Got::read(buf);
                    let (c, local) = count_one(rel, &got);
                    Ok(Some((got.text().len(), (c > 0).then_some((c, local, got)))))
                });
                if let Some(Err(e)) = got.iter().find(|g| g.is_err()).filter(|_| got.iter().all(|g| g.is_err())) {
                    return Err(Error::msg(e.clone()));
                }
                texts = HashMap::new();
                counted = Vec::with_capacity(chunk.len());
                for (rel, g) in chunk.iter().zip(got) {
                    counted.push(g.ok().flatten().and_then(|(len, hit)| {
                        scanned_bytes += len; // (`bytesMatched`: every file read, as on the other paths)
                        hit.map(|(c, local, got)| {
                            texts.insert(rel.clone(), got);
                            (c, local)
                        })
                    }));
                }
                read_ns += t.elapsed().as_nanos() as u64;
            } else {
                match &lib_set {
                    None => {
                        let t = std::time::Instant::now();
                        texts = self.grep_texts(chunk, ready, moved.as_ref())?;
                        read_ns += t.elapsed().as_nanos() as u64;
                    }
                    Some(ls) => {
                        // Library files are always read directly: never verified into the working
                        // set, never recorded.
                        let (lib, own): (Vec<String>, Vec<String>) = chunk.iter().cloned().partition(|r| ls.contains(r));
                        let t = std::time::Instant::now();
                        texts = self.grep_texts(&own, ready, moved.as_ref())?;
                        texts.extend(self.grep_texts(&lib, false, None)?);
                        read_ns += t.elapsed().as_nanos() as u64;
                    }
                }
                let t_count = std::time::Instant::now();
                counted = par_map(chunk, |rel| texts.get(rel).map(|got| count_one(rel, got)));
                match_ns += t_count.elapsed().as_nanos() as u64;
            }
            for (i, rel) in chunk.iter().enumerate() {
                let Some(got) = texts.get(rel) else { continue };
                let t_match = std::time::Instant::now();
                if !scan_here {
                    bytes_matched += got.text().len();
                }
                let (c, local) = counted.get_mut(i).and_then(Option::take).unwrap_or((0, None));
                if let (Some(t), Some(local)) = (tally.as_mut(), local) {
                    for (k, lt) in local {
                        match tally_ix.get(&k) {
                            Some(&i) => {
                                let e = &mut t[i].1;
                                e.count += lt.count;
                                e.lines += lt.lines;
                                e.files += lt.files;
                            }
                            None => {
                                tally_ix.insert(k.clone(), t.len());
                                t.push((k, Tally { first: Some(rel.clone()), ..lt }));
                            }
                        }
                    }
                }
                match_ns += t_match.elapsed().as_nanos() as u64;
                if c == 0 {
                    continue;
                }
                let start = stream;
                stream += c;
                let ci = counts.len();
                counts.push(Count { file: rel.clone(), count: c, at: None });
                if counts_at {
                    need_at.push((rel.clone(), ci, None));
                }
                if output != "lines" {
                    continue;
                }
                let mut k = offset.saturating_sub(start);
                let mut shown_in_file = 0usize;
                let mut on_page = false;
                let mut win: Option<(usize, usize, usize)> = None;
                while k < c {
                    if !begun {
                        begun = true;
                    } else if in_page >= max_matches || (!on_page && files_in_page >= max_files) {
                        pg += 1;
                        in_page = 0;
                        files_in_page = 0;
                        shown_in_file = 0;
                        on_page = false;
                    }
                    if pg == page && page_start.is_none() {
                        page_start = Some(start + k);
                    }
                    if pg > page && page_end.is_none() {
                        page_end = Some(start + k);
                    }
                    if !on_page {
                        on_page = true;
                        files_in_page += 1;
                    }
                    let room = (max_matches.saturating_sub(in_page)).min(max_per_file.saturating_sub(shown_in_file));
                    let take = room.min(c - k);
                    if take == 0 {
                        break;
                    }
                    if pg == page {
                        win = Some((k, take, 0));
                    }
                    in_page += take;
                    shown_in_file += take;
                    k += take;
                    // Past the per-file cap the rest of this file is passed over on this page.
                    if shown_in_file >= max_per_file && k < c {
                        if pg == page {
                            if let Some(w) = win.as_mut() {
                                w.2 = c - k;
                            }
                        }
                        k = c;
                    }
                }
                let Some((skip, take, passed)) = win else { continue };
                let (ms, _) = match_text(got.text(), &matcher, &MatchOpts { before, after, skip, max_per_file: take });
                let shown = ms.len();
                for m in ms {
                    matches.push(json!({
                        "file": rel, "line": m.line, "col": m.col, "text": m.text,
                        "before": m.before, "after": m.after, "n": m.n,
                    }));
                }
                let mut row = Map::new();
                row.insert("file".into(), json!(rel));
                row.insert("count".into(), json!(c));
                row.insert("shown".into(), json!(shown));
                row.insert("at".into(), Value::Null); // (filled in below)
                if skip > 0 {
                    row.insert("from".into(), json!(skip));
                }
                if passed > 0 {
                    row.insert("passed".into(), json!(passed));
                }
                if counts_at {
                    if let Some(last) = need_at.last_mut() {
                        last.2 = Some(per_file.len());
                    }
                } else {
                    need_at.push((rel.clone(), ci, Some(per_file.len())));
                }
                per_file.push(Value::Object(row));
            }
            // `at` only for the files answered, in parallel, from the bytes this grep read (or the record's hash)
            let hashes = par_map(&need_at, |(rel, _, _)| texts.get(rel).and_then(Got::at));
            for ((_, ci, row), h) in need_at.drain(..).zip(hashes) {
                if let Some(Value::Object(r)) = row.and_then(|j| per_file.get_mut(j)) {
                    r.insert("at".into(), json!(h));
                }
                counts[ci].at = h;
            }
        }
        let total_lines = stream;
        let mut out = Map::new();
        out.insert("ok".into(), json!(true));
        out.insert("id".into(), json!(self.id));
        out.insert("pattern".into(), json!(matcher.source));
        out.insert("regex".into(), json!(matcher.regex));
        out.insert("ignoreCase".into(), json!(matcher.ignore_case));
        out.insert("output".into(), json!(output));

        let tail = |out: &mut Map<String, Value>, counts: &[Count], start_of: &[usize]| {
            let rows: Vec<Value> = counts
                .iter()
                .zip(start_of)
                .map(|(c, s)| json!({"file": c.file, "count": c.count, "start": s, "at": c.at}))
                .collect();
            out.insert("counts".into(), Value::Array(rows));
            out.insert("searched".into(), json!(universe_n));
            out.insert("candidates".into(), json!(rels.len()));
            out.insert("via".into(), json!(via));
            out.insert("indexed".into(), json!(ready));
            if let Some(l) = &lib_list {
                let mut lib = Map::new();
                lib.insert("paths".into(), json!(lib_roots_out));
                lib.insert("files".into(), json!(lib_files));
                lib.insert("truncated".into(), json!(l.get("truncated").and_then(Value::as_bool).unwrap_or(false)));
                lib.insert("cap".into(), json!(self.opts.library_files));
                if let Some(m) = str_vec(l.get("missing")).filter(|m| !m.is_empty()) {
                    lib.insert("missing".into(), json!(m));
                }
                out.insert("library".into(), Value::Object(lib));
            }
            out.insert("elapsedMs".into(), json!(t0.elapsed().as_millis() as u64));
            if timing {
                let tri = self.grep.last_tri.lock().unwrap_or_else(|e| e.into_inner()).take();
                out.insert("timing".into(), json!({
                    "universeMs": universe_ns as f64 / 1e6, "narrowMs": narrow_ns as f64 / 1e6, "readMs": read_ns as f64 / 1e6, "countMatchMs": match_ns as f64 / 1e6,
                    "bytesMatched": bytes_matched + scanned_bytes, "totalMs": t0.elapsed().as_secs_f64() * 1e3, "trigram": tri,
                }));
            }
        };
        // starts of each counted file (the stream index its first line has)
        let mut starts = Vec::with_capacity(counts.len());
        let mut acc = 0usize;
        for c in &counts {
            starts.push(acc);
            acc += c.count;
        }

        if output == "files" {
            let per = match max_files_opt {
                Some(m) => m,
                None => counts.len().max(1),
            };
            let from = offset.saturating_add((page - 1).saturating_mul(per));
            // (only the page's rows: `counts` below lists every file)
            let rows: Vec<Value> = counts.iter().skip(from).take(per).map(|c| json!({"file": c.file, "count": c.count, "shown": 0, "at": c.at})).collect();
            let shown = rows.len();
            let end = from + shown;
            out.insert("matches".into(), json!([]));
            out.insert("files".into(), Value::Array(rows));
            out.insert("total".into(), json!({"lines": total_lines, "files": counts.len()}));
            out.insert("page".into(), json!(page));
            out.insert("pages".into(), json!(counts.len().saturating_sub(offset).div_ceil(per)));
            out.insert("offset".into(), json!(from));
            out.insert("next".into(), if end < counts.len() { json!({"page": page.saturating_add(1), "offset": end}) } else { Value::Null });
            out.insert("truncated".into(), json!(shown < counts.len()));
            tail(&mut out, &counts, &starts);
            return Ok(Value::Object(out));
        }
        if let Some(mut all) = tally {
            all.sort_by(|(ka, a), (kb, b)| b.count.cmp(&a.count).then_with(|| cmp_js(ka, kb)));
            let from = offset.saturating_add((page - 1).saturating_mul(max_matches));
            let rows: Vec<Value> = all
                .iter()
                .skip(from)
                .take(max_matches)
                .map(|(k, t)| json!({"text": k, "count": t.count, "lines": t.lines, "files": t.files, "first": t.first}))
                .collect();
            let end = from + rows.len();
            let occurrences: usize = all.iter().map(|(_, t)| t.count).sum();
            out.insert("matches".into(), json!([]));
            out.insert(
                "distinct".into(),
                Value::Array(rows.clone()),
            );
            out.insert("files".into(), json!([]));
            out.insert(
                "total".into(),
                json!({"lines": total_lines, "files": counts.len(), "distinct": all.len(), "occurrences": occurrences}),
            );
            out.insert("page".into(), json!(page));
            out.insert("pages".into(), json!(all.len().saturating_sub(offset).div_ceil(max_matches)));
            out.insert("offset".into(), json!(from));
            out.insert("next".into(), if end < all.len() { json!({"page": page.saturating_add(1), "offset": end}) } else { Value::Null });
            out.insert("truncated".into(), json!(rows.len() < all.len()));
            tail(&mut out, &counts, &starts);
            return Ok(Value::Object(out));
        }
        let shown = matches.len();
        out.insert("matches".into(), Value::Array(matches));
        out.insert("files".into(), Value::Array(per_file));
        out.insert("total".into(), json!({"lines": total_lines, "files": counts.len()}));
        out.insert("page".into(), json!(page));
        out.insert("pages".into(), json!(if begun { pg } else { 0 }));
        out.insert("offset".into(), json!(page_start.unwrap_or_else(|| offset.max(total_lines))));
        out.insert("next".into(), match page_end {
            None => Value::Null,
            Some(e) => json!({"page": page.saturating_add(1), "offset": e}),
        });
        out.insert("truncated".into(), json!(shown < total_lines));
        tail(&mut out, &counts, &starts);
        Ok(Value::Object(out))
    }

    // ── api ─────────────────────────────────────────────────────────────

    /// The listing (`list_tree`) the caller just made: the next grep before the first walk uses it instead of listing.
    pub fn prelisted(&self, rows: Vec<super::scan::Row>) {
        *self.grep.prelisted.lock().unwrap_or_else(|e| e.into_inner()) = Some(rows);
    }

    pub fn grep(&self, pattern: &Value, o: &Value) -> Result<Value> {
        self.grep_all(pattern, o)
    }

    /// glob(pattern, { limit, offset })
    pub fn glob(&self, pattern: &Value, o: &Value) -> Result<Value> {
        let pats: Vec<String> = as_list(Some(pattern)).into_iter().filter_map(|p| p.as_str().filter(|s| !s.trim().is_empty()).map(String::from)).collect();
        if pats.is_empty() {
            return Ok(json!({"ok": false, "reason": "glob needs a pattern, e.g. \"src/**/*.js\" or \"*.test.js\""}));
        }
        let m = path_matcher(&pats, &[]).map_err(Error::msg)?;
        let ready = self.index_ready();
        // (file, size, lines, lang, indexed)
        let mut rows: Vec<(String, Value, Value, Value, bool)> = vec![];
        let opt_size = |s: u64| json!(s);
        if self.unindexed {
            let listed = self.list_library(&[String::new()], self.opts.library_files.max(1))?;
            for r in listed.get("rows").and_then(Value::as_array).cloned().unwrap_or_default() {
                let rel = row_str(&r, "rel");
                let lang = json!(lang_of(&rel));
                rows.push((rel, r.get("size").cloned().unwrap_or(Value::Null), Value::Null, lang, false));
            }
        } else if ready {
            self.ensure_open_files()?;
            let ix = self.read_ix();
            for f in ix.files.values() {
                let lines = json!(f.lines);
                rows.push((f.rel.clone(), opt_size(f.size), lines, json!(f.lang), f.indexed));
            }
        } else {
            if self.opts.warm_up {
                self.warm_up();
            }
            for r in self.list_tree(&|_: &str| {})? {
                let ind = is_textual(&r.path, Some(r.size));
                let lang = json!(lang_of(&r.path));
                rows.push((r.path.clone(), opt_size(r.size), Value::Null, lang, ind));
            }
        }
        rows.retain(|r| m.as_ref().map_or(true, |m| m.matches(&r.0)));
        rows.sort_by(|a, b| cmp_js(&a.0, &b.0));
        let total = rows.len();
        let num = |k: &str| o.get(k).map(js_number).filter(|n| *n > 0.0).map_or(0usize, |n| n.floor() as usize);
        let (off, n) = (num("offset"), num("limit"));
        let rows: Vec<_> = if off > 0 || n > 0 {
            rows.into_iter().skip(off).take(if n > 0 { n } else { usize::MAX }).collect()
        } else {
            rows
        };
        let truncated = off + rows.len() < total;
        let files: Vec<Value> = rows
            .into_iter()
            .map(|(file, size, lines, lang, indexed)| json!({"file": file, "size": size, "lines": lines, "lang": lang, "indexed": indexed}))
            .collect();
        Ok(json!({
            "ok": true,
            "id": self.id,
            "pattern": pats,
            "total": total,
            "offset": off,
            "truncated": truncated,
            "next": if truncated { json!(off + files.len()) } else { Value::Null },
            "via": if ready { "index" } else { "direct" },
            "files": files,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::scan::RefreshOpts;
    use super::super::{Caps, Workspace};
    use serde_json::{json, Value};
    use std::sync::Arc;

    /// The answer without what says how it was reached.
    fn answer(ws: &Workspace, pattern: &str, o: Value) -> Value {
        let mut r = ws.grep(&json!(pattern), &o).unwrap();
        for k in ["via", "candidates", "indexed", "elapsedMs", "timing"] {
            r.as_object_mut().unwrap().remove(k);
        }
        r
    }

    fn at_of(r: &Value, list: &str, file: &str) -> Value {
        r[list].as_array().unwrap().iter().find(|f| f["file"] == file).map_or(Value::Null, |f| f["at"].clone())
    }

    /// The direct scan (a workspace not indexed yet, on the local filesystem) answers as the indexed grep, its `at` is
    /// the SHA-1 of the bytes on disk (raw bytes for a file that is not valid UTF-8), a change on disk is seen at once,
    /// and `countsAt: false` leaves out only the `at` of files counted but not shown.
    #[test]
    fn direct_scan_answers_as_the_index() {
        let dir = std::env::temp_dir().join(format!("okcode-grep-direct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        for i in 0..1500 {
            let body = if i % 3 == 0 { format!("// needle {i}\nconst x{i} = 'Needle';\n") } else { format!("const y{i} = {i};\n") };
            std::fs::write(dir.join(format!("src/f{i:04}.ts")), body).unwrap();
        }
        std::fs::write(dir.join("src/latin1.ts"), b"// caf\xe9 needle\n").unwrap();
        std::fs::write(dir.join("src/nul.ts"), b"\x00needle\x00\n").unwrap();
        std::fs::write(dir.join("src/crlf.ts"), "// needle crlf\r\nconst NEEDLE = 1;\r\n\r\nneedle()\r\n").unwrap();
        std::fs::write(dir.join("src/bom.ts"), "\u{feff}needle first\r\nsecond needle\n").unwrap();
        // under and over the text size limit (512 kB): the second is not searched by either path
        std::fs::write(dir.join("src/big.ts"), "x".repeat(1000).repeat(500) + "\nneedle big\n").unwrap();
        std::fs::write(dir.join("src/huge.ts"), "x".repeat(1000).repeat(600) + "\nneedle huge\n").unwrap();
        let open = || {
            let fs = okcode_analysis::access::LocalFs::new(&dir).unwrap();
            Workspace::open("t", Arc::new(fs), Caps::LOCAL_FS, None, json!({ "warmUp": false, "textCacheMaxBytes": 4096 })).unwrap()
        };
        let cases = [
            ("needle", json!({})),
            ("needle", json!({ "maxMatches": 7, "page": 3 })),
            ("needle", json!({ "output": "files", "maxFiles": 10, "offset": 5 })),
            ("needle", json!({ "output": "matches" })),
            ("needle", json!({ "caseSensitive": true, "context": 1 })),
            ("x1\\d+", json!({ "regex": true, "maxPerFile": 1 })),
            ("nothing_here", json!({})),
            ("needle\\s*\\w*", json!({ "regex": true, "output": "matches" })),
            ("needle", json!({ "output": "matches", "caseSensitive": true })),
            ("needle", json!({ "glob": ["crlf.ts", "bom.ts", "big.ts", "huge.ts"], "context": 1 })),
            ("^$", json!({ "regex": true, "output": "files" })),
        ];
        let direct = open();
        assert!(!direct.index_ready());
        let before: Vec<Value> = cases.iter().map(|(p, o)| answer(&direct, p, o.clone())).collect();
        let r = direct.grep(&json!("needle"), &json!({})).unwrap();
        assert_eq!((r["indexed"].clone(), r["via"].clone()), (json!(false), json!("direct")));
        let indexed = open();
        indexed.refresh(RefreshOpts::default()).unwrap();
        assert!(indexed.index_ready());
        for ((p, o), b) in cases.iter().zip(&before) {
            assert_eq!(&answer(&indexed, p, o.clone()), b, "{p} {o}");
        }
        // every page, across the scan's chunk boundaries (files 0..1500, several chunks), with `countsAt: false`
        for (per, files) in [(7, Value::Null), (40, json!(3))] {
            let mut page = 1;
            loop {
                let o = json!({ "maxMatches": per, "maxFiles": files, "page": page, "countsAt": false });
                let d = answer(&direct, "needle", o.clone());
                assert_eq!(answer(&indexed, "needle", o), d, "page {page}");
                if d["next"].is_null() {
                    assert!(page > 30, "{page} pages");
                    break;
                }
                page += 1;
            }
        }
        assert_eq!(at_of(&answer(&direct, "needle", json!({})), "counts", "src/huge.ts"), Value::Null);
        assert!(at_of(&answer(&direct, "needle", json!({})), "counts", "src/big.ts").is_string());
        let sha = |rel: &str| json!(super::super::state::sha1_upper(&std::fs::read(dir.join(rel)).unwrap()));
        let all = json!({ "output": "files" });
        let r = answer(&direct, "needle", all.clone());
        for rel in ["src/f0000.ts", "src/latin1.ts", "src/nul.ts"] {
            assert_eq!(at_of(&r, "counts", rel), sha(rel), "{rel}");
        }
        // countsAt: false: the page's files keep their `at`, the counts do not carry one
        let r = answer(&direct, "needle", json!({ "maxMatches": 2, "countsAt": false }));
        let first = r["files"][0]["file"].as_str().unwrap().to_string();
        assert_eq!(at_of(&r, "files", &first), sha(&first));
        assert_eq!(at_of(&r, "counts", &first), sha(&first));
        assert_eq!(at_of(&r, "counts", "src/f1497.ts"), Value::Null);
        let full = answer(&direct, "needle", json!({ "maxMatches": 2 }));
        assert_eq!(r["files"], full["files"]);
        assert_eq!(r["total"], full["total"]);
        // changed, new and deleted files: seen at once by both paths
        std::fs::write(dir.join("src/f0000.ts"), "needle\nneedle\nneedle\n").unwrap();
        std::fs::write(dir.join("src/new.ts"), "needle new\n").unwrap();
        std::fs::remove_file(dir.join("src/f0003.ts")).unwrap();
        let d = answer(&direct, "needle", all.clone());
        assert_eq!(d["counts"].as_array().unwrap().iter().find(|f| f["file"] == "src/f0000.ts").unwrap()["count"], json!(3));
        assert_eq!(at_of(&d, "counts", "src/f0000.ts"), sha("src/f0000.ts"));
        assert_eq!(at_of(&d, "counts", "src/new.ts"), sha("src/new.ts"));
        assert_eq!(at_of(&d, "counts", "src/f0003.ts"), Value::Null);
        // (a long-lived workspace sees a new file by its walk: brought up to date here)
        indexed.refresh(RefreshOpts { force: true, ..Default::default() }).unwrap();
        assert_eq!(answer(&indexed, "needle", all), d);
        // a file gone between the listing and the read: passed over, no error
        let rows = direct.list_tree(&|_: &str| {}).unwrap();
        std::fs::remove_file(dir.join("src/f0006.ts")).unwrap();
        direct.prelisted(rows);
        let d = answer(&direct, "needle", json!({ "output": "files" }));
        assert_eq!(at_of(&d, "counts", "src/f0006.ts"), Value::Null);
        assert!(at_of(&d, "counts", "src/f0009.ts").is_string());
        let _ = direct.close();
        let _ = indexed.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
