//! Scan, freshness, cache and flush.
//!
//! sha1, OWN_TRANSIENT, DOT_PRUNE_RE, compileGitignore; ingestOne/drop (via state.rs), readMany,
//! ensureTexts, verify, resultSetCheck, movedOf, flagMoved, listTree, fullScan, refresh, ensureOpen,
//! doFlush, flush, scheduleFlush; api refresh, sync, flush, scanWarnings, stats, close.
//!
//! Concurrency: the API is sync. `refresh` serialises walks with a mutex + condvar. Persistence
//! runs on one flusher thread per workspace fed by a FIFO channel; the thread owns only
//! `Arc<Store>` and the batch it was handed, so it never touches the index. Outcomes of background
//! batches are parked in `FlushShared::results` and applied to the index (flushing / storeErrors)
//! by the next scan entry point (`settle_flushes`).
use super::state::{prepare_ingest, PendingOp};
use super::Workspace;
use crate::error::{Error, Result};
use crate::record::FileRecord;
use crate::store::{SaveOutcome, Store};
use okcode_analysis::access::{ListOpts, StatRow, PRUNE_DOT_DIRS};
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};

// ── pure helpers ────────────────────────────────────────────────────────

/// okcode's own transient files never become part of the graph.
pub(super) fn own_transient() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(^|/)\.okcode-tmp-|\.okcode-lock$").unwrap())
}

/// DOT_PRUNE_RE: the facades' fixed non-source dot-directory list, anywhere above a file.
pub(super) fn dot_prune() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        let alt: Vec<String> = PRUNE_DOT_DIRS.iter().map(|d| d.replace('.', "\\.")).collect();
        Regex::new(&format!("(^|/)({})/", alt.join("|"))).unwrap()
    })
}

/// The bounded parse pool: OKCODE_PARSE_THREADS, default min(4, available_parallelism).
fn parse_pool() -> &'static rayon::ThreadPool {
    static P: OnceLock<rayon::ThreadPool> = OnceLock::new();
    P.get_or_init(|| {
        let n = std::env::var("OKCODE_PARSE_THREADS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(4));
        let n = n.min(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(4)).min(64);
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            // QuickJS may use 4 MiB (rt.set_max_stack_size) and the extractors recurse: match the old
            // libuv threads (~8 MiB) or more, never rayon's 2 MiB default.
            .stack_size(16 << 20)
            .thread_name(|i| format!("okcode-parse-{i}"))
            .build()
            .or_else(|_| rayon::ThreadPoolBuilder::new().num_threads(1).stack_size(16 << 20).build())
            .expect("parse pool")
    })
}

fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

/// `String(err.message).slice(0, 300)`
fn clip(msg: &str) -> String {
    msg.chars().take(300).collect()
}

/// compileGitignore(text): the pragmatic gitignore subset (no `!`, no `**`, no classes).
/// A compiled `.gitignore`: a path is ignored when any line's pattern matches it.
pub struct Gitignore {
    /// Every line's pattern as one alternation (`(?:a)|(?:b)|…`): one search per path instead of one per line.
    any: Option<Regex>,
    /// Or, when that alternation does not compile, each line that does, on its own.
    matchers: Vec<Regex>,
}

impl Gitignore {
    pub fn compile(text: &str) -> Gitignore {
        let srcs = Self::sources(text);
        // Each source starts with an anchor (`^` or `(?:^|/)`), so as a group it parses as it does alone: the alternation
        // compiles only if every line does (a group nests one level deeper and the whole is at least as big as any line),
        // and it matches exactly where some line matches. If it does not compile, the lines go one by one, as before.
        if srcs.is_empty() {
            return Gitignore { any: None, matchers: Vec::new() };
        }
        let mut all = String::with_capacity(srcs.iter().map(|s| s.len() + 5).sum());
        for s in &srcs {
            if !all.is_empty() {
                all.push('|');
            }
            all.push_str("(?:");
            all.push_str(s);
            all.push(')');
        }
        if let Ok(re) = Regex::new(&all) {
            return Gitignore { any: Some(re), matchers: Vec::new() };
        }
        // DELIBERATE divergence: JS `new RegExp` would throw and fail the whole scan; a pattern the
        // engine cannot express is simply not excluded here.
        Gitignore { any: None, matchers: srcs.iter().filter_map(|s| Regex::new(s).ok()).collect() }
    }

    /// Each pattern line as a regex source, in order.
    fn sources(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for line in text.split('\n') {
            let l = line.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}');
            if l.is_empty() || l.starts_with('#') || l.starts_with('!') {
                continue;
            }
            let body = l.strip_suffix('/').unwrap_or(l);
            let anchored = body.contains('/');
            let stripped = body.strip_prefix('/').unwrap_or(body);
            let mut part = String::new();
            for c in stripped.chars() {
                match c {
                    '.' | '+' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\' => {
                        part.push('\\');
                        part.push(c);
                    }
                    '*' => part.push_str("[^/]*"),
                    _ => part.push(c),
                }
            }
            out.push(if anchored { format!("^{part}(?:/|$)") } else { format!("(?:^|/){part}(?:/|$)") });
        }
        out
    }

    pub fn matches(&self, rel: &str) -> bool {
        match &self.any {
            Some(re) => re.is_match(rel),
            None => self.matchers.iter().any(|re| re.is_match(rel)),
        }
    }
}

/// What analyzer versions are cached by: the part of the basename from its first dot, lowercased (None: no dot).
fn version_shape(path: &str) -> Option<std::borrow::Cow<'_, str>> {
    let base = path.rsplit('/').next().unwrap_or(path);
    let shape = &base[base.find('.')?..];
    Some(if shape.bytes().any(|b| b.is_ascii_uppercase()) { shape.to_ascii_lowercase().into() } else { shape.into() })
}

/// The analyser versions a walk's rows need (`Workspace::versions_of`): by shape, and by path for names without one.
#[derive(Default)]
struct Versions {
    shapes: HashMap<String, Option<String>>,
    names: HashMap<String, Option<String>>,
}

impl Versions {
    fn of(&self, path: &str) -> Option<&str> {
        match version_shape(path) {
            Some(k) => self.shapes.get(&*k),
            None => self.names.get(path),
        }
        .and_then(|v| v.as_deref())
    }

    /// A row whose (size, mtime) did not move still goes again when the rules moved under it: textual now and not
    /// indexed before (or the other way round), or its analyser's version is not the one its record was made with.
    fn restale(&self, path: &str, wants_text: bool, indexed: bool, version: Option<&str>) -> bool {
        wants_text != indexed || (wants_text && self.of(path).is_some_and(|v| !v.is_empty() && version != Some(v)))
    }
}

// ── scan state ──────────────────────────────────────────────────────────

struct Batch {
    saves: Vec<FileRecord>,
    removals: Vec<String>,
    packages: Vec<Value>,
    done: Option<mpsc::Sender<Settled>>,
    /// order in which batches were gathered
    seq: u64,
    /// flusher-side request: gather what is pending now (coalesced scheduleFlush)
    wake: bool,
}

/// What a store write came to, to be applied to the index by whoever drains it.
struct Settled {
    /// saves' rels then removals (JS `batch`)
    rels: Vec<String>,
    n_saves: usize,
    n_removals: usize,
    outcome: Option<SaveOutcome>,
    seq: u64,
}

#[derive(Default)]
struct FlushShared {
    results: Mutex<Vec<Settled>>,
    seq: AtomicU64,
    /// a scheduleFlush wake-up is queued (JS `flushTimer`)
    requested: AtomicBool,
}

#[derive(Default)]
pub(super) struct ScanFlags {
    /// the open-time walk has been started (JS `opened`)
    pub(super) opened: bool,
    /// a walk is running (JS `scanning`)
    pub(super) scanning: bool,
}

/// Scan state: the in-flight scan, `opened`, the flusher thread.
#[derive(Default)]
pub struct ScanState {
    pub(super) flags: Mutex<ScanFlags>,
    pub(super) cv: Condvar,
    flush: Arc<FlushShared>,
    flusher: Mutex<Option<mpsc::Sender<Batch>>>,
    flusher_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// set by close() after its last flush
    flush_closed: std::sync::atomic::AtomicBool,
    /// cache of analyzerVersionFor per path shape, for the host analysers' generation it holds
    versions: Mutex<(u64, HashMap<String, Option<String>>)>,
    /// Weak handle to the owning workspace, set once by `Workspace::open` (mod.rs).
    /// Without it warm_up and coalesced scheduleFlush degrade (no background walk; immediate gather).
    pub weak: Arc<OnceLock<Weak<Workspace>>>,
}

/// Clears `scanning` (and `opened` on failure) however the walk ends.
struct ScanGuard<'a> {
    ws: &'a Workspace,
    ok: bool,
}
impl Drop for ScanGuard<'_> {
    fn drop(&mut self) {
        let mut f = self.ws.scan.flags.lock().unwrap_or_else(|e| e.into_inner());
        f.scanning = false;
        if !self.ok {
            f.opened = false; // the next use tries again
        }
        self.ws.scan.cv.notify_all();
    }
}

