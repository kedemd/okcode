//! Builds of the content full-text indexes (`text`, `tri`) over a store that already has rows.
//!
//! okdb scans the rows and asks the `content` resolver for each text. A resolver answer
//! FIELD_RESOLVER_PENDING throws okdb's whole build job away (the retry is a clearing `reset`), so a
//! resolver that reads on demand re-reads everything before the miss on every miss — on a large store
//! that never ends. Here every text is read ONCE, before the build, on this module's own thread (never
//! the db owner, never the JS thread) into a spool file; the resolver answers from it. A row that changes
//! meanwhile misses, is read once, and restarts only okdb's scan.
//!
//! One builder per store across processes: a lease row in META (version-checked, with a heartbeat). An
//! okdb open in ANOTHER process clears a half-built index by itself (it cannot resolve `content`); the
//! builder sees the index's `updated` stamp move between its steps and starts over, and the finished
//! trigram index is audited before anyone trusts it (`usable`: READY and no lease row).
use crate::db::DbHost;
use crate::error::{Error, Result};
use crate::store::{LogFn, TextSource, FILES, META, TRI_NAME};
use okcode_analysis::access::Access;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LEASE_KEY: &str = "fts.build";
/// A lease whose heartbeat is older than this is dead.
const LEASE_TTL_MS: u64 = 30_000;
const BEAT: Duration = Duration::from_secs(3);
/// Wait before a background build starts: a short-lived process (one CLI command) never begins one.
const START_DELAY: Duration = Duration::from_millis(500);
/// Read batches of the spool fill: bounded in files and in bytes (recorded sizes).
const FILL_FILES: usize = 128;
const FILL_BYTES: u64 = 8 << 20;
/// okdb steps that only wait for its flush: give up after this long without one working step.
const STALL: Duration = Duration::from_secs(120);
/// Restarts of one build (changed rows, a peer's open that cleared it) before it counts as failed.
const MAX_RESTARTS: usize = 40;
/// Failed builds this process retries before leaving it to the next open.
const MAX_ATTEMPTS: u32 = 6;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Delay before the next attempt after `fails` consecutive unsuccessful ones (0 and 1: at once, so a
/// killed build is rebuilt by the next open).
pub fn backoff_ms(fails: u32) -> u64 {
    match fails {
        0 | 1 => 0,
        n => (15_000u64 << (n - 2).min(6)).min(900_000),
    }
}

// ───────────────────────── the spool ─────────────────────────

/// Texts of one build on disk, by rel and hash. The file has no name (unix: unlinked at once), so a
/// killed process leaves nothing behind.
pub struct Spool {
    file: File,
    len: u64,
    map: HashMap<String, (String, u64, usize)>,
}

static SPOOL_N: AtomicU64 = AtomicU64::new(0);

impl Spool {
    pub fn new(dir: &Path) -> std::io::Result<Spool> {
        let name = format!(".okcode-spool-{}-{}", std::process::id(), SPOOL_N.fetch_add(1, Ordering::SeqCst));
        let mut last = None;
        for d in [dir.to_path_buf(), std::env::temp_dir()] {
            let p = d.join(&name);
            let mut o = std::fs::OpenOptions::new();
            o.read(true).write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            #[cfg(windows)]
            std::os::windows::fs::OpenOptionsExt::custom_flags(&mut o, 0x0400_0000); // FILE_FLAG_DELETE_ON_CLOSE
            match o.open(&p) {
                Ok(file) => {
                    #[cfg(unix)]
                    let _ = std::fs::remove_file(&p);
                    return Ok(Spool { file, len: 0, map: HashMap::new() });
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.expect("tried"))
    }
    fn has(&self, rel: &str, hash: &str) -> bool {
        self.map.get(rel).is_some_and(|(h, _, _)| h == hash)
    }
    pub fn put(&mut self, rel: &str, hash: &str, text: &str) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(self.len))?;
        self.file.write_all(text.as_bytes())?;
        self.map.insert(rel.to_string(), (hash.to_string(), self.len, text.len()));
        self.len += text.len() as u64;
        Ok(())
    }
    pub fn get(&mut self, rel: &str, hash: &str) -> Option<String> {
        let (_, at, n) = self.map.get(rel).filter(|(h, _, _)| h == hash)?.clone();
        let mut buf = vec![0u8; n];
        self.file.seek(SeekFrom::Start(at)).ok()?;
        self.file.read_exact(&mut buf).ok()?;
        String::from_utf8(buf).ok()
    }
}

// ───────────────────────── the builder ─────────────────────────

#[derive(Default, Clone, Debug)]
pub struct Progress {
    /// 'idle' | 'waiting' | 'reading' | 'indexing' | 'failed'
    pub phase: &'static str,
    pub index: &'static str,
    pub read: usize,
    pub total: usize,
    pub error: Option<String>,
    pub next_at: u64,
    /// files read through the facade by builds of this store (tests assert on it)
    pub files_read: u64,
}

pub struct Builder {
    db: Arc<DbHost>,
    env: String,
    access: Arc<dyn Access>,
    text: Arc<RwLock<Option<TextSource>>>,
    log: LogFn,
    owner: String,
    /// a build owns the resolver: misses are recorded, not read there
    active: AtomicBool,
    stop: AtomicBool,
    wake: (Mutex<()>, Condvar),
    spool: Mutex<Option<Spool>>,
    misses: Mutex<HashMap<String, String>>,
    /// one build at a time in this process
    run: Mutex<()>,
    prog: Mutex<Progress>,
    beat: Mutex<Option<Instant>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// the last `usable` answer that was true, and when
    usable_at: Mutex<Option<Instant>>,
}

enum Lease {
    Mine,
    Held,
    Backoff(u64),
}

fn stopped() -> Error {
    Error::code("OKCODE_BUILD_STOPPED", "the index build was stopped")
}

fn is_stopped(e: &Error) -> bool {
    matches!(e.code.as_deref(), Some("OKCODE_BUILD_STOPPED") | Some("INVALID_STATE") | Some("CLOSED"))
}

/// This process's pid namespace (linux), so a dead pid is only believed within it.
fn pid_ns() -> Option<String> {
    std::fs::read_link("/proc/self/ns/pid").ok().map(|p| p.to_string_lossy().into_owned())
}

pub fn lease_live(v: &Value) -> bool {
    if v.get("owner").and_then(Value::as_str).is_none() {
        return false;
    }
    if now_ms().saturating_sub(v.get("beat").and_then(Value::as_u64).unwrap_or(0)) > LEASE_TTL_MS {
        return false;
    }
    match (v.get("ns").and_then(Value::as_str), pid_ns(), v.get("pid").and_then(Value::as_u64)) {
        (Some(a), Some(b), Some(pid)) if a == b => Path::new(&format!("/proc/{pid}")).exists(),
        _ => true,
    }
}

impl Builder {
    pub fn new(db: Arc<DbHost>, env: String, access: Arc<dyn Access>, text: Arc<RwLock<Option<TextSource>>>, log: LogFn) -> Arc<Builder> {
        static N: AtomicU64 = AtomicU64::new(0);
        Arc::new(Builder {
            owner: format!("{}-{}-{}", std::process::id(), now_ms(), N.fetch_add(1, Ordering::SeqCst)),
            db,
            env,
            access,
            text,
            log,
            active: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            wake: (Mutex::new(()), Condvar::new()),
            spool: Mutex::new(None),
            misses: Mutex::new(HashMap::new()),
            run: Mutex::new(()),
            prog: Mutex::new(Progress { phase: "idle", ..Default::default() }),
            beat: Mutex::new(None),
            thread: Mutex::new(None),
            usable_at: Mutex::new(None),
        })
    }

    pub fn active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }
    pub fn progress(&self) -> Progress {
        lock(&self.prog).clone()
    }
    fn set(&self, f: impl FnOnce(&mut Progress)) {
        f(&mut lock(&self.prog));
    }

    /// The resolver's question during a build: the spooled text; None = miss (recorded; the driver reads it).
    pub fn resolve(&self, rel: &str, hash: &str) -> Option<String> {
        if let Some(t) = lock(&self.spool).as_mut().and_then(|s| s.get(rel, hash)) {
            return Some(t);
        }
        lock(&self.misses).insert(rel.to_string(), hash.to_string());
        None
    }

    fn check(&self) -> Result<()> {
        if self.stop.load(Ordering::SeqCst) {
            return Err(stopped());
        }
        Ok(())
    }

    /// Sleep that `stop` interrupts.
    fn nap(&self, d: Duration) -> Result<()> {
        let end = Instant::now() + d;
        let mut g = lock(&self.wake.0);
        loop {
            self.check()?;
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            g = self.wake.1.wait_timeout(g, end - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn fts(&self, method: &str, args: Vec<Value>) -> Result<Value> {
        self.db.raw_call("fts", None, method, args)
    }

    /// fts.list's entry of `name` on FILES.
    pub fn entry(&self, name: &str) -> Option<Value> {
        let l = self.fts("list", vec![json!(FILES), json!(self.env)]).ok()?;
        l.as_array()?.iter().find(|x| x.get("name").and_then(Value::as_str) == Some(name)).cloned()
    }
    fn status(&self, name: &str) -> Option<String> {
        self.entry(name)?.get("status").and_then(Value::as_str).map(String::from)
    }

    /// READY, and what it should be: an okdb open racing a drop can leave an entry named `tri` that is an empty
    /// WORD index.
    pub fn ready(&self, name: &str) -> bool {
        self.entry(name).is_some_and(|e| {
            e.get("status").and_then(Value::as_str) == Some("ready") && (name != TRI_NAME || e.get("config").and_then(|c| c.get("kind")).and_then(Value::as_str) == Some("trigram"))
        })
    }

    // ── the lease ──

    fn lease_row(&self) -> (Value, Option<u64>) {
        let e = self.db.call("env", Some(&self.env), "getEntry", vec![json!(META), json!(LEASE_KEY)]).unwrap_or(Value::Null);
        (e.get("value").cloned().unwrap_or(Value::Null), e.get("version").and_then(Value::as_u64))
    }
    /// The lease row as stored (status()).
    pub fn lease(&self) -> Value {
        self.lease_row().0
    }
    fn put_lease(&self, v: Value, ver: Option<u64>) -> bool {
        let act = match ver {
            Some(n) => json!({ "action": "put", "args": [META, LEASE_KEY, v, { "ifVersion": n }] }),
            None => json!({ "action": "create", "args": [META, LEASE_KEY, v] }),
        };
        self.db.call("env", Some(&self.env), "commit", vec![json!([act])]).is_ok()
    }
    fn held_row(&self, fails: u32) -> Value {
        json!({ "owner": self.owner, "pid": std::process::id(), "ns": pid_ns(), "beat": now_ms(), "fails": fails })
    }
    /// `force`: a caller asked for it now (reset): the backoff does not apply.
    fn acquire(&self, force: bool) -> Lease {
        let (row, ver) = self.lease_row();
        if lease_live(&row) && row["owner"] != json!(self.owner) {
            return Lease::Held;
        }
        let fails = row.get("fails").and_then(Value::as_u64).unwrap_or(0) as u32;
        let next = row.get("nextAt").and_then(Value::as_u64).unwrap_or(0);
        // (a clock set back must not park it: a wait longer than the longest backoff is ignored)
        if !force && next > now_ms() && next - now_ms() <= backoff_ms(u32::MAX) {
            return Lease::Backoff(next);
        }
        // Counted at the start, cleared by success or a clean stop: a build that keeps killing the process backs off too.
        if self.put_lease(self.held_row(fails + 1), ver) {
            *lock(&self.beat) = Some(Instant::now());
            Lease::Mine
        } else {
            Lease::Held
        }
    }
    /// Heartbeat (rate-limited); Err = the lease was lost.
    fn keep(&self) -> Result<()> {
        if lock(&self.beat).is_some_and(|t| t.elapsed() < BEAT) {
            return Ok(());
        }
        let (row, ver) = self.lease_row();
        if row.get("owner") != Some(&json!(self.owner)) {
            return Err(Error::code("OKCODE_BUILD_LOST", "another process took the index build over"));
        }
        let fails = row.get("fails").and_then(Value::as_u64).unwrap_or(1) as u32;
        if !self.put_lease(self.held_row(fails), ver) {
            return Err(Error::code("OKCODE_BUILD_LOST", "another process took the index build over"));
        }
        *lock(&self.beat) = Some(Instant::now());
        Ok(())
    }
    fn release(&self, outcome: &Result<()>) {
        let (row, ver) = self.lease_row();
        if row.get("owner") != Some(&json!(self.owner)) {
            return;
        }
        let fails = row.get("fails").and_then(Value::as_u64).unwrap_or(1) as u32;
        match outcome {
            Ok(()) => {
                let _ = self.db.call("env", Some(&self.env), "commit", vec![json!([{ "action": "remove", "args": [META, LEASE_KEY] }])]);
            }
            Err(e) if is_stopped(e) => {
                // a clean stop is not a failure
                let f = fails.saturating_sub(1);
                if f == 0 {
                    let _ = self.db.call("env", Some(&self.env), "commit", vec![json!([{ "action": "remove", "args": [META, LEASE_KEY] }])]);
                } else {
                    self.put_lease(json!({ "owner": null, "fails": f, "nextAt": 0 }), ver);
                }
            }
            Err(e) => {
                let next = now_ms() + backoff_ms(fails);
                self.put_lease(json!({ "owner": null, "fails": fails, "nextAt": next, "error": e.message }), ver);
                self.set(|p| p.next_at = next);
            }
        }
    }
    /// Another process holds a live lease.
    pub fn held_elsewhere(&self) -> bool {
        let row = self.lease();
        lease_live(&row) && row["owner"] != json!(self.owner)
    }

    /// The trigram index may be asked: READY, and no build (here or elsewhere) has yet to vouch for it.
    /// A true answer is kept for a second (it can only turn into "okdb answers null", never unsound).
    pub fn usable(&self) -> bool {
        if self.active() {
            return false;
        }
        if lock(&self.usable_at).is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return true;
        }
        let ok = self.ready(TRI_NAME) && self.lease().get("owner").and_then(Value::as_str).is_none();
        *lock(&self.usable_at) = ok.then(Instant::now);
        ok
    }

    // ── reading ──

    /// Read every indexable row's text the spool lacks, in bounded batches.
    fn fill(&self) -> Result<()> {
        self.set(|p| (p.phase, p.read, p.total) = ("reading", 0, 0));
        {
            let mut g = lock(&self.spool);
            if g.is_none() {
                *g = Some(Spool::new(self.db.path()).map_err(|e| Error::msg(format!("spool: {e}")))?);
            }
        }
        let total = self.db.call("env", Some(&self.env), "getCount", vec![json!(FILES), json!({})]).ok().and_then(|v| v.as_u64()).unwrap_or(0);
        self.set(|p| p.total = total as usize);
        let mut after: Option<String> = None;
        loop {
            self.check()?;
            let mut o = json!({ "limit": 1000 });
            if let Some(k) = &after {
                o["start"] = json!(k);
                o["exclusiveStart"] = json!(true);
            }
            let page = self.db.call("env", Some(&self.env), "getRange", vec![json!(FILES), o])?;
            let rows = page.as_array().cloned().unwrap_or_default();
            let n = rows.len();
            after = rows.last().and_then(|r| r.get("key")).and_then(Value::as_str).map(String::from);
            let (mut batch, mut bytes) = (Vec::new(), 0u64);
            for r in &rows {
                let v = &r["value"];
                if let Some(rel) = v.get("rel").and_then(Value::as_str) {
                    if v.get("indexed") != Some(&Value::Bool(false)) {
                        batch.push((rel.to_string(), v.get("hash").and_then(Value::as_str).unwrap_or("").to_string()));
                        bytes += v.get("size").and_then(Value::as_u64).unwrap_or(0);
                    }
                }
                if batch.len() >= FILL_FILES || bytes >= FILL_BYTES {
                    self.read_into(std::mem::take(&mut batch))?;
                    bytes = 0;
                }
            }
            self.read_into(batch)?;
            self.set(|p| p.read += n);
            if n < 1000 || after.is_none() {
                return Ok(());
            }
        }
    }

    fn read_into(&self, want: Vec<(String, String)>) -> Result<()> {
        self.check()?;
        self.keep()?;
        let source = self.text.read().ok().and_then(|g| g.clone());
        let io = |e: std::io::Error| Error::msg(format!("spool: {e}"));
        let mut need = Vec::new();
        for (rel, hash) in want {
            if lock(&self.spool).as_ref().is_some_and(|s| s.has(&rel, &hash)) {
                continue;
            }
            // the workspace may hold it already, but may evict it before okdb asks
            match source.as_ref().and_then(|s| s(&rel, &hash)) {
                Some(t) => {
                    if let Some(s) = lock(&self.spool).as_mut() {
                        s.put(&rel, &hash, &t).map_err(io)?;
                    }
                }
                None => need.push((rel, hash)),
            }
        }
        if need.is_empty() {
            return Ok(());
        }
        let rels: Vec<String> = need.iter().map(|(r, _)| r.clone()).collect();
        self.set(|p| p.files_read += rels.len() as u64);
        let mut got: HashMap<String, Vec<u8>> = self.access.read(&rels).map_err(Error::msg)?.into_iter().collect();
        let mut g = lock(&self.spool);
        let Some(s) = g.as_mut() else { return Err(stopped()) };
        for (rel, hash) in need {
            // unreadable/missing: no content, as the resolver answers
            let buf = got.remove(&rel).unwrap_or_default();
            s.put(&rel, &hash, &String::from_utf8_lossy(&buf)).map_err(io)?;
        }
        Ok(())
    }

    // ── building ──

    /// Abort a build this process has parked (it is stopping): dropped, then stepped once so okdb settles the
    /// job (and resumes the type's processor) instead of finishing it on the owner thread. Not while a peer's open is
    /// failing its own build of it: the status it records last would recreate a dropped entry.
    fn abandon(&self, name: &str, stamp: Option<&Value>) {
        for _ in 0..100 {
            let e = self.entry(name).unwrap_or(Value::Null);
            let st = e.get("status").and_then(Value::as_str);
            if st == Some("error") || st.is_none() || stamp.map_or(true, |s| e.get("updated") == Some(s)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.fts("drop", vec![json!(FILES), json!(name), json!(self.env)]);
        for _ in 0..1000 {
            match self.fts("buildStep", vec![json!(FILES), json!(name), json!(self.env)]) {
                Err(e) if matches!(e.code.as_deref(), Some("FTS_BUILD_CONTINUE") | Some("BUILD_CONTINUE")) => std::thread::sleep(Duration::from_millis(2)),
                _ => return,
            }
        }
    }

    /// Build `name` from scratch until okdb reports it READY.
    fn drive(&self, name: &'static str, config: &Value) -> Result<()> {
        self.set(|p| (p.phase, p.index) = ("indexing", name));
        for _restart in 0..MAX_RESTARTS {
            self.check()?;
            self.keep()?;
            let at = (json!(FILES), json!(name), json!(self.env));
            let present = self.fts("has", vec![at.0.clone(), at.1.clone(), at.2.clone()])? == json!(true);
            let mut slice = Instant::now();
            let mut res = if present {
                self.fts("reset", vec![at.0.clone(), at.1.clone(), json!(true), at.2.clone()])
            } else {
                self.fts("ensure", vec![at.0.clone(), at.1.clone(), config.clone(), at.2.clone()])
            };
            let mut stamp: Option<Value> = None;
            let mut tainted = false;
            let mut worked = Instant::now();
            let restart = loop {
                match res {
                    Ok(_) => break false,
                    Err(e) if matches!(e.code.as_deref(), Some("FTS_BUILD_CONTINUE") | Some("BUILD_CONTINUE")) => {
                        if e.extra.get("details").and_then(|d| d.get("wait")) == Some(&Value::Bool(true)) {
                            if worked.elapsed() > STALL {
                                self.abandon(name, stamp.as_ref());
                                return Err(Error::code("FTS_READY_TIMEOUT", format!("the {name} build made no progress for {}s", STALL.as_secs())));
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        } else {
                            worked = Instant::now();
                        }
                        if let Err(e) = self.check() {
                            self.abandon(name, stamp.as_ref());
                            return Err(e);
                        }
                        self.keep()?; // lost: the index is another builder's now, hands off
                        let ent = self.entry(name).unwrap_or(Value::Null);
                        let building = matches!(ent.get("status").and_then(Value::as_str), Some("resetting") | Some("creating"));
                        let upd = ent.get("updated").cloned().unwrap_or(Value::Null);
                        // Another process's open cleared it under us. The job is stepped to its end (a `reset` now would
                        // make okdb run the rest of it in one go on the owner thread; a drop races the peer's last
                        // status write) and then done again: nobody trusts its READY while the lease row stands.
                        if !building || stamp.as_ref().is_some_and(|s| *s != upd) {
                            tainted = true;
                        }
                        if building {
                            stamp.get_or_insert(upd);
                        }
                        // the owner may be the host's JS thread: leave it a share of the time
                        std::thread::sleep((slice.elapsed() / 2).min(Duration::from_millis(40)));
                        slice = Instant::now();
                        res = self.fts("buildStep", vec![at.0.clone(), at.1.clone(), at.2.clone()]);
                    }
                    Err(e) if e.code.as_deref() == Some("FIELD_RESOLVER_PENDING") => {
                        // okdb gave the job up. READY already: only the replay of writes that landed during the
                        // build is left, which the type's processor does (the index reports them as pending).
                        if self.status(name).as_deref() == Some("ready") {
                            break false;
                        }
                        let want: Vec<(String, String)> = std::mem::take(&mut *lock(&self.misses)).into_iter().collect();
                        if want.is_empty() {
                            self.nap(Duration::from_millis(50))?;
                        }
                        for c in want.chunks(FILL_FILES) {
                            self.read_into(c.to_vec())?;
                        }
                        break true;
                    }
                    Err(e) => return Err(e),
                }
            };
            if restart || tainted {
                continue;
            }
            let ent = self.entry(name).unwrap_or(Value::Null);
            if self.ready(name) {
                if name != TRI_NAME || self.audit() {
                    return Ok(());
                }
                continue;
            }
            let why = ent.get("error").and_then(|e| e.get("message")).and_then(Value::as_str).unwrap_or("the build did not finish");
            // an error another process's open recorded ("no resolver …") is not this build's: start over
            if why.contains("no resolver is registered") {
                self.nap(Duration::from_millis(200))?;
                continue;
            }
            return Err(Error::msg(why.to_string()));
        }
        Err(Error::msg(format!("the {name} build kept being interrupted (files changing, or other processes opening the store)")))
    }

    /// The finished trigram index holds its FIRST documents: a clear by another process's open at any point
    /// of the scan would have lost them, whatever the status says.
    fn audit(&self) -> bool {
        let Ok(page) = self.db.call("env", Some(&self.env), "getRange", vec![json!(FILES), json!({ "limit": 200 })]) else { return false };
        let mut checked = 0;
        for r in page.as_array().into_iter().flatten() {
            let v = &r["value"];
            let (Some(rel), Some(hash)) = (v.get("rel").and_then(Value::as_str), v.get("hash").and_then(Value::as_str)) else { continue };
            let Some(text) = lock(&self.spool).as_mut().and_then(|s| s.get(rel, hash)) else { continue };
            let Some(needle) = text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').find(|w| w.len() >= 4 && w.len() <= 64) else { continue };
            let o = json!({ "limit": 9_007_199_254_740_991u64, "detail": true });
            let Ok(a) = self.fts("contains", vec![json!(FILES), json!(TRI_NAME), json!(needle), o, json!(self.env)]) else { return false };
            let hit = ["keys", "unvouched", "pending"].iter().any(|k| a.get(*k).and_then(Value::as_array).is_some_and(|l| l.iter().any(|x| x.as_str() == Some(rel))));
            if !hit {
                return false;
            }
            checked += 1;
            if checked >= 3 {
                break;
            }
        }
        true
    }

    /// Read everything once, then build `names` in order. The lease is held by the caller.
    fn build(&self, names: &[(&'static str, Value)]) -> Result<()> {
        *lock(&self.usable_at) = None;
        self.active.store(true, Ordering::SeqCst);
        let r = (|| {
            self.fill()?;
            for (n, cfg) in names {
                self.drive(n, cfg)?;
            }
            Ok(())
        })();
        if r.as_ref().is_err_and(is_stopped) && self.status(TRI_NAME).is_some_and(|s| s == "resetting" || s == "creating") && self.lease()["owner"] == json!(self.owner) {
            // stopped between two restarts: leave no half-built index for the next open to trip over
            let _ = self.fts("drop", vec![json!(FILES), json!(TRI_NAME), json!(self.env)]);
        }
        self.active.store(false, Ordering::SeqCst);
        *lock(&self.spool) = None;
        lock(&self.misses).clear();
        r
    }

    /// Build now, on this thread. Waits for a build in this process or another (as long as its lease lives).
    pub fn build_now(&self, names: &[(&'static str, Value)]) -> Result<()> {
        let _g = lock(&self.run);
        loop {
            match self.acquire(true) {
                Lease::Mine => break,
                _ => self.nap(Duration::from_millis(200))?,
            }
        }
        let r = self.build(names);
        self.release(&r);
        self.settle(&r);
        r
    }

    fn settle(&self, r: &Result<()>) {
        self.set(|p| match r {
            Ok(()) => (p.phase, p.error, p.next_at) = ("idle", None, 0),
            Err(e) if is_stopped(e) => p.phase = "idle",
            Err(e) => (p.phase, p.error) = ("failed", Some(e.message.clone())),
        });
    }

    /// Bring `wanted` (those not READY) up in the background, with backoff; returns at once.
    pub fn start(self: &Arc<Self>, wanted: Vec<(&'static str, Value)>) {
        let mut t = lock(&self.thread);
        if t.is_some() || self.stop.load(Ordering::SeqCst) {
            return;
        }
        self.set(|p| p.phase = "waiting");
        let me = self.clone();
        *t = std::thread::Builder::new().name("okcode-fts-build".into()).spawn(move || me.background(wanted)).ok();
    }

    fn background(&self, wanted: Vec<(&'static str, Value)>) {
        let mut attempts = 0;
        if self.nap(START_DELAY).is_err() {
            return self.set(|p| p.phase = "idle");
        }
        loop {
            if self.check().is_err() {
                return self.set(|p| p.phase = "idle");
            }
            let run = lock(&self.run);
            let leased = self.lease().get("owner").and_then(Value::as_str).is_some();
            // a lease row left by a killed builder: its READY was never vouched for
            let need: Vec<_> = wanted.iter().filter(|(n, _)| !self.ready(n) || (leased && *n == TRI_NAME)).cloned().collect();
            if need.is_empty() {
                return self.set(|p| p.phase = "idle");
            }
            let wait = match self.acquire(false) {
                Lease::Held => Duration::from_secs(2),
                Lease::Backoff(t) => {
                    self.set(|p| p.next_at = t);
                    Duration::from_millis(t.saturating_sub(now_ms()).max(100))
                }
                Lease::Mine => {
                    let r = self.build(&need);
                    self.release(&r);
                    self.settle(&r);
                    match r {
                        Ok(()) => return,
                        Err(e) if is_stopped(&e) => return,
                        Err(e) => {
                            attempts += 1;
                            (self.log)(&format!("[okcode] {} index build failed (attempt {attempts}; grep uses its other paths): {}", need[0].0, e.message));
                            if attempts >= MAX_ATTEMPTS {
                                return;
                            }
                            Duration::from_millis(1000)
                        }
                    }
                }
            };
            drop(run);
            if self.nap(wait).is_err() {
                return self.set(|p| p.phase = "idle");
            }
        }
    }

    /// Stop a build and wait until it let go of the db (not on the JS thread of an attached instance: the
    /// builder may be waiting for it).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        {
            let _g = lock(&self.wake.0);
            self.wake.1.notify_all();
        }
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

    /// Wait for the background build (the CLI's `sync`): `tick` is called about twice a second.
    pub fn wait(&self, mut tick: impl FnMut(&Progress)) {
        loop {
            let done = match lock(&self.thread).as_ref() {
                None => true,
                Some(h) => h.is_finished(),
            };
            let p = self.progress();
            if done || p.next_at > now_ms() {
                return;
            }
            tick(&p);
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backoff_is_bounded_and_immediate_first() {
        assert_eq!((backoff_ms(0), backoff_ms(1)), (0, 0));
        assert!(backoff_ms(2) >= 10_000);
        let mut last = 0;
        for f in 0..100 {
            assert!(backoff_ms(f) >= last && backoff_ms(f) <= 900_000);
            last = backoff_ms(f);
        }
    }
    #[test]
    fn spool_by_rel_and_hash_leaves_no_file() {
        let d = std::env::temp_dir().join(format!("okcode-spool-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let mut s = Spool::new(&d).unwrap();
        s.put("a", "1", "héllo").unwrap();
        s.put("b", "1", "").unwrap();
        s.put("a", "2", "new").unwrap();
        assert_eq!(s.get("a", "2").as_deref(), Some("new"));
        assert_eq!(s.get("a", "1"), None);
        assert_eq!(s.get("b", "1").as_deref(), Some(""));
        #[cfg(unix)]
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        drop(s);
        std::fs::remove_dir_all(&d).unwrap();
    }
    #[test]
    fn a_lease_dies_with_its_heartbeat_or_its_process() {
        let row = |pid: u64, beat: u64| json!({ "owner": "x", "pid": pid, "ns": pid_ns(), "beat": beat });
        assert!(lease_live(&row(std::process::id() as u64, now_ms())));
        assert!(!lease_live(&row(std::process::id() as u64, now_ms() - LEASE_TTL_MS - 1)));
        if pid_ns().is_some() {
            assert!(!lease_live(&row(u32::MAX as u64, now_ms())));
        }
        assert!(!lease_live(&json!({ "owner": null, "fails": 3 })));
        assert!(!lease_live(&Value::Null));
    }
}
