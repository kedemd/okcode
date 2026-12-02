//! Malformed input never panics the per-file analysis, and the direct tree walks (Python, PHP, TypeScript/TSX) still
//! give what the query cursors give on it.
//!
//! Each source is cut at many byte offsets (also inside multibyte characters: the text is decoded lossily, as
//! indexing does) and mutated (bytes deleted, bytes inserted, NULs, lines duplicated or dropped); a few synthetic
//! inputs add deep nesting, a file at the size limit, empty and NUL-only files. Every variant goes through
//! `extract` (the whole per-file pipeline) on a thread with the indexing workers' stack size; for Python and PHP
//! the walk's `extract_for` is compared with `extract_for_by_queries`, for TypeScript/TSX (and JS, as the TSX
//! fallback reads it) the walk's matches with the cursor's (not on the synthetic inputs: on trees that deep a query
//! cursor takes minutes).
//!
//! `robustness_samples` runs on the sources under tests/robust/ (seconds). At scale:
//! `OKCODE_FUZZ_DIRS=<dir>[:<dir>…] OKCODE_FUZZ_N=200000 cargo test --release -p okcode-analysis --test robustness
//! -- --ignored --nocapture`. `OKCODE_FUZZ_SEED`; `OKCODE_FUZZ_EXTS=php,py` limits the languages; `OKCODE_FUZZ_THREADS`;
//! `OKCODE_FUZZ_OUT=<dir>` keeps the failing variants; `OKCODE_FUZZ_TRACE=1` times each variant (with OUT, each
//! thread's current variant is kept in `<dir>/inflight-*`: what a variant that never finishes was).
use okcode_analysis::treesitter::{extract_for, extract_for_by_queries, ts_matches};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};

/// The indexing workers' stack (okcode-core's scan pool).
const STACK: usize = 16 << 20;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }
}

thread_local! {
    static LAST_PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Panics are recorded (location and message) instead of printed.
fn quiet_panics() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let msg = info.payload().downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| info.payload().downcast_ref::<String>().cloned()).unwrap_or_default();
            let at = info.location().map_or(String::new(), |l| format!("{}:{}", l.file(), l.line()));
            LAST_PANIC.with(|p| *p.borrow_mut() = Some(format!("{at}: {msg}")));
        }));
    });
}

fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|_| LAST_PANIC.with(|p| p.borrow_mut().take()).unwrap_or_else(|| "panic".into()))
}

#[derive(Clone, Copy, PartialEq)]
enum Lang {
    Py,
    Php,
    Ts,
    Js,
}

fn lang_of(path: &Path) -> Option<Lang> {
    match path.extension()?.to_str()? {
        "py" => Some(Lang::Py),
        "php" | "phtml" => Some(Lang::Php),
        "ts" | "tsx" | "mts" | "cts" => Some(Lang::Ts),
        "js" | "jsx" | "mjs" | "cjs" => Some(Lang::Js),
        _ => None,
    }
}

/// What went wrong with one variant: a panic (by where) or a walk/cursor difference (by language).
#[derive(Default)]
struct Found {
    variants: AtomicUsize,
    compared: AtomicUsize,
    panics: Mutex<BTreeMap<String, (usize, String)>>,
    differs: Mutex<BTreeMap<String, (usize, String)>>,
}

impl Found {
    fn note(map: &Mutex<BTreeMap<String, (usize, String)>>, key: String, name: &str, text: &str, out: Option<&Path>) {
        let mut m = map.lock().unwrap();
        let e = m.entry(key).or_insert((0, name.to_string()));
        e.0 += 1;
        if let Some(dir) = out.filter(|_| e.0 <= 5) {
            let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '_' }).collect();
            let _ = std::fs::write(dir.join(format!("{}-{safe}", m.len())), text);
        }
    }
}