fn flusher_loop(store: Arc<Store>, shared: Arc<FlushShared>, ws: Arc<OnceLock<Weak<Workspace>>>, rx: mpsc::Receiver<Batch>) {
    for b in rx {
        if b.wake {
            // one transaction per burst: clear the flag first so later schedules queue a new wake-up
            shared.requested.store(false, Ordering::SeqCst);
            let Some(w) = ws.get().and_then(|w| w.upgrade()) else { continue };
            let Some(nb) = w.gather_batch(None) else { continue };
            drop(w);
            flush_one(&store, &shared, nb);
        } else {
            flush_one(&store, &shared, b);
        }
    }
}

fn flush_one(store: &Arc<Store>, shared: &Arc<FlushShared>, b: Batch) {
    let n_saves = b.saves.len();
    let n_removals = b.removals.len();
    let rels: Vec<String> = b.saves.iter().map(|f| f.rel.clone()).chain(b.removals.iter().cloned()).collect();
    if !b.packages.is_empty() {
        // ordered with saveFiles on this FIFO, off the read path (JS: inside doFlush)
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.save_packages(&b.packages)));
    }
    let outcome = if n_saves + n_removals == 0 {
        None
    } else {
        // The store is a cache; a failed (or panicking) write is a cold start, not a crash.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.save_files(&b.saves, &b.removals))).ok().and_then(|r| r.ok())
    };
    let s = Settled { rels, n_saves, n_removals, outcome, seq: b.seq };
    match b.done {
        Some(tx) => {
            let _ = tx.send(s);
        }
        None => shared.results.lock().unwrap_or_else(|e| e.into_inner()).push(s),
    }
}

