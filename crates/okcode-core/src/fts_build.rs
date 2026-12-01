//! The content indexes that are built after the open, off its thread: grep's trigram index `tri` (an okdb whose builds
//! park, `capabilities().buildParks`), and a content index found broken. okdb parks a build while the `content` resolver
//! reads, keeps one build per index across processes and publishes READY only over a complete one (fts-trigram.md §16);
//! this thread only steps it (`db::drive_build_until`), and gives up on `stop()` or 120 s without progress (okdb then
//! rebuilds it itself, later). Nothing is asked of an index that is not READY.
//!
//! A FRESH store over the native local filesystem registers neither content index during its initial scan: both are
//! built here once the scan is done (one bulk build is far cheaper than updating them file by file), and a content
//! index found ABSENT at an open (that build interrupted) is rebuilt the same way. Those builds are `urgent`: they start
//! at once, and a short-lived process (the CLI) waits for them before it closes.
use crate::db::DbHost;
use crate::store::{LogFn, FILES, META, TRI_NAME};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Wait before a background build starts: a short-lived process (one CLI command) never begins one.
const START_DELAY: Duration = Duration::from_millis(500);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Builder {
    db: Arc<DbHost>,
    access: Arc<dyn okcode_analysis::access::Access>,
    env: String,
    log: LogFn,
    stop: AtomicBool,
    /// the running (or last) build is of a missing content index (see the module doc)
    urgent: AtomicBool,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// when `usable` last answered true
    usable_at: Mutex<Option<Instant>>,
}

impl Builder {
    pub fn new(db: Arc<DbHost>, env: String, access: Arc<dyn okcode_analysis::access::Access>, log: LogFn) -> Arc<Builder> {
        Arc::new(Builder { db, env, access, log, stop: AtomicBool::new(false), urgent: AtomicBool::new(false), thread: Mutex::new(None), usable_at: Mutex::new(None) })
    }

    /// fts.list's entry of `name` on FILES.
    pub fn entry(&self, name: &str) -> Option<Value> {
        self.entry_of(FILES, name)
    }

    /// fts.list's entry of `name` on type `ty`.
    pub fn entry_of(&self, ty: &str, name: &str) -> Option<Value> {
        let l = self.db.call("fts", None, "list", vec![json!(ty), json!(self.env)]).ok()?;
        l.as_array()?.iter().find(|x| x.get("name").and_then(Value::as_str) == Some(name)).cloned()
    }

    /// READY (and, `tri`, a trigram index: a word index under that name answers with word semantics).
    pub fn ready(&self, name: &str) -> bool {
        self.ready_of(FILES, name)
    }

    /// `ready` of an index of type `ty`.
    pub fn ready_of(&self, ty: &str, name: &str) -> bool {
        self.entry_of(ty, name).is_some_and(|e| {
            e.get("status").and_then(Value::as_str) == Some("ready")
                && (ty != FILES || name != TRI_NAME || e.get("config").and_then(|c| c.get("kind")).and_then(Value::as_str) == Some("trigram"))
        })
    }