/// Run every check on one variant (`name` names it in reports; `path` picks the language).
fn check(found: &Found, path: &str, lang: Lang, name: &str, text: &str, out: Option<&Path>) {
    let n = found.variants.fetch_add(1, Ordering::Relaxed) + 1;
    if n % 10_000 == 0 {
        eprintln!("  {n} variants, {} panics, {} differ", found.panics.lock().unwrap().values().map(|v| v.0).sum::<usize>(), found.differs.lock().unwrap().values().map(|v| v.0).sum::<usize>());
    }
    let trace = std::env::var_os("OKCODE_FUZZ_TRACE").is_some();
    if trace {
        eprintln!("start {name}");
        // what each thread is on, kept when a variant never finishes
        if let Some(dir) = out {
            let _ = std::fs::write(dir.join(format!("inflight-{:?}", std::thread::current().id()).replace(['(', ')'], "")), text);
        }
    }
    let t0 = std::time::Instant::now();
    check_timed(found, path, lang, name, text, out);
    if trace {
        eprintln!("check {:>8.3}s {name}", t0.elapsed().as_secs_f64());
    }
}

fn check_timed(found: &Found, path: &str, lang: Lang, name: &str, text: &str, out: Option<&Path>) {
    match guarded(|| okcode_analysis::extract(path, Some(text))) {
        Err(p) => {
            Found::note(&found.panics, format!("extract: {p}"), name, text, out);
            return;
        }
        // extract catches a panic itself, and says so in the record
        Ok(v) if v["reason"].as_str().is_some_and(|r| r.starts_with("analysis failed")) => {
            Found::note(&found.panics, format!("extract: {}", v["reason"]), name, text, out);
            return;
        }
        Ok(_) => {}
    }
    // the synthetic inputs nest tens of thousands deep, where a query cursor takes minutes: `extract` only
    if name.contains("synthetic.") {
        return;
    }
    // the walks and cursors on a stack big enough for the source, as `extract` runs them
    okcode_analysis::js::deep::on_deep_stack(text, || compare(found, path, lang, name, text, out)).expect("a deep stack");
}

/// The walk against the query cursor on one variant.
fn compare(found: &Found, path: &str, lang: Lang, name: &str, text: &str, out: Option<&Path>) {
    match lang {
        Lang::Py | Lang::Php => {
            let id = if lang == Lang::Py { "python" } else { "php" };
            let walk = guarded(|| extract_for(id, path, text));
            let cursor = guarded(|| extract_for_by_queries(id, path, text));
            match (walk, cursor) {
                (Err(p), _) | (_, Err(p)) => Found::note(&found.panics, format!("{id}: {p}"), name, text, out),
                (Ok(w), Ok(Ok(c))) => {
                    found.compared.fetch_add(1, Ordering::Relaxed);
                    if w.as_ref().ok() != Some(&c) {
                        Found::note(&found.differs, id.to_string(), name, text, out);
                    }
                }
                (Ok(_), Ok(Err(_))) => {}
            }
        }
        Lang::Ts | Lang::Js => {
            let p = if lang == Lang::Js { "x.tsx" } else { path };
            let walk = guarded(|| ts_matches(p, text, true));
            let cursor = guarded(|| ts_matches(p, text, false));
            match (walk, cursor) {
                (Err(e), _) | (_, Err(e)) => Found::note(&found.panics, format!("ts: {e}"), name, text, out),
                (Ok(w), Ok(Ok(c))) => {
                    found.compared.fetch_add(1, Ordering::Relaxed);
                    if w.as_ref().ok() != Some(&c) {
                        Found::note(&found.differs, if p.ends_with('x') { "tsx" } else { "ts" }.into(), name, text, out);
                    }
                }
                (Ok(_), Ok(Err(_))) => {}
            }
        }
    }
}