// ── option / result types ───────────────────────────────────────────────

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RefreshOpts {
    pub force: bool,
    pub rewrite: bool,
    pub sync: bool,
    pub rehash: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SyncOpts {
    pub force: bool,
    /// also bring the call graph up to date (while the content indexes are built)
    pub call_graph: bool,
}

/// verify() → `{ checked, changed, gone, unverified? }`
#[derive(Clone, Debug, Default)]
pub struct VerifyOut {
    pub checked: usize,
    pub changed: Vec<String>,
    pub gone: Vec<String>,
    /// the facade could not be reached (best-effort mode)
    pub unverified: bool,
}

/// A facade list row (path, size, mtime).
#[derive(Clone, Debug)]
pub struct Row {
    pub path: String,
    pub size: u64,
    pub mtime: Option<f64>,
    pub hash: Option<String>,
}

/// What fullScan needs to remember about the row this index already holds.
struct Prior {
    size: u64,
    mtime: Option<f64>,
    hash: Option<String>,
    indexed: bool,
    analyzer_version: Option<String>,
}

impl Workspace {
    // ── small helpers ────────────────────────────────────────────────────

    fn stat_map(&self, paths: &[String], hash: bool) -> std::result::Result<HashMap<String, StatRow>, String> {
        Ok(self.access.stat(paths, hash)?.into_iter().collect())
    }

    /// analyzerVersionFor(path), cached by path shape (the part after the first dot of the basename).
    fn analyzer_version(&self, path: &str) -> Option<String> {
        self.with_analyzer_version(path, |v| v.map(String::from))
    }

    /// `f(analyzer_version(path))` without a copy of the version (`f` runs under the cache's lock when it is cached).
    fn with_analyzer_version<R>(&self, path: &str, f: impl FnOnce(Option<&str>) -> R) -> R {
        let Some(lower) = version_shape(path) else { return f(crate::host_analysis::analyzer_version_for(path).as_deref()) };
        let generation = crate::host_analysis::generation();
        {
            let c = self.scan.versions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(v) = (c.0 == generation).then(|| c.1.get(&*lower)).flatten() {
                return f(v.as_deref());
            }
        }
        let v = crate::host_analysis::analyzer_version_for(path);
        let r = f(v.as_deref());
        let mut c = self.scan.versions.lock().unwrap_or_else(|e| e.into_inner());
        if c.0 != generation {
            *c = (generation, HashMap::new());
        }
        c.1.insert(lower.into_owned(), v);
        r
    }

    /// The analyser versions of every path shape (and of every name without one) in `rows`, read here: on this
    /// thread and holding no lock, as a host's `analyzerVersionFor` may be a round trip to the JS thread. Shapes are
    /// cached across walks (`with_analyzer_version`); names without a dot once per walk.
    fn versions_of(&self, rows: &[Row]) -> Versions {
        let mut v = Versions::default();
        for row in rows {
            match version_shape(&row.path) {
                Some(k) => {
                    if !v.shapes.contains_key(&*k) {
                        let got = self.analyzer_version(&row.path);
                        v.shapes.insert(k.into_owned(), got);
                    }
                }
                None => {
                    if !v.names.contains_key(&row.path) {
                        v.names.insert(row.path.clone(), crate::host_analysis::analyzer_version_for(&row.path));
                    }
                }
            }
        }
        v
    }

    fn warn_into_index(&self, rel: &str, reason: &str) {
        self.write_ix().scan_warnings.insert(rel.to_string(), clip(reason));
    }

    // ── ingest (lock-free parse, then install under the lock) ────────────

    /// ingestOne(row, buf) → the installed record's rel; marks pending when a store is attached.
    pub fn ingest_one(&self, row: &Row, buf: Option<&[u8]>) -> String {
        let (rec, text) = prepare_ingest(&row.path, row.size, row.mtime, row.hash.clone(), buf);
        let rel = rec.rel.clone();
        self.write_ix().install(rec, text);
        rel
    }

    /// drop(rel)
    pub fn drop_file(&self, rel: &str) -> bool {
        self.write_ix().drop_file(rel)
    }

    /// readMany(rels, sizeOf, { onFileError }) — bounded batches; with `on_file_error`, a refused
    /// batch is retried file by file.
    pub fn read_many(
        &self,
        rels: &[String],
        size_of: &dyn Fn(&str) -> u64,
        on_file_error: Option<&dyn Fn(&str, &str)>,
    ) -> Result<HashMap<String, Vec<u8>>> {
        let mut out: HashMap<String, Vec<u8>> = HashMap::new();
        let mut batch: Vec<String> = Vec::new();
        let mut bytes: u64 = 0;
        let files_cap = self.opts.read_batch_files;
        let bytes_cap = self.opts.read_batch_bytes as u64;
        let mut go = |batch: &mut Vec<String>, bytes: &mut u64| -> Result<()> {
            if batch.is_empty() {
                return Ok(());
            }
            let cur = std::mem::take(batch);
            *bytes = 0;
            match self.access.read(&cur) {
                Ok(got) => out.extend(got),
                Err(err) => {
                    let Some(on_err) = on_file_error else { return Err(Error::msg(err)) };
                    let mut got: Vec<(String, Vec<u8>)> = Vec::new();
                    let mut failed: Vec<(String, String)> = Vec::new();
                    for rel in &cur {
                        match self.access.read(std::slice::from_ref(rel)) {
                            Ok(g) => got.extend(g),
                            Err(e) => failed.push((rel.clone(), e)),
                        }
                    }
                    if failed.len() == cur.len() {
                        return Err(Error::msg(err));
                    }
                    for (rel, e) in &failed {
                        on_err(rel, e);
                    }
                    out.extend(got);
                }
            }
            Ok(())
        };
        for rel in rels {
            batch.push(rel.clone());
            bytes += size_of(rel);
            if batch.len() >= files_cap || bytes >= bytes_cap {
                go(&mut batch, &mut bytes)?;
            }
        }
        go(&mut batch, &mut bytes)?;
        Ok(out)
    }

    /// The byte budget of one text batch: half the text cache, so a whole batch stays cached while
    /// it is used, and never more than that is read at once.
    fn text_batch_bytes(&self) -> u64 {
        ((self.opts.text_cache_max_bytes / 2) as u64).max(1 << 20)
    }

    /// `rels` cut into batches of at most `text_batch_bytes` by recorded size (at least one file each).
    fn text_batches(&self, rels: &[String]) -> Vec<Vec<String>> {
        let cap = self.text_batch_bytes();
        let ix = self.read_ix();
        let mut out: Vec<Vec<String>> = Vec::new();
        let mut cur: Vec<String> = Vec::new();
        let mut bytes = 0u64;
        for rel in rels {
            let size = ix.files.get(rel).map_or(0, |f| f.size);
            if !cur.is_empty() && bytes + size > cap {
                out.push(std::mem::take(&mut cur));
                bytes = 0;
            }
            bytes += size;
            cur.push(rel.clone());
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    }

    /// The current text of each of `rels`, handed to `f` with its record, batch by batch: a batch
    /// is verified (`verify`) or brought into the cache (`ensure_texts`), visited while it is still
    /// cached, and left to the LRU. Memory stays at the text cache plus one batch whatever the size
    /// of the list, and no file is skipped because an earlier one pushed it out of the cache.
    /// `f` runs under the index read lock: it must not touch the workspace. It returns false to stop.
    pub fn each_text(&self, rels: &[String], verify: bool, f: &mut dyn FnMut(&FileRecord, &str) -> bool) -> Result<()> {
        for batch in self.text_batches(rels) {
            // What the batch already has in the cache becomes the most recent, so loading the rest
            // of the batch evicts other files first.
            {
                let mut ix = self.write_ix();
                for rel in &batch {
                    ix.touch_content(rel);
                }
            }
            if verify {
                self.verify(&batch, false)?;
            } else {
                self.ensure_texts(&batch)?;
            }
            let mut missed: Vec<String> = Vec::new();
            {
                let ix = self.read_ix();
                for rel in &batch {
                    let Some(rec) = ix.files.get(rel) else { continue };
                    match rec.content.as_deref() {
                        Some(text) => {
                            if !f(rec, text) {
                                return Ok(());
                            }
                        }
                        None if rec.indexed => missed.push(rel.clone()),
                        None => {}
                    }
                }
            }
            // Pushed out anyway (a file bigger than the batch budget, a concurrent reader): one at a time.
            for rel in missed {
                self.ensure_texts(std::slice::from_ref(&rel))?;
                let ix = self.read_ix();
                if let Some((rec, text)) = ix.files.get(&rel).and_then(|r| r.content.as_deref().map(|t| (r, t))) {
                    if !f(rec, text) {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    /// ensureTexts(list): make sure these records carry their text (re-ingest what moved, drop what
    /// vanished). Read in bounded batches: a long list never has all its bytes in memory at once.
    pub fn ensure_texts(&self, rels: &[String]) -> Result<()> {
        let batches = self.text_batches(rels);
        if batches.len() > 1 {
            for b in batches {
                self.ensure_texts_batch(&b)?;
            }
            return Ok(());
        }
        self.ensure_texts_batch(rels)
    }

    fn ensure_texts_batch(&self, rels: &[String]) -> Result<()> {
        let mut seen = HashSet::new();
        // (rel, recorded hash)
        let mut need: Vec<(String, Option<String>)> = Vec::new();
        let mut sizes: HashMap<String, u64> = HashMap::new();
        {
            let ix = self.read_ix();
            for rel in rels {
                if !seen.insert(rel.as_str()) {
                    continue;
                }
                if let Some(f) = ix.files.get(rel) {
                    if f.content.is_none() && f.indexed && !okcode_analysis::is_secret(rel) {
                        need.push((rel.clone(), f.hash.clone()));
                        sizes.insert(rel.clone(), f.size);
                    }
                }
            }
        }
        if need.is_empty() {
            return Ok(());
        }
        let rels_needed: Vec<String> = need.iter().map(|(r, _)| r.clone()).collect();
        let got = self.read_many(&rels_needed, &|p| sizes.get(p).copied().unwrap_or(0), None)?;
        // Hashed, and decoded where unchanged, in parallel on the leaf pool (not rayon's global pool: see par_map).
        // None = gone; Some((hash, None)) = changed; Some((hash, Some(text, lossless))) = as recorded.
        let checked = okcode_analysis::access::common::par_map(&need, |(rel, recorded)| {
            let buf = got.get(rel)?;
            let h = crate::workspace::state::sha1_upper(buf);
            let text = (recorded.as_deref() == Some(h.as_str())).then(|| {
                let (text, lossless) = okcode_analysis::text::text::decode(buf);
                (Arc::<str>::from(text), lossless)
            });
            Some((h, text))
        });
        let mut gone: Vec<&str> = Vec::new();
        let mut moved: Vec<&str> = Vec::new();
        {
            let mut ix = self.write_ix();
            for ((rel, _), c) in need.iter().zip(checked) {
                let Some((h, text)) = c else {
                    gone.push(rel);
                    continue;
                };
                // (as the record says now: it may have moved on since the hash was snapshot)
                if !ix.files.get(rel).is_some_and(|f| f.hash.as_deref() == Some(h.as_str())) {
                    moved.push(rel);
                    continue;
                }
                let (text, lossless) = text.unwrap_or_else(|| {
                    let (t, l) = okcode_analysis::text::text::decode(&got[rel]);
                    (Arc::from(t), l)
                });
                ix.cache_content(rel, text);
                if let Some(cur) = ix.files.get_mut(rel) {
                    cur.lossless = lossless;
                }
            }
        }
        for rel in gone {
            self.drop_file(rel); // JS schedules a flush only after a re-ingest
        }
        let changed = !moved.is_empty();
        for rel in moved {
            let buf = &got[rel];
            // mtime unknown for these bytes: None makes the next verify re-check
            // rather than trust a pairing it never observed.
            self.ingest_one(&Row { path: rel.to_string(), size: buf.len() as u64, mtime: None, hash: None }, Some(buf));
        }
        if changed {
            self.schedule_flush();
        }
        Ok(())
    }

    /// verify(paths, { strict }) — verify-on-read (stat first, read only what moved).
    pub fn verify(&self, paths: &[String], strict: bool) -> Result<VerifyOut> {
        let mut seen = HashSet::new();
        let want: Vec<String> = paths.iter().filter(|p| !p.is_empty() && seen.insert(p.as_str())).cloned().collect();
        if want.is_empty() {
            return Ok(VerifyOut::default());
        }
        // A long list is verified in bounded batches: what moved is read a batch at a time.
        let batches = self.text_batches(&want);
        if batches.len() > 1 {
            let mut all = VerifyOut::default();
            for b in batches {
                let r = self.verify_batch(b, strict)?;
                all.checked += r.checked;
                all.changed.extend(r.changed);
                all.gone.extend(r.gone);
                all.unverified |= r.unverified;
            }
            return Ok(all);
        }
        self.verify_batch(want, strict)
    }

    fn verify_batch(&self, want: Vec<String>, strict: bool) -> Result<VerifyOut> {
        self.settle_flushes();
        let fail = |err: String, partial: VerifyOut| -> Result<VerifyOut> {
            if strict {
                Err(Error::msg(format!("could not verify against the files: {err}")))
            } else {
                Ok(VerifyOut { unverified: true, ..partial })
            }
        };
        // This call's own check just stat-ed every recorded file: what is recorded is what is there.
        let recorded: Option<HashMap<String, StatRow>> = self.just_checked().then(|| {
            let ix = self.read_ix();
            // (a record of no known mtime, or none at all, is asked about after all)
            want.iter().map(|p| ix.files.get(p).and_then(|f| Some((p.clone(), StatRow::Found { size: f.size, mtime: f.mtime?, hash: None })))).collect::<Option<_>>()
        }).flatten();
        let lite = if let Some(r) = recorded {
            r
        } else {
            match self.stat_map(&want, false) {
                Ok(l) => l,
                Err(e) => return fail(e, VerifyOut::default()),
            }
        };
        let mut gone: Vec<String> = Vec::new();
        let mut changed: Vec<String> = Vec::new();
        let mut need_hash: Vec<(String, u64, f64)> = Vec::new();
        let mut need_read: Vec<(String, u64, f64)> = Vec::new();
        {
            let mut ix = self.write_ix();
            for p in &want {
                let (size, mtime) = match lite.get(p) {
                    Some(StatRow::Found { size, mtime, .. }) => (*size, *mtime),
                    _ => {
                        if ix.drop_file(p) {
                            gone.push(p.clone());
                        }
                        continue;
                    }
                };
                let textual = okcode_analysis::is_textual(p, Some(size));
                if let Some(prior) = ix.files.get(p) {
                    if prior.size == size
                        && prior.mtime == Some(mtime)
                        && (if textual { prior.content.is_some() } else { !prior.indexed })
                    {
                        continue;
                    }
                }
                if textual { &mut need_read } else { &mut need_hash }.push((p.clone(), size, mtime));
            }
        }
        if !need_hash.is_empty() {
            let ps: Vec<String> = need_hash.iter().map(|x| x.0.clone()).collect();
            let hashed = match self.stat_map(&ps, true) {
                Ok(h) => h,
                Err(e) => return fail(e, VerifyOut { checked: want.len(), changed, gone, unverified: false }),
            };
            for (p, _, _) in &need_hash {
                let (size, mtime, hash) = match hashed.get(p) {
                    Some(StatRow::Found { size, mtime, hash }) => (*size, *mtime, hash.clone()),
                    _ => {
                        if self.drop_file(p) {
                            gone.push(p.clone());
                        }
                        continue;
                    }
                };
                {
                    let mut ix = self.write_ix();
                    if let Some(prior) = ix.files.get_mut(p) {
                        if prior.hash == hash && !prior.indexed {
                            prior.size = size;
                            prior.mtime = Some(mtime);
                            continue;
                        }
                    }
                }
                self.ingest_one(&Row { path: p.clone(), size, mtime: Some(mtime), hash }, None);
                changed.push(p.clone());
            }
        }
        if !need_read.is_empty() {
            let ps: Vec<String> = need_read.iter().map(|x| x.0.clone()).collect();
            let sizes: HashMap<&str, u64> = need_read.iter().map(|x| (x.0.as_str(), x.1)).collect();
            let bufs = match self.read_many(&ps, &|p| sizes.get(p).copied().unwrap_or(0), None) {
                Ok(b) => b,
                Err(e) => return fail(e.message, VerifyOut { checked: want.len(), changed, gone, unverified: false }),
            };
            // Hashed, and decoded where the bytes are as recorded, in parallel on the leaf pool.
            let recorded: Vec<Option<String>> = {
                let ix = self.read_ix();
                need_read.iter().map(|(p, _, _)| ix.files.get(p).filter(|r| r.indexed).and_then(|r| r.hash.clone())).collect()
            };
            let pre = okcode_analysis::access::common::par_map(&need_read.iter().zip(&recorded).collect::<Vec<_>>(), |((p, _, _), rec)| {
                let buf = bufs.get(p)?;
                let h = crate::workspace::state::sha1_upper(buf);
                let text = (rec.as_deref() == Some(h.as_str())).then(|| okcode_analysis::text::text::decode(buf));
                Some((h, text))
            });
            for ((p, size, mtime), pre) in need_read.iter().zip(pre) {
                let (Some(buf), Some((h, text))) = (bufs.get(p), pre) else {
                    // Vanished between the stat and the read, or unreadable: nothing to quote.
                    if self.drop_file(p) {
                        gone.push(p.clone());
                    }
                    continue;
                };
                let same = self.read_ix().files.get(p).map(|r| r.hash.as_deref() == Some(h.as_str()) && r.indexed).unwrap_or(false);
                if same {
                    let (text, lossless) = text.unwrap_or_else(|| okcode_analysis::text::text::decode(buf));
                    let mut ix = self.write_ix();
                    ix.cache_content(p, Arc::from(text));
                    if let Some(prior) = ix.files.get_mut(p) {
                        prior.lossless = lossless;
                        prior.size = *size;
                        prior.mtime = Some(*mtime);
                    }
                    continue;
                }
                self.ingest_one(&Row { path: p.clone(), size: *size, mtime: Some(*mtime), hash: None }, Some(buf));
                changed.push(p.clone());
            }
        }
        if !changed.is_empty() || !gone.is_empty() {
            self.schedule_flush();
        }
        Ok(VerifyOut { checked: want.len(), changed, gone, unverified: false })
    }

    /// resultSetCheck(paths) → `{ changed, unverified? }`
    pub fn result_set_check(&self, paths: &[String]) -> Result<Value> {
        let mut seen = HashSet::new();
        let want: Vec<String> = paths.iter().filter(|p| !p.is_empty() && seen.insert(p.as_str())).cloned().collect();
        if want.is_empty() {
            return Ok(json!({"changed": false}));
        }
        let Some(moved) = self.moved_of_list(&want) else { return Ok(json!({"changed": false, "unverified": true})) };
        if moved.is_empty() {
            return Ok(json!({"changed": false}));
        }
        let r = self.verify(&moved, false)?;
        Ok(json!({"changed": !r.changed.is_empty() || !r.gone.is_empty()}))
    }

    /// movedOf as a list; None = the facade could not be reached.
    pub fn moved_of_list(&self, want: &[String]) -> Option<Vec<String>> {
        if self.just_checked() {
            return Some(vec![]);
        }
        let lite = self.stat_map(want, false).ok()?;
        let ix = self.read_ix();
        Some(
            want.iter()
                .filter(|p| match lite.get(*p) {
                    Some(StatRow::Found { size, mtime, .. }) => match ix.files.get(*p) {
                        Some(prior) => prior.size != *size || prior.mtime != Some(*mtime),
                        None => true,
                    },
                    _ => true,
                })
                .cloned()
                .collect(),
        )
    }

    /// movedOf(want) → array of paths, or null when the facade could not be reached.
    pub fn moved_of(&self, want: &[String]) -> Result<Value> {
        Ok(match self.moved_of_list(want) {
            Some(v) => json!(v),
            None => Value::Null,
        })
    }

    /// flagMoved(rows): mark listing rows (`{ file }`) that moved (`moved`), vanished (`gone`) or could
    /// not be checked (`unverified`). One metadata stat; nothing read or re-ingested.
    pub fn flag_moved(&self, mut rows: Value) -> Result<Value> {
        let Some(arr) = rows.as_array_mut() else { return Ok(rows) };
        if arr.is_empty() {
            return Ok(rows);
        }
        let files: Vec<String> = arr.iter().map(|r| r.get("file").and_then(Value::as_str).unwrap_or("").to_string()).collect();
        let lite = match self.stat_map(&files, false) {
            Ok(l) => l,
            Err(_) => {
                for r in arr.iter_mut() {
                    if let Some(o) = r.as_object_mut() {
                        o.insert("unverified".into(), json!(true));
                    }
                }
                return Ok(rows);
            }
        };
        let ix = self.read_ix();
        for (r, f) in arr.iter_mut().zip(&files) {
            let Some(o) = r.as_object_mut() else { continue };
            match lite.get(f) {
                Some(StatRow::Found { size, mtime, .. }) => {
                    let moved = match ix.files.get(f) {
                        Some(prior) => prior.size != *size || prior.mtime != Some(*mtime),
                        None => true,
                    };
                    if moved {
                        o.insert("moved".into(), json!(true));
                    }
                }
                _ => {
                    o.insert("gone".into(), json!(true));
                }
            }
        }
        drop(ix);
        Ok(rows)
    }

    /// listTree(warn) — the facade walk with skip/dot-prune/gitignore/own-transient filters
    /// (`warn` gets the rel of each file the facade cannot address).
    pub fn list_tree(&self, warn: &dyn Fn(&str)) -> Result<Vec<Row>> {
        self.list_tree_with(&|rel, _| warn(rel))
    }

    /// listTree with the reason: `warn(rel, why)`.
    pub fn list_tree_with(&self, warn: &dyn Fn(&str, &str)) -> Result<Vec<Row>> {
        let mut lo = ListOpts::default();
        if let Some(skip) = &self.opts.skip {
            lo.skip = skip.clone();
        }
        let listed = match self.fresh_list(&lo.skip) {
            Some(rows) => rows,
            None => self.access.list(&lo).map_err(Error::msg)?.rows,
        };
        crate::trace_mark("walk: listed");
        let gi_text = match self.access.read(&[".gitignore".to_string()]) {
            Ok(got) => got.into_iter().find(|(p, _)| p == ".gitignore").map(|(_, b)| String::from_utf8_lossy(&b).into_owned()),
            Err(_) => None,
        };
        let gitignored = Gitignore::compile(gi_text.as_deref().unwrap_or(""));
        self.fresh_listed(gi_text.as_deref(), &gitignored);
        crate::trace_mark("walk: dirs recorded");
        // (in parallel on the leaf pool, a chunk per job, in order; the warnings after, in order. A facade whose
        // checkPath waits on its host is asked on this thread, after the filters.)
        let access = &self.access;
        let leaf_check = access.check_path_is_leaf();
        let keep = |r: &okcode_analysis::access::FileRow| -> Option<std::result::Result<(), String>> {
            if dot_prune().is_match(&r.path) || own_transient().is_match(&r.path) || gitignored.matches(&r.path) {
                return None;
            }
            // A name the facade cannot address is skipped with a warning before it can reach a
            // batched stat or read and fail every other file with it.
            Some(if leaf_check { access.check_path(&r.path).map(|_| ()) } else { Ok(()) })
        };
        let chunks: Vec<&[okcode_analysis::access::FileRow]> = listed.chunks(1024).collect();
        let kept = okcode_analysis::access::common::par_map(&chunks, |c| c.iter().map(keep).collect::<Vec<_>>());
        let mut out = Vec::with_capacity(listed.len());
        for (r, k) in listed.into_iter().zip(kept.into_iter().flatten()) {
            let k = match k {
                Some(Ok(())) if !leaf_check => Some(access.check_path(&r.path).map(|_| ())),
                k => k,
            };
            match k {
                None => {}
                Some(Ok(())) => out.push(Row { path: r.path, size: r.size, mtime: Some(r.mtime), hash: None }),
                Some(Err(e)) => warn(&r.path, &e),
            }
        }
        // In path order, the order the store gives the records back in: the index a fresh walk installs is then in the
        // same order as the one a later process loads, whatever order the filesystem lists a directory in (answers
        // that keep the index's order, such as refs and importers, are the same on every filesystem and in every process).
        out.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        crate::trace_mark("walk: filtered");
        Ok(out)
    }

    /// fullScan({ rewrite, rehash }) → `{ scanned, reparsed, removed, pendingWrites, skipped? }`
    pub fn full_scan(&self, rewrite: bool, rehash: bool) -> Result<Value> {
        self.write_ix().scan_warnings.clear();
        let warn = |rel: &str, why: &str| self.warn_into_index(rel, why);
        super::fresh::recording(true);
        let rows = self.list_tree_with(&warn);
        super::fresh::recording(false);
        let rows = rows?;
        let mut seen = rustc_hash::FxHashSet::default();
        let reparsed = self.take_rows(&rows, rewrite, rehash, &mut seen)?;
        crate::trace_mark("walk: rows taken");
        // A walk on the early listing (it predates the record load): what the records have and it did not list is
        // confirmed gone first (`listed_too_early`; normally there is nothing to confirm).
        let keep: HashSet<String> = match self.early_listing_now() {
            Some(now) => {
                let gone: Vec<String> = self.read_ix().files.keys().filter(|r| !seen.contains(r.as_str())).cloned().collect();
                if gone.is_empty() { HashSet::new() } else { self.listed_too_early(&gone, now) }
            }
            None => HashSet::new(),
        };
        let mut ix = self.write_ix();
        let removed = ix.drop_where(|rel| !seen.contains(rel) && !keep.contains(rel));
        crate::trace_mark("walk: removed");
        ix.last_scan_at = now_ms();
        let mut out = json!({
            "scanned": rows.len(),
            "reparsed": reparsed,
            "removed": removed,
            "pendingWrites": ix.pending.len(),
        });
        if !ix.scan_warnings.is_empty() {
            out["skipped"] = json!(ix.scan_warnings.len());
        }
        Ok(out)
    }

    /// The rows of a listing taken into the index: what moved or is new is read and ingested. `seen` gets
    /// the paths that are there. Answers how many were (re)ingested.
    pub(super) fn take_rows(&self, rows: &[Row], rewrite: bool, rehash: bool, seen: &mut rustc_hash::FxHashSet<String>) -> Result<usize> {
        let warn = |rel: &str, why: &str| self.warn_into_index(rel, why);
        let mut need_hash: Vec<Row> = Vec::new();
        let mut to_read: Vec<Row> = Vec::new();
        // Rows whose (size, mtime) did not move but must go again (`restale`): row, prior.hash, wants_text.
        let mut restaled: Vec<(Row, Option<String>, bool)> = Vec::new();
        // (read before the index guard and the leaf pool: a host's analyzerVersionFor may wait on the JS thread)
        let versions = self.versions_of(rows);
        {
            /// What a row comes to against its prior record.
            enum Class {
                /// (size, mtime) did not move; Some(wants_text) when it must go again all the same
                Untouched(Option<bool>),
                NeedHash,
                ToRead,
            }
            let ix = self.read_ix();
            let files = &ix.files;
            let class = |row: &Row| match files.get(&row.path) {
                Some(p) if !rewrite && !rehash && p.size == row.size && p.mtime == row.mtime => {
                    let wants_text = okcode_analysis::is_textual(&row.path, Some(row.size));
                    Class::Untouched(versions.restale(&row.path, wants_text, p.indexed, p.analyzer_version.as_deref()).then_some(wants_text))
                }
                Some(_) if !rewrite => Class::NeedHash,
                _ if okcode_analysis::is_textual(&row.path, Some(row.size)) => Class::ToRead,
                _ => Class::NeedHash,
            };
            // (in parallel on the leaf pool, a chunk per job; taken in list order)
            let chunks: Vec<&[Row]> = rows.chunks(1024).collect();
            let classes = okcode_analysis::access::common::par_map(&chunks, |c| c.iter().map(class).collect::<Vec<Class>>());
            seen.reserve(rows.len());
            for (row, c) in rows.iter().zip(classes.into_iter().flatten()) {
                seen.insert(row.path.clone());
                match c {
                    Class::Untouched(None) => {}
                    Class::Untouched(Some(wants_text)) => restaled.push((row.clone(), files.get(&row.path).and_then(|p| p.hash.clone()), wants_text)),
                    Class::NeedHash => need_hash.push(row.clone()),
                    Class::ToRead => to_read.push(row.clone()),
                }
            }
        }
        let mut hashed: HashMap<String, StatRow> = HashMap::new();
        if !need_hash.is_empty() {
            let ps: Vec<String> = need_hash.iter().map(|r| r.path.clone()).collect();
            hashed = self.stat_map(&ps, true).map_err(Error::msg)?;
        }
        let mut opaque: Vec<Row> = Vec::new();
        for row in &need_hash {
            let (size, mtime, hash) = match hashed.get(&row.path) {
                Some(StatRow::Found { size, mtime, hash }) => (*size, *mtime, hash.clone()),
                _ => {
                    seen.remove(&row.path); // vanished between the walk and the hash
                    continue;
                }
            };
            let prior: Option<Prior> = self.read_ix().files.get(&row.path).map(|p| Prior {
                size: p.size,
                mtime: p.mtime,
                hash: p.hash.clone(),
                indexed: p.indexed,
                analyzer_version: p.analyzer_version.clone(),
            });
            let wants_text = okcode_analysis::is_textual(&row.path, Some(size));
            let unchanged = !rewrite && prior.as_ref().is_some_and(|p| p.hash == hash);
            // A third way the rules can move under a file that never did: an analyser's version.
            let version = if wants_text { self.analyzer_version(&row.path) } else { None };
            let restale = unchanged
                && prior.as_ref().is_some_and(|p| wants_text != p.indexed || version.as_ref().is_some_and(|v| !v.is_empty() && p.analyzer_version.as_ref() != Some(v)));
            if unchanged && !restale {
                if let Some(p) = self.write_ix().files.get_mut(&row.path) {
                    p.size = size;
                    p.mtime = Some(mtime);
                }
                continue;
            }
            if wants_text {
                to_read.push(Row { path: row.path.clone(), size, mtime: Some(mtime), hash: None });
            } else {
                opaque.push(Row { path: row.path.clone(), size, mtime: Some(mtime), hash });
            }
        }
        // Rows whose (size, mtime) did not move but whose rules did (`restale`, decided above).
        for (row, p_hash, wants_text) in restaled {
            if wants_text {
                to_read.push(row);
            } else {
                opaque.push(Row { hash: p_hash, ..row });
            }
        }
        // Only textual files are READ; the rest are recorded from the scan row alone.
        for row in &opaque {
            self.ingest_one(row, None);
        }
        // Read, parse and write in bounded batches, so one batch's rows, text and in-flight
        // transaction are ever live at once.
        let batch_n = if self.opts.read_batch_files == 0 { 200 } else { self.opts.read_batch_files };
        for chunk in to_read.chunks(batch_n) {
            let sizes: HashMap<&str, u64> = chunk.iter().map(|r| (r.path.as_str(), r.size)).collect();
            let ps: Vec<String> = chunk.iter().map(|r| r.path.clone()).collect();
            let bodies = self.read_many(&ps, &|p| sizes.get(p).copied().unwrap_or(0), Some(&warn))?;
            let mut jobs: Vec<(&Row, &Vec<u8>)> = Vec::with_capacity(chunk.len());
            for row in chunk {
                match bodies.get(&row.path) {
                    Some(buf) => jobs.push((row, buf)),
                    None => {
                        seen.remove(&row.path); // vanished or unreadable since the walk
                    }
                }
            }
            // Parse (decode + extract + hash) on the bounded pool, install in list order.
            let prepared: Vec<_> = parse_pool().install(|| {
                use rayon::prelude::*;
                jobs.par_iter().map(|(row, buf)| prepare_ingest(&row.path, row.size, row.mtime, None, Some(buf.as_slice()))).collect()
            });
            let mut ix = self.write_ix();
            for (rec, text) in prepared {
                ix.install(rec, text);
            }
            drop(ix);
            if self.store.is_some() {
                self.flush()?;
            }
        }
        Ok(opaque.len() + to_read.len())
    }

    /// ensureOpen = refresh() (the first-use walk; later calls answer `cached`), with every record's
    /// symbols in memory. Verbs that never read symbols (grep, glob, the file listing) use
    /// [`ensure_open_files`](Self::ensure_open_files) and never pay for them.
    pub fn ensure_open(&self) -> Result<Value> {
        let r = self.ensure_open_files()?;
        self.ensure_symbols()?;
        Ok(r)
    }

    /// ensureOpen without the symbols: the walk and the file records only.
    pub fn ensure_open_files(&self) -> Result<Value> {
        self.settle_flushes();
        self.refresh(RefreshOpts::default())
    }

    /// Bring the stored symbols of just these records into memory (those still `syms_pending`): a verb
    /// about a few files never loads the whole symbol table.
    /// Bring the stored imports/exports of these records into memory (those still `deps_pending`):
    /// only import resolution reads them, so an open never does.
    pub fn ensure_file_deps(&self, rels: &[String]) -> Result<()> {
        let want: Vec<String> = {
            let ix = self.read_ix();
            rels.iter().filter(|r| ix.files.get(*r).is_some_and(|f| f.deps_pending)).cloned().collect()
        };
        if want.is_empty() {
            return Ok(());
        }
        let Some(store) = self.store.clone() else { return Ok(()) };
        let mut got = store.deps_of_files(&want)?;
        let mut ix = self.write_ix();
        for rel in &want {
            if let Some(f) = ix.files.get_mut(rel).filter(|f| f.deps_pending) {
                if let Some((i, e)) = got.remove(rel) {
                    f.imports = crate::record::Json::from_value(&i);
                    f.exports = crate::record::Json::from_value(&e);
                }
                f.deps_pending = false;
            }
        }
        Ok(())
    }

    /// Every record's imports/exports (the whole-workspace edge index needs them all).
    pub fn ensure_all_deps(&self) -> Result<()> {
        let rels: Vec<String> = self.read_ix().files.values().filter(|f| f.deps_pending).map(|f| f.rel.clone()).collect();
        self.ensure_file_deps(&rels)
    }

    pub fn ensure_file_symbols(&self, rels: &[String]) -> Result<()> {
        let want: Vec<String> = {
            let ix = self.read_ix();
            if !ix.symbols_pending {
                return Ok(());
            }
            rels.iter().filter(|r| ix.files.get(*r).is_some_and(|f| f.syms_pending)).cloned().collect()
        };
        if want.is_empty() {
            return Ok(());
        }
        let Some(store) = self.store.clone() else { return Ok(()) };
        let mut got = store.symbols_of_files(&want)?;
        let mut ix = self.write_ix();
        for rel in &want {
            if let Some(f) = ix.files.get_mut(rel).filter(|f| f.syms_pending) {
                f.symbols = got.remove(rel).unwrap_or_default().into();
                f.syms_pending = false;
            }
        }
        Ok(())
    }

    /// The stored symbols resolve(`query`) can need, without the whole table when that can be decided:
    /// - `file#name`: the files whose path contains `file` (exactly the ones resolve scans; past 2000 of them, all);
    /// - a bare name without a dot: the files the store's name index has a symbol of that name in (with no dot in the
    ///   query, a symbol can match only by its whole path, which is then its name);
    /// - a bare query naming an existing file by path (with a `/`): none (no extractor emits a symbol path with a `/`);
    /// - anything else (a dotted bare name: extractors do emit dotted names, `module.exports`, `[Symbol.iterator]`):
    ///   every symbol.
    pub fn ensure_symbols_for(&self, query: &str) -> Result<()> {
        if !self.read_ix().symbols_pending {
            return Ok(());
        }
        let Some(store) = self.store.clone() else { return Ok(()) };
        if let Some((file, _)) = query.split_once('#').filter(|(f, _)| !f.is_empty()) {
            let rels: Vec<String> = self.read_ix().files.keys().filter(|r| r.contains(file)).cloned().collect();
            if rels.len() > 2000 {
                return self.ensure_symbols();
            }
            return self.ensure_file_symbols(&rels);
        }
        let name = query.split_once('#').map_or(query, |(_, n)| n);
        if name.is_empty() {
            return self.ensure_symbols();
        }
        if !name.contains('.') {
            let (rows, cut) = store.symbols_named(name, 5000)?;
            if cut {
                return self.ensure_symbols();
            }
            let mut rels: Vec<String> = rows.iter().filter_map(|r| r.get("file").and_then(Value::as_str).map(String::from)).collect();
            rels.sort();
            rels.dedup();
            return self.ensure_file_symbols(&rels);
        }
        if !query.contains('#') && name.contains('/') && self.read_ix().files.contains_key(name) {
            return Ok(());
        }
        self.ensure_symbols()
    }

    /// Bring the stored symbols of every record still marked `syms_pending` into memory, once. A
    /// record re-ingested meanwhile already has its fresh symbols and is left alone.
    pub fn ensure_symbols(&self) -> Result<()> {
        if !self.read_ix().symbols_pending {
            return Ok(());
        }
        if std::env::var("OKCODE_TRACE_SYMBOLS").is_ok() { eprintln!("TRACE ensure_symbols\n{}", std::backtrace::Backtrace::force_capture()); }
        let _one = self.symbols_load.lock().unwrap_or_else(|e| e.into_inner());
        if !self.read_ix().symbols_pending {
            return Ok(());
        }
        let Some(store) = self.store.clone() else {
            self.write_ix().symbols_pending = false;
            return Ok(());
        };
        // Which files still want theirs: decided now, re-checked when applying (no lock held across the read).
        let want: std::collections::HashSet<String> = self.read_ix().files.values().filter(|f| f.syms_pending).map(|f| f.rel.clone()).collect();
        let mut got = store.load_symbols(&|rel| want.contains(rel))?;
        {
            let mut ix = self.write_ix();
            for f in ix.files.values_mut() {
                if f.syms_pending {
                    f.symbols = got.remove(&f.rel).unwrap_or_default().into();
                    f.syms_pending = false;
                }
            }
            ix.symbols_pending = false;
        }
        crate::release_free_memory();
        Ok(())
    }

    /// indexReady(): warm at start, a walk finished, or opened and not scanning.
    pub fn index_ready(&self) -> bool {
        if self.warm_at_start || self.read_ix().last_scan_at > 0.0 {
            return true;
        }
        let f = self.scan.flags.lock().unwrap_or_else(|e| e.into_inner());
        f.opened && !f.scanning
    }

    /// warmUp(): start the walk in the background if nothing has, and return at once (JS does not
    /// wait: a cold grep or glob must not queue behind the first walk).
    /// Called once by `Workspace::open` right after `Arc::new(Workspace{..})`:
    /// `ws.scan.bind(&ws)` (needed for warm_up and coalesced flushes).
    pub fn bind_ws(ws: &Arc<Workspace>) {
        let _ = ws.scan.weak.set(Arc::downgrade(ws));
    }

    pub fn warm_up(&self) {
        // Claim synchronously (JS sets opened/scanning before its first await) so close() waits
        // for the walk and a second warm_up does not start another.
        {
            let mut f = self.scan.flags.lock().unwrap_or_else(|e| e.into_inner());
            if f.opened || f.scanning || self.unindexed {
                return;
            }
            f.opened = true;
            f.scanning = true;
        }
        let ws = self.scan.weak.get().and_then(|w| w.upgrade());
        let Some(ws) = ws else {
            // no owned handle to run on: release the claim; the first ensure_open walks instead
            let mut f = self.scan.flags.lock().unwrap_or_else(|e| e.into_inner());
            f.opened = false;
            f.scanning = false;
            self.scan.cv.notify_all();
            return;
        };
        std::thread::spawn(move || {
            let _ = ws.refresh_claimed(RefreshOpts::default());
        });
    }

    // ── persistence ──────────────────────────────────────────────────────

    /// Apply parked outcomes of background batches to the index (flushing, storeErrors).
    pub fn settle_flushes(&self) -> usize {
        let parked: Vec<Settled> = std::mem::take(&mut *self.scan.flush.results.lock().unwrap_or_else(|e| e.into_inner()));
        let n = parked.len();
        for s in parked {
            self.apply_settled(&s);
        }
        n
    }

    fn apply_settled(&self, s: &Settled) -> Value {
        let failed: Vec<(String, String)> = s.outcome.as_ref().map(|o| o.failed.clone()).unwrap_or_default();
        let bad: HashSet<&str> = failed.iter().map(|(r, _)| r.as_str()).collect();
        {
            let mut ix = self.write_ix();
            for rel in &s.rels {
                match ix.flushing.get(rel).copied() {
                    Some(n) if n > 1 => {
                        ix.flushing.insert(rel.clone(), n - 1);
                    }
                    _ => {
                        ix.flushing.remove(rel);
                    }
                }
            }
            for rel in &s.rels {
                if !bad.contains(rel.as_str()) {
                    ix.store_errors.shift_remove(rel);
                }
            }
            for (rel, err) in &failed {
                ix.store_errors.insert(rel.clone(), err.clone());
            }
        }
        let written = s.outcome.as_ref().map(|o| o.written).unwrap_or(s.n_saves + s.n_removals);
        json!({"written": written, "failed": failed.iter().map(|(r, e)| json!({"rel": r, "error": e})).collect::<Vec<_>>()})
    }

    fn flusher(&self) -> Option<mpsc::Sender<Batch>> {
        let store = self.store.clone()?;
        let mut g = self.scan.flusher.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            // closed, past its last flush: no new flusher
            if self.scan.flush_closed.load(Ordering::SeqCst) {
                return None;
            }
            let (tx, rx) = mpsc::channel();
            let shared = Arc::clone(&self.scan.flush);
            let ws = Arc::clone(&self.scan.weak);
            let t = std::thread::Builder::new().name("okcode-flush".into()).spawn(move || flusher_loop(store, shared, ws, rx)).ok()?;
            *self.scan.flusher_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
            *g = Some(tx);
        }
        g.clone()
    }

    /// The first half of doFlush: packages go out, `pending` becomes a batch and its rels are marked
    /// in flight. None = nothing pending.
    fn gather_batch(&self, done: Option<mpsc::Sender<Settled>>) -> Option<Batch> {
        self.store.as_ref()?;
        let mut ix = self.write_ix();
        if ix.pending.is_empty() && ix.pending_packages.is_empty() {
            return None;
        }
        let packages = std::mem::take(&mut ix.pending_packages);
        let pending = std::mem::take(&mut ix.pending);
        let mut saves = Vec::new();
        let mut removals = Vec::new();
        for (rel, op) in pending {
            match op {
                PendingOp::Remove => removals.push(rel),
                PendingOp::Save => {
                    if let Some(f) = ix.files.get(&rel) {
                        saves.push(f.clone());
                    }
                }
            }
        }
        // Out of `pending` but not yet searchable in the store: grep's pre-filter must not take
        // these rows' absence as an answer.
        for rel in saves.iter().map(|f| f.rel.clone()).chain(removals.iter().cloned()) {
            *ix.flushing.entry(rel).or_insert(0) += 1;
        }
        let seq = self.scan.flush.seq.fetch_add(1, Ordering::SeqCst);
        Some(Batch { saves, removals, packages, done, seq, wake: false })
    }

    /// doFlush: write what is pending and wait for it (and every earlier batch) to settle.
    pub fn do_flush(&self) -> Result<Value> {
        if self.store.is_none() {
            return Ok(json!({"written": 0}));
        }
        // A record is only ever saved after a fresh ingest (its symbols are its own), but a save must
        // never write a record whose stored symbols were not loaded: they would be deleted.
        let risky = {
            let ix = self.read_ix();
            ix.symbols_pending && ix.pending.iter().any(|(r, op)| *op == PendingOp::Save && ix.files.get(r).is_some_and(|f| f.syms_pending))
        };
        if risky {
            self.ensure_symbols()?;
        }
        self.settle_flushes();
        let (tx, rx) = mpsc::channel();
        // The sender first: nothing is taken out of `pending` unless it can be delivered.
        let Some(sender) = self.flusher() else { return Ok(json!({"written": 0})) };
        let batch = self.gather_batch(Some(tx.clone()));
        let had = batch.is_some();
        let batch = batch.unwrap_or_else(|| Batch {
            saves: Vec::new(),
            removals: Vec::new(),
            packages: Vec::new(),
            done: Some(tx),
            seq: self.scan.flush.seq.fetch_add(1, Ordering::SeqCst),
            wake: false,
        });
        let my_seq = batch.seq;
        if let Err(mpsc::SendError(b)) = sender.send(batch) {
            self.requeue(b);
            return Ok(json!({"written": 0}));
        }
        // FIFO: when this batch (or the barrier) answers, every earlier one has settled.
        let settled = rx.recv().map_err(|_| Error::msg("flusher stopped"))?;
        // Apply in gather order: older parked outcomes, then ours; newer ones stay parked.
        let mut parked: Vec<Settled> = std::mem::take(&mut *self.scan.flush.results.lock().unwrap_or_else(|e| e.into_inner()));
        parked.sort_by_key(|s| s.seq);
        let (older, newer): (Vec<Settled>, Vec<Settled>) = parked.into_iter().partition(|s| s.seq < my_seq);
        for s in &older {
            self.apply_settled(s);
        }
        let out = if had { Some(self.apply_settled(&settled)) } else { None };
        if !newer.is_empty() {
            self.scan.flush.results.lock().unwrap_or_else(|e| e.into_inner()).extend(newer);
        }
        match out {
            Some(v) if settled.n_saves + settled.n_removals > 0 => Ok(v),
            _ => Ok(json!({"written": 0})),
        }
    }

    /// scheduleFlush: hand what is pending to the flusher thread without waiting. A burst of calls
    /// queues one wake-up; the flusher gathers once (JS: one `flushTimer`).
    pub fn schedule_flush(&self) {
        if self.store.is_none() || !self.opts.auto_flush {
            return;
        }
        let Some(tx) = self.flusher() else { return };
        if self.scan.weak.get().is_some() {
            if self.scan.flush.requested.swap(true, Ordering::SeqCst) {
                return;
            }
            let wake = Batch { saves: Vec::new(), removals: Vec::new(), packages: Vec::new(), done: None, seq: 0, wake: true };
            if tx.send(wake).is_err() {
                self.scan.flush.requested.store(false, Ordering::SeqCst);
            }
            return;
        }
        if let Some(batch) = self.gather_batch(None) {
            if let Err(mpsc::SendError(b)) = tx.send(batch) {
                self.requeue(b);
            }
        }
    }

    /// A batch that could not be delivered goes back to `pending`, with its in-flight marks undone.
    fn requeue(&self, b: Batch) {
        let mut ix = self.write_ix();
        for rel in b.saves.iter().map(|f| &f.rel).chain(b.removals.iter()) {
            match ix.flushing.get(rel).copied() {
                Some(n) if n > 1 => {
                    ix.flushing.insert(rel.clone(), n - 1);
                }
                _ => {
                    ix.flushing.remove(rel);
                }
            }
        }
        for f in b.saves {
            ix.pending.entry(f.rel).or_insert(PendingOp::Save);
        }
        for rel in b.removals {
            ix.pending.entry(rel).or_insert(PendingOp::Remove);
        }
        ix.pending_packages.extend(b.packages);
    }

    // ── api ─────────────────────────────────────────────────────────────

    pub fn refresh(&self, o: RefreshOpts) -> Result<Value> {
        // Nothing to walk: an unindexed workspace is read fresh on every call.
        if self.unindexed {
            return Ok(json!({"scanned": 0, "reparsed": 0, "removed": 0, "unindexed": true}));
        }
        let explicit = o.force || o.sync || o.rewrite || o.rehash;
        let open_walk;
        {
            let mut f = self.scan.flags.lock().unwrap_or_else(|e| e.into_inner());
            if f.scanning {
                while f.scanning {
                    f = self.scan.cv.wait(f).unwrap_or_else(|e| e.into_inner());
                }
                if !explicit {
                    drop(f);
                    return Ok(json!({"scanned": self.read_ix().files.len(), "reparsed": 0, "cached": true}));
                }
            }
            if !explicit && f.opened {
                drop(f);
                return Ok(json!({"scanned": self.read_ix().files.len(), "reparsed": 0, "cached": true}));
            }
            open_walk = !f.opened;
            f.opened = true;
            f.scanning = true;
        }
        let r = self.refresh_claimed_as(o, open_walk)?;
        if r["reparsed"].as_u64().unwrap_or(0) > 0 || r["removed"].as_u64().unwrap_or(0) > 0 {
            self.relink_soon();
        }
        Ok(r)
    }

    /// The walk of a caller that already holds the `scanning` claim (the first walk: see `refresh_claimed_as`).
    fn refresh_claimed(&self, o: RefreshOpts) -> Result<Value> {
        self.refresh_claimed_as(o, true)
    }

    /// `open_walk`: the workspace's first walk, the only one that may take over a listing started at open.
    fn refresh_claimed_as(&self, o: RefreshOpts, open_walk: bool) -> Result<Value> {
        let mut guard = ScanGuard { ws: self, ok: false };
        let (began, epoch) = (std::time::Instant::now(), self.fresh.epoch.load(Ordering::SeqCst));
        super::fresh::open_walk(open_walk);
        let result = self.full_scan(o.rewrite, o.rehash);
        super::fresh::open_walk(false);
        // an early listing this walk did not take over is stale from here on: never taken by a later walk
        self.join_early();
        // (a walk that took over the listing started at open began when that listing did)
        let (began, epoch) = match self.take_early_began() {
            Some((b, e)) => (began.min(b), epoch.min(e)),
            None => (began, epoch),
        };
        self.fresh_scanned(result.is_ok());
        if result.is_ok() {
            self.fresh_walked(began, epoch);
        }
        guard.ok = result.is_ok();
        drop(guard);
        let result = result?;
        // An open or a sync is an explicit sync point: its results are persisted before it returns.
        if let Some(st) = &self.store {
            self.flush()?;
            // a fresh store's content indexes, deferred until this scan was written, are built now (in the background);
            // and the trigram index follows the size of what is indexed ('auto')
            let (files, bytes) = {
                let ix = self.read_ix();
                ix.files.values().filter(|f| f.indexed).fold((0u64, 0u64), |(n, b), f| (n + 1, b + f.size))
            };
            crate::trace_mark("walk: flushed");
            st.scan_done(files, bytes);
            // and a call graph never built, too
            self.build_calls_soon();
        }
        Ok(result)
    }

    /// sync(): the walk, written, and the content indexes caught up (a build of them waited for: read-your-writes);
    /// with `callGraph`, the call graph too (built while the content indexes are).
    pub fn sync(&self, o: SyncOpts) -> Result<Value> {
        let r = self.refresh(RefreshOpts { sync: true, rehash: o.force, ..Default::default() })?;
        if o.call_graph && self.store.is_some() {
            self.calls_sync()?;
        }
        if let Some(st) = &self.store {
            st.wait_content();
        }
        Ok(r)
    }

    pub fn flush(&self) -> Result<Value> {
        self.do_flush()
    }

    /// The API's flush(): written, and the content indexes caught up (as `sync`).
    pub fn flush_explicit(&self) -> Result<Value> {
        let r = self.do_flush()?;
        if let Some(st) = &self.store {
            st.wait_content();
        }
        Ok(r)
    }

    /// scanWarnings() → `[{ file, reason }]`
    pub fn scan_warnings(&self) -> Value {
        let ix = self.read_ix();
        Value::Array(ix.scan_warnings.iter().map(|(f, r)| json!({"file": f, "reason": r})).collect())
    }

    pub fn stats(&self) -> Result<Value> {
        self.ensure_open()?;
        let ix = self.read_ix();
        let mut by_lang = serde_json::Map::new();
        let (mut symbols, mut with_symbols, mut searchable, mut opaque, mut failed_parse, mut cached) = (0usize, 0, 0, 0, 0, 0);
        for f in ix.files.values() {
            let n = by_lang.get(&f.lang).and_then(Value::as_u64).unwrap_or(0);
            by_lang.insert(f.lang.clone(), json!(n + 1));
            symbols += f.symbols.len();
            if !f.symbols.is_empty() {
                with_symbols += 1;
            }
            if f.indexed {
                searchable += 1;
            } else {
                opaque += 1;
            }
            if f.lang == "javascript" && !f.parsed {
                failed_parse += 1;
            }
            if f.content.is_some() {
                cached += 1;
            }
        }
        let kind = self.access.kind();
        Ok(json!({
            "id": self.id,
            "access": if kind.is_empty() { Value::Null } else { json!(kind) },
            "store": self.store.as_ref().map(|s| json!(s.env_name)).unwrap_or(Value::Null),
            "index": self.opts.index,
            "lastScanAt": ix.last_scan_at as i64,
            "files": ix.files.len(),
            "symbols": symbols,
            "withSymbols": with_symbols,
            "searchable": searchable,
            "opaque": opaque,
            "failedParse": failed_parse,
            "cachedText": cached,
            "pendingWrites": ix.pending.len(),
            "unsaved": ix.store_errors.len(),
            "skipped": ix.scan_warnings.len(),
            "byLang": Value::Object(by_lang),
        }))
    }

    /// close() — final: new calls are refused (OKCODE_CLOSED), the ones in flight finish first, then the
    /// background walk, the last flush and the flusher thread end. A host closes its okdb only after
    /// this resolved. A second close waits for the first.
    pub fn close(&self) -> Result<Value> {
        // Before the gate waits for the calls in flight: a question settling the call graph (or the background
        // relink step holding a gate guard) stops at its next chunk instead of running to the end.
        self.halt_relink();
        // and a content-index build stops at its next step (a sync waiting for it returns)
        if let Some(st) = &self.store {
            st.builder().halt();
        }
        self.gate.close(|| self.close_now()).unwrap_or(Ok(Value::Null))
    }

    fn close_now(&self) -> Result<Value> {
        // The background relink has left the gate; its thread is joined. What it had not done stays pending.
        self.stop_relink();
        // A walk a grep or glob started in the background finishes before the store is let go.
        {
            let mut f = self.scan.flags.lock().unwrap_or_else(|e| e.into_inner());
            while f.scanning {
                f = self.scan.cv.wait(f).unwrap_or_else(|e| e.into_inner());
            }
        }
        // the content-index builder stops before the last flush (it reads through the text source let go below)
        if let Some(st) = &self.store {
            st.builder().stop();
            st.join_prefetch();
        }
        self.join_early();
        let flushed = self.flush();
        self.scan.flush_closed.store(true, Ordering::SeqCst);
        // the flusher ends: no sender, its queue drained, the thread joined (never schedules again: flusher()
        // refuses once closed)
        drop(self.scan.flusher.lock().unwrap_or_else(|e| e.into_inner()).take());
        if let Some(t) = self.scan.flusher_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = t.join();
        }
        if let Some(st) = &self.store {
            st.set_text_source(None);
        }
        flushed.map(|_| Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A listing started at open that the open's own walk did not take over is never taken by a later walk as if
    /// it were current (here: started after the first walk, then a file is added; the next walk must see the file).
    #[test]
    fn a_stale_early_listing_is_not_taken() {
        let dir = std::env::temp_dir().join(format!("okcode-early-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.ts"), "export const a = 1;\n").unwrap();
        let fs = okcode_analysis::access::LocalFs::new(&dir).unwrap();
        let ws = Workspace::open("t", Arc::new(fs), super::super::Caps::LOCAL_FS, None, Value::Null).unwrap();
        ws.refresh(RefreshOpts::default()).unwrap();
        Workspace::start_early_walk(&ws.fresh, &ws.access, okcode_analysis::access::ListOpts::default().skip);
        ws.fresh.join_early_wait_for_test();
        std::fs::write(dir.join("b.ts"), "export const b = 1;\n").unwrap();
        ws.refresh(RefreshOpts { force: true, ..Default::default() }).unwrap();
        assert!(ws.read_ix().files.contains_key("b.ts"), "the later walk listed for itself");
        assert!(ws.fresh.no_early_for_test(), "the stale listing is gone");
        let _ = ws.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C6: one alternation vs line by line on a big .gitignore (`cargo test --release -p okcode-core --lib
    /// gitignore_timing -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn gitignore_timing() {
        let mut lines = Vec::new();
        for i in 0..2000 {
            lines.push(match i % 8 {
                0 => format!("*.ext{i}"),
                1 => format!("build{i}/"),
                2 => format!("/out/gen{i}"),
                3 => format!("src/*/tmp{i}"),
                4 => format!("cache-{i}-*"),
                5 => format!("**/logs{i}"),
                6 => format!("docs/{i}/*.md"),
                _ => format!("node{i}.lock"),
            });
        }
        let text = lines.join("\n");
        let paths: Vec<String> = (0..100_000).map(|i| format!("src/mod{}/sub{}/file{}.{}", i % 97, i % 13, i, ["ts", "js", "md", "ext16", "lock"][i % 5])).collect();
        let t = std::time::Instant::now();
        let g = Gitignore::compile(&text);
        let compile_any = t.elapsed();
        assert!(g.any.is_some());
        let t = std::time::Instant::now();
        let hits_any = paths.iter().filter(|p| g.matches(p)).count();
        let match_any = t.elapsed();
        let t = std::time::Instant::now();
        let lines_re: Vec<Regex> = Gitignore::sources(&text).iter().filter_map(|s| Regex::new(s).ok()).collect();
        let compile_lines = t.elapsed();
        let t = std::time::Instant::now();
        let hits_lines = paths.iter().filter(|p| lines_re.iter().any(|r| r.is_match(p))).count();
        let match_lines = t.elapsed();
        assert_eq!(hits_any, hits_lines);
        eprintln!("2000 lines, 100k paths ({hits_any} ignored): alternation compile {compile_any:?} match {match_any:?} | lines compile {compile_lines:?} match {match_lines:?}");
    }

    #[test]
    fn gitignore_subset() {
        let g = Gitignore::compile("# c\nnode_modules/\n*.log\n/build\nsrc/gen\n!keep\n");
        assert!(g.matches("a/node_modules/x.js"));
        assert!(g.matches("x/y.log"));
        assert!(g.matches("build/o"));
        assert!(!g.matches("a/build/o"));
        assert!(g.matches("src/gen/a.ts"));
        assert!(!g.matches("lib/src/gen/a.ts"));
        assert!(!g.matches("keep"));
        assert!(!Gitignore::compile("").matches("a"));
    }

    /// The one alternation answers exactly what the lines one by one answer (lines that do not compile skipped).
    #[test]
    fn gitignore_alternation_is_the_lines() {
        let lines = [
            "node_modules/", "*.log", "/build", "src/gen", "!keep", "?", "/?", "??x", "a?b", "*?", "/*?/x", "**", "a/**/b", "x{2}",
            "(", "a)b", "[ab]", "\\", "a+b", ".DS_Store", "*.min.*", "out-*/", "/.vscode-test", "foo bar", "\u{FEFF}bom", "dir/",
            "x*y*z", "/a/b/c.d", "*.[ch]", "^a$", "a|b", "#comment", "", "   ", "\t*.tmp", "é*", "a\\b", "?*", "/?/", "*/?",
            "a???", "*???", "/x/???", "a**?",
        ];
        let paths = [
            "a", "x.log", "a/x.log", "build/o", "a/build/o", "src/gen/a.ts", "keep", "x", "ab", "aXb", "a/b", "a/x/b", "xx", "[ab]",
            "a+b", "q/.DS_Store", "j.min.js", "out-x/y", ".vscode-test/z", "foo bar", "dir/f", "xay/z", "a/b/c.d", "m.c", "^a$", "a|b",
            "é1/x", "a\\b", "?", "",
        ];
        let mut rng = 0x2545F4914F6CDD1Du64;
        let mut next = |n: usize| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng % n as u64) as usize
        };
        // A line too big for the engine on its own (the escaping leaves no syntax error to make): a text with it
        // falls back to the lines, and the others still apply.
        let huge = "*".repeat(60_000);
        assert!(Regex::new(&Gitignore::sources(&huge)[0]).is_err());
        let g = Gitignore::compile(&format!("*.log\n{huge}\n/build"));
        assert!(g.any.is_none() && g.matchers.len() == 2);
        assert!(g.matches("a/x.log") && g.matches("build/o") && !g.matches("a/build/o"));
        for round in 0..3000 {
            let k = if round < lines.len() { 1 } else { 1 + next(8) };
            let text: Vec<&str> = if round < lines.len() { vec![lines[round]] } else { (0..k).map(|_| lines[next(lines.len())]).collect() };
            let text = text.join("\n");
            let g = Gitignore::compile(&text);
            let one_by_one: Vec<Regex> = Gitignore::sources(&text).iter().filter_map(|s| Regex::new(s).ok()).collect();
            for p in paths {
                assert_eq!(g.matches(p), one_by_one.iter().any(|r| r.is_match(p)), "{text:?} on {p:?}");
            }
        }
    }

    #[test]
    fn filters() {
        assert!(dot_prune().is_match(".git/config"));
        assert!(dot_prune().is_match("a/.cache/x"));
        assert!(!dot_prune().is_match(".github/workflows/a.yml"));
        assert!(own_transient().is_match("a/.okcode-tmp-123"));
        assert!(own_transient().is_match("a.okcode-lock"));
    }
}