    /// The trigram index may be asked (okdb answers null for one that is READY but not vouched for). A true answer is
    /// kept for a second: it can only turn into okdb answering null, never into an unsound answer.
    pub fn usable(&self) -> bool {
        if lock(&self.usable_at).is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return true;
        }
        let ok = self.ready(TRI_NAME);
        *lock(&self.usable_at) = ok.then(Instant::now);
        ok
    }

    /// A build of ours is running.
    pub fn active(&self) -> bool {
        lock(&self.thread).as_ref().is_some_and(|h| !h.is_finished())
    }

    /// An urgent build (of a missing content index) of ours is running.
    pub fn urgent_active(&self) -> bool {
        self.urgent.load(Ordering::SeqCst) && self.active()
    }

    /// Build what is wanted and not READY, in the background: absent → `ensure`, broken → `reset`; one some process
    /// is building (`building`) is left to it. `urgent`: a missing content index, started at once (see the module doc).
    pub fn start(self: &Arc<Self>, wanted: Vec<(&'static str, &'static str, Value)>, urgent: bool) {
        let busy = |e: &Option<Value>| e.as_ref().is_some_and(|e| e.get("building") == Some(&Value::Bool(true)));
        let wanted: Vec<_> = wanted.into_iter().filter(|(ty, n, _)| !self.ready_of(ty, n) && !busy(&self.entry_of(ty, n))).collect();
        let mut t = lock(&self.thread);
        // a finished build's handle does not block the next one
        if t.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(h) = t.take() {
                let _ = h.join();
            }
        }
        if wanted.is_empty() || t.is_some() || self.stop.load(Ordering::SeqCst) {
            return;
        }
        self.urgent.store(urgent, Ordering::SeqCst);
        let me = self.clone();
        *t = std::thread::Builder::new()
            .name("okcode-fts-build".into())
            .spawn(move || {
                let stop = || me.stop.load(Ordering::SeqCst);
                if !urgent {
                    std::thread::sleep(START_DELAY);
                }
                let all: Vec<(&'static str, &'static str)> = wanted.iter().map(|(t, n, _)| (*t, *n)).collect();
                for (ty, name, config) in wanted {
                    if stop() {
                        return;
                    }
                    let e = me.entry_of(ty, name);
                    if me.ready_of(ty, name) || busy(&e) {
                        continue;
                    }
                    let first = match &e {
                        None => me.db.raw_call("fts", None, "ensure", vec![json!(ty), json!(name), config, json!(me.env)]),
                        Some(_) => me.db.raw_call("fts", None, "reset", vec![json!(ty), json!(name), json!(true), json!(me.env)]),
                    };
                    let code = |r: &crate::error::Result<Value>| match r {
                        Ok(_) => "ok".to_string(),
                        Err(e) => e.code.clone().unwrap_or_default(),
                    };
                    crate::trace_mark(&format!("build {ty}/{name}: first {}", code(&first)));
                    let r = match first {
                        // a reset can answer at once and leave its build to later steps: stepped here until READY
                        Ok(_) if !me.ready_of(ty, name) => crate::db::drive_build_until(&me.db, ty, name, &me.env, None, &stop),
                        Ok(_) => Ok(()),
                        Err(e) if matches!(e.code.as_deref(), Some("FTS_BUILD_CONTINUE")) || crate::db::build_parked(&e) => {
                            crate::db::drive_build_until(&me.db, ty, name, &me.env, None, &stop)
                        }
                        Err(e) => Err(e),
                    };
                    crate::trace_mark(&format!("build {ty}/{name}: stepped {}", r.as_ref().map_or_else(|e| e.code.clone().unwrap_or_default(), |_| "ok".into())));
                    // A finished build is published READY on a later turn of okdb's owner: waited for here (a short-lived
                    // process would end before it, and leave the index looking interrupted to the next one).
                    // (taken over: by okdb's own processor in this process, or another process — READY is waited for all
                    // the same: an urgent build is not done until then)
                    let r = match r {
                        Err(e) if e.code.as_deref() == Some("FTS_BUILD_TAKEN_OVER") && !stop() => Ok(()),
                        r => r,
                    };
                    let r = match r {
                        Ok(()) => {
                            let end = Instant::now() + Duration::from_secs(60);
                            let mut got = Ok(());
                            while !stop() && !me.ready_of(ty, name) && Instant::now() < end {
                                match me.db.call("fts", None, "ready", vec![json!(ty), json!(name), json!(me.env), json!(200)]) {
                                    Err(e) if e.code.as_deref() == Some("FTS_READY_TIMEOUT") => {}
                                    Err(e) => {
                                        got = Err(e);
                                        break;
                                    }
                                    Ok(_) => {}
                                }
                            }
                            got
                        }
                        e => e,
                    };
                    crate::trace_mark(&format!("build {ty}/{name}: done {} ready={}", r.as_ref().map_or_else(|e| e.code.clone().unwrap_or_default(), |_| "ok".into()), me.ready_of(ty, name)));
                    match r {
                        // another process (or a reset) took the build over: it is theirs now
                        Err(e) if e.code.as_deref() == Some("FTS_BUILD_TAKEN_OVER") => {}
                        Err(e) if !stop() => {
                            crate::store::purge_reads(&me.access);
                            (me.log)(&format!("[okcode] {name} index build: {} (grep uses its other paths; okdb retries it later)", e.message));
                        }
                        _ => {}
                    }
                }
                // okdb may have scheduled a rebuild of its own of an index it found interrupted at its open (after this
                // build began): stepped to the end too — left parked, it is abandoned at close and leaves the index
                // `resetting` for the next process.
                for (ty, name) in &all {
                    if stop() {
                        return;
                    }
                    let r = crate::db::drive_build_until(&me.db, ty, name, &me.env, None, &stop);
                    crate::trace_mark(&format!("build {ty}/{name}: final step {} ready={}", r.as_ref().map_or_else(|e| e.code.clone().unwrap_or_default(), |_| "ok".into()), me.ready_of(ty, name)));
                }
            })
            .ok();
    }

    /// Ask a build to stop at its next step, without waiting for it (close(), before it waits for the calls in flight:
    /// a sync waiting for the build then returns).
    pub fn halt(&self) {
        self.stop.store(true, Ordering::SeqCst);
        crate::store::purge_reads(&self.access);
    }

    /// Stop a build and wait until it let go of the db (not on the JS thread of an attached instance: the build may be
    /// waiting for it).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        crate::store::purge_reads(&self.access);
        if self.db.on_js_thread() {
            return;
        }
        let h = lock(&self.thread).take();
        if let Some(h) = h {
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
    }

    /// Wait for the background build (an explicit sync or flush; the CLI). Never on the JS thread of an attached
    /// instance: the build may be waiting for it.
    pub fn wait(&self) {
        if self.db.on_js_thread() {
            return;
        }
        while self.active() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// What an earlier okcode (3e82d02) left: its build lease row (dead once it has not beaten for 30 s, or its process
    /// in our pid namespace is gone) and spool files of processes that are gone (normally unlinked at once).
    pub fn clean_legacy(&self, store_dir: &Path) {
        let row = self.db.call("env", Some(&self.env), "get", vec![json!(META), json!("fts.build")]).unwrap_or(Value::Null);
        let beat = row.get("beat").and_then(Value::as_u64).unwrap_or(0);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        let ns = std::fs::read_link("/proc/self/ns/pid").ok().map(|p| p.to_string_lossy().into_owned());
        let gone = row.get("ns").and_then(Value::as_str).is_some_and(|n| Some(n) == ns.as_deref())
            && row.get("pid").and_then(Value::as_u64).is_some_and(|p| !Path::new(&format!("/proc/{p}")).exists());
        if row.is_object() && (row.get("owner").is_none_or(Value::is_null) || gone || now.saturating_sub(beat) > 30_000) {
            let _ = self.db.call("env", Some(&self.env), "commit", vec![json!([{ "action": "remove", "args": [META, "fts.build"] }])]);
        }
        for f in std::fs::read_dir(store_dir).into_iter().flatten().flatten() {
            let n = f.file_name().to_string_lossy().into_owned();
            let pid = n.strip_prefix(".okcode-spool-").and_then(|r| r.split('-').next()).and_then(|p| p.parse::<u32>().ok());
            if pid.is_some_and(|p| Path::new("/proc/self").exists() && !Path::new(&format!("/proc/{p}")).exists()) {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
}