/// The variants of one source: `cuts` truncations, `muts` mutations, each decoded lossily.
fn variants(bytes: &[u8], rng: &mut Rng, cuts: usize, muts: usize, mut each: impl FnMut(String, String)) {
    let decode = |b: &[u8]| okcode_analysis::text::text::decode(b).0;
    for _ in 0..cuts {
        let at = rng.below(bytes.len() + 1);
        each(format!("cut{at}"), decode(&bytes[..at]));
    }
    const JUNK: &[&[u8]] = &[b"\0", b"{", b"}", b"(", b")", b"[", b"]", b"\"", b"'", b"`", b"/*", b"*/", b"<?php", b"?>", b"\\", b";", b"\n", b"\xc3", b"\xe2\x82", b"\xf0\x9f\x98\x80", b"\xff", b"class ", b"def ", b"function ", b"=>", b"#", b"//", b"<", b">", b"$", b":", b"@", b"\r\n", b"\t"];
    for m in 0..muts {
        let mut b = bytes.to_vec();
        let kind = m % 4;
        let edits = 1 + rng.below(4);
        let mut desc = String::new();
        for _ in 0..edits {
            match kind {
                0 => {
                    // delete a short span
                    let at = rng.below(b.len() + 1);
                    let n = (1 + rng.below(16)).min(b.len() - at);
                    b.drain(at..at + n);
                    desc.push_str(&format!("d{at}+{n}"));
                }
                1 => {
                    // insert junk (or a random byte)
                    let at = rng.below(b.len() + 1);
                    let ins: Vec<u8> = if rng.below(4) == 0 { vec![rng.next() as u8] } else { JUNK[rng.below(JUNK.len())].to_vec() };
                    b.splice(at..at, ins);
                    desc.push_str(&format!("i{at}"));
                }
                _ => {
                    // duplicate (2) or drop (3) a line
                    let starts: Vec<usize> = std::iter::once(0).chain(b.iter().enumerate().filter(|(_, &c)| c == b'\n').map(|(i, _)| i + 1)).collect();
                    let l = rng.below(starts.len());
                    let (s, e) = (starts[l], starts.get(l + 1).copied().unwrap_or(b.len()));
                    if kind == 2 {
                        let line = b[s..e].to_vec();
                        let at = starts[rng.below(starts.len())].min(b.len());
                        b.splice(at..at, line);
                        desc.push_str(&format!("l{l}>{at}"));
                    } else {
                        b.drain(s..e);
                        desc.push_str(&format!("x{l}"));
                    }
                }
            }
        }
        // and sometimes cut it as well
        if rng.below(3) == 0 {
            let at = rng.below(b.len() + 1);
            b.truncate(at);
            desc.push_str(&format!("c{at}"));
        }
        each(format!("mut{m}-{desc}"), decode(&b));
    }
}

/// Inputs no corpus has: deep nesting in `limit` bytes, empty, NUL-only, one long line.
fn synthetic(lang: Lang, limit: usize) -> Vec<(String, String)> {
    let rep = |head: &str, open: &str, close: &str, n: usize| format!("{head}{}{}", open.repeat(n), close.repeat(n));
    let head = match lang {
        Lang::Php => "<?php\n",
        _ => "",
    };
    let deep = |open: &str, close: &str| {
        let n = (limit - head.len()) / (open.len() + close.len());
        rep(head, open, close, n)
    };
    // nested classes: every symbol's path holds its ancestors' names, so the output grows with the square of the
    // depth (64 KiB of them: ~30 MB of paths; at the size limit, gigabytes)
    let classes = |open: &str, close: &str| {
        let n = (limit.min(64 << 10) - head.len()) / (open.len() + close.len());
        rep(head, open, close, n)
    };
    let mut v = vec![
        ("empty".into(), String::new()),
        ("nul".into(), "\0".repeat(1000)),
        ("nul-head".into(), format!("{head}\0\0\0")),
        ("bom".into(), format!("\u{feff}{head}x")),
        ("long-line".into(), format!("{head}{}", "a".repeat(limit - head.len() - 1))),
        ("parens".into(), deep("(", ")")),
        ("brackets".into(), deep("[", "]")),
        ("parens-open".into(), format!("{head}{}", "(".repeat(limit - head.len()))),
        ("braces-open".into(), format!("{head}{}", "{".repeat(limit - head.len()))),
    ];
    match lang {
        Lang::Py => {
            v.push(("calls".into(), deep("f(", ")")));
            v.push(("indent".into(), (0..2000).map(|i| format!("{}if x:\n", " ".repeat(i))).collect::<String>()));
            v.push(("classes".into(), (0..2000).map(|i| format!("{}class C{i}(B):\n", " ".repeat(i))).collect::<String>()));
            v.push(("concat".into(), format!("x = {}1\n", "1 + ".repeat(limit / 4 - 4))));
        }
        Lang::Php => {
            v.push(("calls".into(), deep("f(", ")")));
            v.push(("closures".into(), deep("function(){", "}")));
            v.push(("concat".into(), format!("<?php $x = {}'a';", "'a' . ".repeat(limit / 7 - 4))));
            v.push(("classes".into(), classes("class A extends B { function f() { ", "} }")));
        }
        Lang::Ts | Lang::Js => {
            v.push(("calls".into(), deep("f(", ")")));
            v.push(("arrows".into(), deep("() => (", ")")));
            v.push(("objects".into(), deep("{a:", "}")));
            v.push(("classes".into(), classes("class A extends B { m() { ", "} }")));
            v.push(("concat".into(), format!("x = {}1;", "1 + ".repeat(limit / 4 - 4))));
            v.push(("jsx".into(), deep("<A>", "</A>")));
        }
    }
    v
}

fn ext(lang: Lang) -> &'static str {
    match lang {
        Lang::Py => "py",
        Lang::Php => "php",
        Lang::Ts => "ts",
        Lang::Js => "js",
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut es: Vec<_> = rd.flatten().collect();
    es.sort_by_key(|e| e.file_name());
    for e in es {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => {
                if e.file_name() != "node_modules" && e.file_name() != ".git" {
                    walk(&p, out)
                }
            }
            Ok(t) if t.is_file() && lang_of(&p).is_some() => out.push(p),
            _ => {}
        }
    }
}

/// `jobs` on `threads` threads with the workers' stack size.
fn run_all(jobs: Vec<Box<dyn FnOnce() + Send>>, threads: usize) {
    let jobs = Arc::new(Mutex::new(jobs));
    let hs: Vec<_> = (0..threads)
        .map(|_| {
            let jobs = jobs.clone();
            std::thread::Builder::new()
                .stack_size(STACK)
                .spawn(move || loop {
                    let Some(job) = jobs.lock().unwrap().pop() else { break };
                    job();
                })
                .unwrap()
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
}

fn report(found: &Found) -> String {
    let mut s = format!("{} variants, {} compared walk vs cursor\n", found.variants.load(Ordering::Relaxed), found.compared.load(Ordering::Relaxed));
    for (k, (n, ex)) in found.panics.lock().unwrap().iter() {
        s.push_str(&format!("  PANIC ×{n} {k}  (e.g. {ex})\n"));
    }
    for (k, (n, ex)) in found.differs.lock().unwrap().iter() {
        s.push_str(&format!("  differs ×{n} {k}  (e.g. {ex})\n"));
    }
    s
}

#[test]
fn robustness_samples() {
    quiet_panics();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/robust");
    let mut files = Vec::new();
    walk(&dir, &mut files);
    assert!(files.len() >= 4, "{}: sample sources missing", dir.display());
    let found = Arc::new(Found::default());
    let mut jobs: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
    for (fi, f) in files.iter().enumerate() {
        let lang = lang_of(f).unwrap();
        let bytes = std::fs::read(f).unwrap();
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        let path = format!("src/{name}");
        // every cut in the first 600 bytes (the whole start of a file, multibyte characters included), then random ones
        for at in (0..bytes.len().min(600)).step_by(3) {
            let (found, path, name) = (found.clone(), path.clone(), name.clone());
            let text = okcode_analysis::text::text::decode(&bytes[..at]).0;
            jobs.push(Box::new(move || check(&found, &path, lang, &format!("{name}:cut{at}"), &text, None)));
        }
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ fi as u64);
        variants(&bytes, &mut rng, 150, 150, |v, text| {
            let (found, path, name) = (found.clone(), path.clone(), name.clone());
            jobs.push(Box::new(move || check(&found, &path, lang, &format!("{name}:{v}"), &text, None)));
        });
    }
    for lang in [Lang::Py, Lang::Php, Lang::Ts, Lang::Js] {
        // 64 KiB: deep enough for any stack, small enough for a quick debug build (nested symbols make a quadratic
        // amount of output: `A.f.A.f…`)
        for (v, text) in synthetic(lang, 64 << 10) {
            let found = found.clone();
            let path = format!("src/synthetic.{}", ext(lang));
            jobs.push(Box::new(move || check(&found, &path, lang, &format!("{path}:{v}"), &text, None)));
        }
    }
    let threads = std::env::var("OKCODE_FUZZ_THREADS").ok().and_then(|n| n.parse().ok()).unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()).min(8));
    run_all(jobs, threads);
    let r = report(&found);
    eprint!("{r}");
    assert!(found.panics.lock().unwrap().is_empty(), "{r}");
    assert!(found.differs.lock().unwrap().is_empty(), "{r}");
}

#[test]
#[ignore]
fn fuzz_corpus() {
    let Ok(dirs) = std::env::var("OKCODE_FUZZ_DIRS") else { return };
    quiet_panics();
    let total: usize = std::env::var("OKCODE_FUZZ_N").ok().and_then(|n| n.parse().ok()).unwrap_or(20_000);
    let seed: u64 = std::env::var("OKCODE_FUZZ_SEED").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
    let exts: Option<Vec<String>> = std::env::var("OKCODE_FUZZ_EXTS").ok().map(|e| e.split(',').map(String::from).collect());
    let out = std::env::var("OKCODE_FUZZ_OUT").ok().map(PathBuf::from);
    if let Some(o) = &out {
        std::fs::create_dir_all(o).unwrap();
    }
    let mut files = Vec::new();
    for d in dirs.split(':') {
        walk(Path::new(d), &mut files);
    }
    files.retain(|f| exts.as_ref().is_none_or(|e| e.iter().any(|x| Some(ext(lang_of(f).unwrap())) == Some(x.as_str()))));
    files.retain(|f| std::fs::metadata(f).is_ok_and(|m| m.len() > 0 && m.len() <= okcode_analysis::TEXT_MAX));
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    // the same number of variants per language, spread over its files (sampled when there are more files than that)
    let mut by_lang: BTreeMap<&str, Vec<PathBuf>> = BTreeMap::new();
    for f in files {
        by_lang.entry(ext(lang_of(&f).unwrap())).or_default().push(f);
    }
    let per_lang = total / by_lang.len().max(1);
    let found = Arc::new(Found::default());
    let mut jobs: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
    for (l, fs) in &by_lang {
        // ~20 variants per file (12 cuts, 8 mutations)
        let want_files = (per_lang / 20).max(1);
        let mut pick: Vec<&PathBuf> = fs.iter().collect();
        for i in 0..pick.len() {
            let j = i + rng.below(pick.len() - i);
            pick.swap(i, j);
        }
        let n_files = want_files.min(pick.len());
        let per_file = per_lang / n_files.max(1);
        let (cuts, muts) = (per_file * 3 / 5, per_file - per_file * 3 / 5);
        eprintln!("{l}: {} files, {n_files} used, {per_file} variants each", fs.len());
        for f in &pick[..n_files] {
            let f = (*f).clone();
            let (found, out) = (found.clone(), out.clone());
            let s = rng.next();
            jobs.push(Box::new(move || {
                let lang = lang_of(&f).unwrap();
                let Ok(bytes) = std::fs::read(&f) else { return };
                let path = format!("src/{}", f.file_name().unwrap().to_string_lossy());
                let mut rng = Rng(s | 1);
                variants(&bytes, &mut rng, cuts, muts, |v, text| check(&found, &path, lang, &format!("{}:{v}", f.display()), &text, out.as_deref()));
            }));
        }
        let lang = lang_of(Path::new(&format!("x.{l}"))).unwrap();
        for (v, text) in synthetic(lang, okcode_analysis::TEXT_MAX as usize) {
            let (found, out) = (found.clone(), out.clone());
            let path = format!("src/synthetic.{l}");
            jobs.push(Box::new(move || check(&found, &path, lang, &format!("{path}:{v}"), &text, out.as_deref())));
        }
    }
    let threads: usize = std::env::var("OKCODE_FUZZ_THREADS").ok().and_then(|n| n.parse().ok()).unwrap_or(4);
    let t0 = std::time::Instant::now();
    run_all(jobs, threads);
    let r = report(&found);
    eprintln!("{r}in {:.0?}", t0.elapsed());
    assert!(found.panics.lock().unwrap().is_empty(), "{r}");
}
