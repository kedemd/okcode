//! The check before a lookup (docs/DESIGN.md §6): one round trip that tells what moved on disk, new,
//! renamed and deleted files included, and brings the index up to date with it.
use super::scan::{dot_prune, own_transient, Gitignore, Row};
use super::Workspace;
use crate::error::{Error, Result};
use okcode_analysis::access::{Access, CommitOpts, CommitResult, Dialect, DirList, DirRow, ExecOut, ListOpts, ListOut, LockOutcome, StatRow, DEFAULT_SKIP};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use serde_json::Value;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The coarsest directory timestamp there is (FAT: 2 s) and a margin.
const GRANULARITY: Duration = Duration::from_millis(2500);
/// Last changed longer ago than this by the target's clock: no need to see it twice.
const LONG_AGO_S: f64 = 300.0;
const GITIGNORE: &str = ".gitignore";

struct Dir {
    key: String,
    /// when okcode first knew of this key (its own clock)
    first: Instant,
    settled: bool,
}

#[derive(Default)]
struct Tree {
    /// "" = the root
    dirs: HashMap<String, Dir>,
    ignore: Option<StatRow>,
    /// .gitignore's own record, kept by the same rule as a directory's
    ignore_rec: HashMap<String, Dir>,
    ignore_text: String,
    /// the walk that recorded `dirs` was taken in to its end
    valid: bool,
}

#[derive(Default)]
struct Checks {
    running: bool,
    /// when the last good whole check BEGAN, and the write epoch it began in
    ok: Option<(Instant, u64)>,
    /// when the last failed one began
    bad: Option<Instant>,
}

#[derive(Default)]
pub struct FreshState {
    checks: Mutex<Checks>,
    cv: Condvar,
    tree: Mutex<Tree>,
    /// bumped after every write okcode makes through the facade (commit, exec, remove, lock): a check
    /// that began before it says nothing about what came after
    pub(super) epoch: Arc<AtomicU64>,
    /// the recorded paths (and .gitignore, last), rebuilt when the index generation moves
    paths: Mutex<Option<(u64, Arc<Vec<String>>)>>,
    /// the open walk's listing, started at open beside the record load (`start_early_walk`); taken by that walk
    early: Mutex<Option<EarlyWalk>>,
    /// the listing the running open walk took over: when it began, the write epoch then, and the target's wall clock
    /// at its start (`take_early_began`, `early_listing_now`)
    early_used: Mutex<Option<EarlyUsed>>,
}

#[derive(Clone, Copy)]
struct EarlyUsed {
    began: Instant,
    epoch: u64,
    now: Option<f64>,
}

type Listing = (DirList, Option<StatRow>, Instant, Instant);

impl FreshState {
    pub(super) fn join_early(&self) {
        if let Some(e) = lock(&self.early).take() {
            let _ = e.handle.join();
        }
    }

    /// (tests) wait until the early listing's thread is done, leaving it in place
    #[cfg(test)]
    pub(super) fn join_early_wait_for_test(&self) {
        while lock(&self.early).as_ref().is_some_and(|e| !e.handle.is_finished()) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[cfg(test)]
    pub(super) fn no_early_for_test(&self) -> bool {
        lock(&self.early).is_none()
    }
}

/// The listing of the open walk (`fresh_list`'s), already running on a thread of its own.
pub(super) struct EarlyWalk {
    skip: Vec<String>,
    /// when it was started (before its .gitignore stat), and the write epoch then
    began: Instant,
    epoch: u64,
    handle: std::thread::JoinHandle<Option<Listing>>,
}

/// When the calls of this process arrived, if its host says so (the CLI: its one command arrived when the process
/// started, so the walk of its own open is a check that began after the call). None: each call arrives when made.
///
/// PROCESS-GLOBAL and set once: only for a host that runs ONE command and exits. A long-lived mode of the CLI (a
/// server, a REPL, a watch loop, an MCP stdio server) must not set it: every later call would count a check from its
/// first moments as its own, and grep/glob would stop seeing new files after the first `freshnessWindowMs`. Such a mode
/// leaves it unset (each call arrives when made).
static ARRIVAL: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// The host's calls all arrived at `t` (a one-command process: see `ARRIVAL`). Debug builds assert it is set once.
pub fn set_call_arrival(t: Instant) {
    let fresh = ARRIVAL.set(t).is_ok();
    debug_assert!(fresh, "set_call_arrival: a one-command process sets it once (see ARRIVAL)");
}

thread_local! {
    /// this thread's current call was preceded by a good check that began after it arrived:
    /// (workspace, write epoch). Within it the call's own stats are that check's.
    static CHECKED: Cell<Option<(usize, u64)>> = const { Cell::new(None) };
    /// full_scan is on this thread's stack
    static RECORDING: Cell<bool> = const { Cell::new(false) };
    /// a walk on this thread is recording directories
    static PENDING: Cell<Option<(DirList, Option<StatRow>, Instant, Instant)>> = const { Cell::new(None) };
    /// the walk on this thread is the open's own (the first refresh): only it may take the early listing over
    static OPEN_WALK: Cell<bool> = const { Cell::new(false) };
}

/// The walk on this thread is the open's own (`refresh_claimed` of the first refresh).
pub(super) fn open_walk(on: bool) {
    OPEN_WALK.with(|r| r.set(on));
}

pub struct Checked(Option<(usize, u64)>);
impl Drop for Checked {
    fn drop(&mut self) {
        CHECKED.with(|c| c.set(self.0));
    }
}

pub(super) fn recording(on: bool) {
    RECORDING.with(|r| r.set(on));
}

/// A verb's way of saying that what was named is not there.
pub(super) fn missed(r: &Result<Value>) -> bool {
    match r {
        Err(_) => true,
        Ok(v) => v.is_null() || v.get("ok") == Some(&Value::Bool(false)) || v.get("error").is_some_and(|e| !e.is_null()) || v.get("found") == Some(&Value::Bool(false)),
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn parent(p: &str) -> &str {
    p.rsplit_once('/').map_or("", |x| x.0)
}

/// `p` is below directory `d` ("" = everything).
fn below(p: &str, d: &str) -> bool {
    d.is_empty() || (p.len() > d.len() && p.starts_with(d) && p.as_bytes()[d.len()] == b'/')
}

impl Workspace {
    fn fresh_on(&self) -> bool {
        self.caps.tree && self.opts.track_new_files && !self.unindexed
    }

    fn fresh_skip(&self) -> Vec<String> {
        self.opts.skip.clone().unwrap_or_else(|| DEFAULT_SKIP.iter().map(|s| s.to_string()).collect())
    }

    fn me(&self) -> usize {
        self as *const Workspace as usize
    }

    /// The current call was preceded by its own good check, and okcode wrote nothing since: what is
    /// recorded is what is on disk (as of that check), no stat needed.
    pub(super) fn just_checked(&self) -> bool {
        CHECKED.with(|c| c.get()) == Some((self.me(), self.fresh.epoch.load(Ordering::SeqCst)))
    }

    /// Before `method`: the check, when the verb wants one.
    pub(super) fn freshen(&self, method: &str, args: &[Value]) -> Checked {
        let was = CHECKED.with(|c| c.replace(None));
        let window = match method {
            "grep" | "glob" => 0,
            "find" | "ask" | "files" | "symbols" | "outline" | "mentions" | "refs" | "importers" | "callers" | "callees" | "impact" | "docs"
            | "coverage" | "subtypes" | "supertypes" | "structure" | "packages" | "stats" => self.opts.freshness_window_ms,
            _ => return Checked(was),
        };
        let mine = match scope_of(method, args) {
            Some(scope) => self.check_scoped(&scope),
            None => self.check_window(Duration::from_millis(window)),
        };
        CHECKED.with(|c| c.set(mine.map(|e| (self.me(), e))));
        Checked(was)
    }

    pub(super) fn freshen_miss(&self) -> bool {
        let mine = self.check_window(Duration::ZERO);
        CHECKED.with(|c| c.set(mine.map(|e| (self.me(), e))));
        mine.is_some()
    }

    /// A check of `scope` (and the directories above it) alone: never shared, never recorded as a
    /// whole check. Some(epoch it began in) when good.
    fn check_scoped(&self, scope: &[String]) -> Option<u64> {
        if !self.fresh_on() || self.opts.trust_fresh || !lock(&self.fresh.tree).valid {
            return None;
        }
        let e = self.fresh.epoch.load(Ordering::SeqCst);
        self.run_check(Some(scope)).then_some(e)
    }

    pub fn check_fresh(&self, window: Duration) -> bool {
        self.check_window(window).is_some()
    }

    /// A check that began no earlier than `window` before this call, with no write of okcode's since,
    /// went well. Some(its epoch) only if it began after this call arrived (this call's own).
    fn check_window(&self, window: Duration) -> Option<u64> {
        if !self.fresh_on() || self.opts.trust_fresh || !lock(&self.fresh.tree).valid {
            return None; // the open walks; a cold grep must not wait for it
        }
        let arrived = ARRIVAL.get().copied().unwrap_or_else(Instant::now);
        let since = arrived.checked_sub(window).unwrap_or(arrived);
        let begun;
        {
            let mut c = lock(&self.fresh.checks);
            loop {
                let now_e = self.fresh.epoch.load(Ordering::SeqCst);
                if let Some((t, e)) = c.ok.filter(|(t, e)| *t >= since && *e == now_e) {
                    // an older one serves the window, but the call still stats what it quotes
                    return if t >= arrived { Some(e) } else { Some(u64::MAX) };
                }
                if c.bad.is_some_and(|t| t >= arrived) {
                    return None;
                }
                if !c.running {
                    break;
                }
                c = self.fresh.cv.wait(c).unwrap_or_else(|e| e.into_inner());
            }
            c.running = true;
            begun = Instant::now();
        }
        let epoch = self.fresh.epoch.load(Ordering::SeqCst);
        struct Done<'a>(&'a FreshState, Instant, u64, bool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                let mut c = lock(&self.0.checks);
                c.running = false;
                if self.3 {
                    c.ok = Some((self.1, self.2));
                } else {
                    c.bad = Some(self.1);
                }
                self.0.cv.notify_all();
            }
        }
        let mut done = Done(&self.fresh, begun, epoch, false);
        done.3 = self.run_check(None);
        done.3.then_some(epoch)
    }

    /// One check, alone with the walks (`scanning`).
    fn run_check(&self, scope: Option<&[String]>) -> bool {
        // A check stats for itself: no marker of an earlier check (this call's own, before a miss) may
        // stand in for its stats while it runs. Put back after.
        let _own = Checked(CHECKED.with(|c| c.replace(None)));
        {
            let mut f = lock(&self.scan.flags);
            while f.scanning {
                f = self.scan.cv.wait(f).unwrap_or_else(|e| e.into_inner());
            }
            f.scanning = true;
        }
        struct Claim<'a>(&'a Workspace);
        impl Drop for Claim<'_> {
            fn drop(&mut self) {
                lock(&self.0.scan.flags).scanning = false;
                self.0.scan.cv.notify_all();
            }
        }
        let _claim = Claim(self);
        let before = self.read_ix().generation;
        let ok = match self.check_once(scope) {
            Ok(()) => true,
            Err(e) => {
                if std::env::var("OKCODE_TRACE_FRESH").is_ok() {
                    eprintln!("TRACE fresh check failed: {}", e.message);
                }
                false
            }
        };
        // What it found is searchable in the store before the verb looks there.
        if self.read_ix().generation != before && self.store.is_some() {
            let _ = self.flush();
            // what it took in reaches the call graph in the background, as after a refresh (the next question
            // settles the rest)
            self.relink_soon();
        }
        ok
    }

    /// The recorded paths, .gitignore last; shared until the index changes.
    fn recorded_paths(&self) -> Arc<Vec<String>> {
        let ix = self.read_ix();
        let mut c = lock(&self.fresh.paths);
        if let Some((g, p)) = c.as_ref().filter(|(g, _)| *g == ix.generation) {
            let _ = g;
            return p.clone();
        }
        let mut v: Vec<String> = Vec::with_capacity(ix.files.len() + 1);
        v.extend(ix.files.keys().cloned());
        v.push(GITIGNORE.into());
        let p = Arc::new(v);
        *c = Some((ix.generation, p.clone()));
        p
    }

    fn check_once(&self, scope: Option<&[String]>) -> Result<()> {
        let all = self.recorded_paths();
        // In scope: a file below (or equal to) a scope path; a directory below one, or above one (a
        // scope directory that appears, vanishes or moves changes a key above it). Always the root.
        let in_scope = |p: &str| scope.is_none_or(|s| s.iter().any(|d| p == d || below(p, d)));
        let scoped: Option<Vec<String>> = scope.map(|_| {
            let mut v: Vec<String> = all[..all.len() - 1].iter().filter(|p| in_scope(p)).cloned().collect();
            v.push(GITIGNORE.into());
            v
        });
        let ask: &[String] = scoped.as_deref().unwrap_or(&all);
        let paths = &ask[..ask.len() - 1];
        let (dirs, unsettled, keys, ignore, young_ignore) = {
            let t = lock(&self.fresh.tree);
            if !t.valid {
                return Err(Error::msg("no recorded tree"));
            }
            let dirs: Vec<String> = t.dirs.keys().filter(|d| d.is_empty() || in_scope(d) || scope.is_some_and(|s| s.iter().any(|x| below(x, d)))).cloned().collect();
            let unsettled: Vec<bool> = dirs.iter().map(|d| !t.dirs[d].settled).collect();
            let keys: Vec<String> = dirs.iter().map(|d| t.dirs[d].key.clone()).collect();
            let young = t.ignore_rec.values().any(|d| !d.settled);
            (dirs, unsettled, keys, t.ignore.clone(), young)
        };
        let (mut rows, now_keys) = self.access.stat_tree(ask, &dirs).map_err(Error::msg)?.ok_or_else(|| Error::msg("not supported"))?;
        if rows.len() != ask.len() || now_keys.len() != dirs.len() {
            return Err(Error::msg("statTree: not an answer to the question"));
        }
        let now_ignore = rows.pop();
        let dirty: Vec<String> = dirs.iter().enumerate().filter(|(i, _)| unsettled[*i] || now_keys[*i].as_deref() != Some(keys[*i].as_str())).map(|(_, d)| d.clone()).collect();
        // Nothing can be said of a tree whose root is gone.
        if dirs.iter().zip(&now_keys).any(|(d, k)| d.is_empty() && k.is_none()) {
            return Err(Error::msg("the workspace root cannot be read"));
        }
        if now_ignore != ignore || young_ignore || (dirty.len() > 64 && dirty.len() * 4 > dirs.len()) {
            return self.check_full();
        }
        if !dirty.is_empty() && !self.check_dirs(&dirty)? {
            return self.check_full();
        }
        // Edits to files already known (what check_dirs took in or dropped no longer differs).
        let ix = self.read_ix();
        let moved: Vec<String> = paths
            .iter()
            .zip(&rows)
            .filter(|(p, row)| {
                ix.files.get(*p).is_some_and(|f| match row {
                    StatRow::Found { size, mtime, .. } => f.size != *size || f.mtime != Some(*mtime),
                    StatRow::Missing => true,
                })
            })
            .map(|(p, _)| p.clone())
            .collect();
        drop(ix);
        if !moved.is_empty() {
            let r = self.verify(&moved, true)?;
            if r.unverified {
                return Err(Error::msg("could not verify"));
            }
        }
        Ok(())
    }

    fn check_full(&self) -> Result<()> {
        if std::env::var("OKCODE_TRACE_FRESH").is_ok() {
            eprintln!("TRACE fresh full walk");
        }
        let r = self.full_scan(false, false);
        self.fresh_scanned(r.is_ok());
        r?;
        if !lock(&self.fresh.tree).valid {
            return Err(Error::msg("the walk recorded no directories"));
        }
        Ok(())
    }

    /// List `dirty` again and take in the difference. False: too tangled (a full walk is simpler).
    fn check_dirs(&self, dirty: &[String]) -> Result<bool> {
        let skip = self.fresh_skip();
        let began = Instant::now();
        let got = self.access.list_dirs(dirty, false, &skip).map_err(Error::msg)?.ok_or_else(|| Error::msg("not supported"))?;
        let ended = Instant::now();
        let asked: HashSet<&str> = dirty.iter().map(String::as_str).collect();
        let ignored = Gitignore::compile(&lock(&self.fresh.tree).ignore_text);
        let usable = |p: &str| !p.contains('\u{FFFD}') && !dot_prune().is_match(&format!("{p}/")) && !ignored.matches(p) && self.access.check_path(p).is_ok();
        let listed: HashMap<&str, &DirRow> = got.dirs.iter().map(|d| (d.path.as_str(), d)).collect();

        let mut t = lock(&self.fresh.tree);
        let gone: HashSet<String> = {
            // Vanished: a recorded directory asked about and not there, or whose listed parent lacks it.
            let mut gone: HashSet<String> = t
                .dirs
                .keys()
                .filter(|d| !d.is_empty() && !listed.contains_key(d.as_str()) && (asked.contains(d.as_str()) || asked.contains(parent(d))))
                .cloned()
                .collect();
            if !gone.is_empty() {
                let under: Vec<String> = t.dirs.keys().filter(|d| has_ancestor(d, &gone)).cloned().collect();
                gone.extend(under);
            }
            gone
        };
        // A directory reached through one that is gone (its parent is a link now) tells nothing.
        let live = |d: &str| !gone.contains(d);
        // New subdirectories of live listed ones.
        let mut fresh_dirs: Vec<String> = got
            .dirs
            .iter()
            .filter(|d| !d.path.is_empty() && !t.dirs.contains_key(&d.path) && asked.contains(parent(&d.path)) && live(parent(&d.path)) && usable(&d.path))
            .map(|d| d.path.clone())
            .collect();
        fresh_dirs.sort();
        drop(t);
        let began2 = Instant::now();
        let walked = if fresh_dirs.is_empty() {
            DirList::default()
        } else {
            self.access.list_dirs(&fresh_dirs, true, &skip).map_err(Error::msg)?.ok_or_else(|| Error::msg("not supported"))?
        };
        let ended2 = Instant::now();

        let mut take: Vec<Row> = vec![];
        let mut there: HashSet<String> = HashSet::new();
        let mut add = |path: &str, size: u64, mtime: f64| {
            if dot_prune().is_match(path) || own_transient().is_match(path) || ignored.matches(path) {
                return;
            }
            if let Err(e) = self.access.check_path(path) {
                self.write_ix().scan_warnings.insert(path.to_string(), e);
                return;
            }
            there.insert(path.to_string());
            take.push(Row { path: path.to_string(), size, mtime: Some(mtime), hash: None });
        };
        for f in got.files.iter().filter(|f| asked.contains(parent(&f.path)) && live(parent(&f.path))) {
            add(&f.path, f.size, f.mtime);
        }
        for f in &walked.files {
            add(&f.path, f.size, f.mtime);
        }
        let mut seen = rustc_hash::FxHashSet::default();
        self.take_rows(&take, false, false, &mut seen)?;
        there.retain(|p| seen.contains(p)); // vanished or unreadable since the listing
        self.write_ix().drop_where(|rel| {
            let d = parent(rel);
            gone.contains(d) || has_ancestor(d, &gone) || (asked.contains(d) && !there.contains(rel))
        });
        // Recorded only now that everything went well: a failure above leaves them dirty.
        t = lock(&self.fresh.tree);
        t.dirs.retain(|d, _| !gone.contains(d));
        for d in got.dirs.iter().filter(|d| asked.contains(d.path.as_str()) && live(&d.path)) {
            record(&mut t.dirs, d, got.now, began, ended);
        }
        for d in walked.dirs.iter().filter(|d| usable(&d.path)) {
            record(&mut t.dirs, d, walked.now, began2, ended2);
        }
        Ok(true)
    }

    // ── a full walk records the directories ─────────────────────────────────

    /// The listing of a full walk through listDirs, or None (then `list`).
    pub(super) fn fresh_list(&self, skip: &[String]) -> Option<Vec<okcode_analysis::access::FileRow>> {
        PENDING.with(|p| p.take());
        if !self.fresh_on() || !RECORDING.with(|r| r.get()) {
            return None;
        }
        // (the early listing is the open walk's alone: any later walk lists for itself)
        let early = if OPEN_WALK.with(|r| r.get()) { self.take_early(skip) } else { None };
        let (mut got, ignore, began, ended) = match early {
            Some(listing) => listing?,
            None => Self::listing(&*self.access, skip)?,
        };
        let files = std::mem::take(&mut got.files);
        if !got.dirs.iter().any(|d| d.path.is_empty()) {
            return None;
        }
        PENDING.with(|p| p.set(Some((got, ignore, began, ended))));
        Some(files)
    }

    /// The whole tree through listDirs, and .gitignore's stat, for a full walk to record.
    fn listing(access: &dyn Access, skip: &[String]) -> Option<Listing> {
        // .gitignore first: one changed after this is seen by the next check.
        let ignore = access.stat_tree(&[GITIGNORE.to_string()], &[]).ok()??.0.pop();
        let began = Instant::now();
        let got = access.list_dirs(&[String::new()], true, skip).ok()??;
        Some((got, ignore, began, Instant::now()))
    }

    /// An open that walks right away (`Okcode::add_workspace`): the walk's listing starts now, on a thread of its own,
    /// while the store's records load. The walk takes it over (`take_early`); its start then counts as the walk's.
    pub(super) fn start_early_walk(fresh: &FreshState, access: &Arc<dyn Access>, skip: Vec<String>) {
        let (began, epoch) = (Instant::now(), fresh.epoch.load(Ordering::SeqCst));
        let (a, sk) = (access.clone(), skip.clone());
        let Ok(handle) = std::thread::Builder::new().name("okcode-walk".into()).spawn(move || Self::listing(&*a, &sk)) else { return };
        *lock(&fresh.early) = Some(EarlyWalk { skip, began, epoch, handle });
    }

    /// The early listing, when there is one for `skip`: Some(its result). Joined either way.
    fn take_early(&self, skip: &[String]) -> Option<Option<Listing>> {
        let e = lock(&self.fresh.early).take()?;
        let got = e.handle.join().ok().flatten();
        if e.skip != skip {
            return None;
        }
        *lock(&self.fresh.early_used) = Some(EarlyUsed { began: e.began, epoch: e.epoch, now: got.as_ref().and_then(|g| g.0.now) });
        Some(got)
    }

    /// A full walk that took over the early listing began when that listing did: Some((then, the write epoch then)).
    pub(super) fn take_early_began(&self) -> Option<(Instant, u64)> {
        lock(&self.fresh.early_used).take().map(|u| (u.began, u.epoch))
    }

    /// The running walk took over the early listing: Some(the target's wall clock when that listing began, if known).
    pub(super) fn early_listing_now(&self) -> Option<Option<f64>> {
        lock(&self.fresh.early_used).map(|u| u.now)
    }

    /// Of `gone` (recorded, not in the walk's listing), the ones that may be there all the same: an early listing
    /// predates the record load, so a file created after the listing passed its directory and recorded meanwhile by
    /// another process is in the records and not in the listing. One stat each: still a regular file the listing
    /// would have taken (filters, skipped and pruned directories) and changed since that listing began (minus the
    /// coarsest timestamp granularity). Such a file stays (the next walk sees it); everything else goes, as before.
    pub(super) fn listed_too_early(&self, gone: &[String], listing_now: Option<f64>) -> HashSet<String> {
        let mut keep = HashSet::new();
        let Ok(rows) = self.access.stat(gone, false) else { return keep };
        let gi = Gitignore::compile(&lock(&self.fresh.tree).ignore_text);
        let skip: HashSet<String> = self.fresh_skip().into_iter().collect();
        let since = listing_now.map(|n| n - GRANULARITY.as_secs_f64());
        for (p, row) in rows {
            let StatRow::Found { mtime, .. } = row else { continue };
            if since.is_some_and(|s| mtime < s) {
                continue;
            }
            let dirs_ok = p.split('/').rev().skip(1).all(|d| !skip.contains(d) && !okcode_analysis::access::PRUNE_DOT_DIRS.contains(&d));
            if dirs_ok && !dot_prune().is_match(&p) && !own_transient().is_match(&p) && !gi.matches(&p) && self.access.check_path(&p).is_ok() {
                keep.insert(p);
            }
        }
        keep
    }

    /// An early listing no walk took over ends before the workspace does.
    pub(super) fn join_early(&self) {
        self.fresh.join_early();
    }

    /// `gi`: `ignore_text` compiled.
    pub(super) fn fresh_listed(&self, ignore_text: Option<&str>, gi: &Gitignore) {
        let pending = PENDING.with(|p| p.take());
        if !RECORDING.with(|r| r.get()) {
            return; // a cold grep's own listing: nothing is taken in, nothing recorded
        }
        let mut t = lock(&self.fresh.tree);
        t.valid = false;
        let Some((got, ignore, began, ended)) = pending else { return };
        // (which directories are recorded: decided in parallel on the leaf pool, a chunk per job, when the facade's
        // checkPath waits on nothing; on this thread otherwise, as it always was; recorded in order)
        let usable = |d: &DirRow| d.path.is_empty() || (!d.path.contains('\u{FFFD}') && !dot_prune().is_match(&format!("{}/", d.path)) && !gi.matches(&d.path) && self.access.check_path(&d.path).is_ok());
        let keep: Vec<bool> = if self.access.check_path_is_leaf() {
            let chunks: Vec<&[DirRow]> = got.dirs.chunks(256).collect();
            okcode_analysis::access::common::par_map(&chunks, |c| c.iter().map(usable).collect::<Vec<bool>>()).into_iter().flatten().collect()
        } else {
            got.dirs.iter().map(usable).collect()
        };
        let mut old = std::mem::take(&mut t.dirs);
        for (d, keep) in got.dirs.iter().zip(keep) {
            if keep {
                if let Some(o) = old.remove(&d.path) {
                    t.dirs.insert(d.path.clone(), o);
                }
                record(&mut t.dirs, d, got.now, began, ended);
            }
        }
        match &ignore {
            Some(StatRow::Found { size, mtime, .. }) => {
                let row = DirRow { path: GITIGNORE.into(), key: format!("{size} {mtime}"), changed: Some(*mtime) };
                record(&mut t.ignore_rec, &row, got.now, began, ended);
            }
            _ => t.ignore_rec.clear(),
        }
        t.ignore = ignore;
        t.ignore_text = ignore_text.unwrap_or("").to_string();
    }

    pub(super) fn fresh_scanned(&self, ok: bool) {
        let mut t = lock(&self.fresh.tree);
        t.valid = ok && t.dirs.contains_key("");
    }

    /// A good walk that began at `began` (write epoch `epoch`) listed everything: it is a good check as of then,
    /// so a lookup within the freshness window needs no other (grep and glob still check every time).
    pub(super) fn fresh_walked(&self, began: Instant, epoch: u64) {
        if !lock(&self.fresh.tree).valid {
            return;
        }
        let mut c = lock(&self.fresh.checks);
        if c.ok.is_none_or(|(t, _)| t < began) {
            c.ok = Some((began, epoch));
            self.fresh.cv.notify_all();
        }
    }

    /// How many directories the check stats (0: it does not run).
    pub fn fresh_dirs(&self) -> usize {
        let t = lock(&self.fresh.tree);
        if t.valid { t.dirs.len() } else { 0 }
    }
}

/// The part of the tree a grep (`paths`) or glob (anchored patterns) can see; None = all of it.
fn scope_of(method: &str, args: &[Value]) -> Option<Vec<String>> {
    let pats: Vec<String> = match method {
        "grep" => match args.get(1).and_then(|o| o.get("paths")) {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) => a.iter().map(|x| x.as_str().map(String::from)).collect::<Option<_>>()?,
            _ => return None,
        },
        "glob" => match args.first() {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) => a.iter().map(|x| x.as_str().map(String::from)).collect::<Option<_>>()?,
            _ => return None,
        },
        _ => return None,
    };
    let mut out = vec![];
    for p in pats {
        let p = p.trim();
        if method == "glob" && p.starts_with('!') {
            continue; // an exclude narrows nothing it has to see
        }
        // grep's `paths` as path_matcher reads them (`\\` separates); in a glob it escapes, and stops below.
        let p = if method == "grep" { p.replace('\\', "/") } else { p.to_string() };
        let p = p.trim_start_matches("./").trim_start_matches('/').trim_end_matches('/');
        // A glob without a slash is a name at any depth.
        if method == "glob" && !p.contains('/') {
            return None;
        }
        let mut segs = vec![];
        for s in p.split('/') {
            if method == "glob" && s.contains(['*', '?', '[', '{', '\\']) {
                break;
            }
            if s.is_empty() || s == "." || s == ".." {
                return None;
            }
            segs.push(s);
        }
        if segs.is_empty() {
            return None;
        }
        out.push(segs.join("/"));
    }
    (!out.is_empty()).then_some(out)
}

/// The workspace's facade, with okcode's own writes marking every check before them as stale.
pub(super) struct Watched {
    pub inner: Arc<dyn Access>,
    pub epoch: Arc<AtomicU64>,
}

impl Watched {
    fn wrote<T>(&self, r: T) -> T {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        r
    }
}

impl Access for Watched {
    fn kind(&self) -> &str {
        self.inner.kind()
    }
    fn local(&self) -> bool {
        self.inner.local()
    }
    fn dialect(&self) -> Dialect {
        self.inner.dialect()
    }
    fn root(&self) -> Option<&str> {
        self.inner.root()
    }
    fn check_path(&self, p: &str) -> std::result::Result<String, String> {
        self.inner.check_path(p)
    }
    fn check_path_is_leaf(&self) -> bool {
        self.inner.check_path_is_leaf()
    }
    fn list(&self, o: &ListOpts) -> std::result::Result<ListOut, String> {
        self.inner.list(o)
    }
    fn stat(&self, p: &[String], hash: bool) -> std::result::Result<Vec<(String, StatRow)>, String> {
        self.inner.stat(p, hash)
    }
    fn read(&self, p: &[String]) -> std::result::Result<Vec<(String, Vec<u8>)>, String> {
        self.inner.read(p)
    }
    fn commit(&self, p: &str, b: &[u8], o: &CommitOpts) -> Option<std::result::Result<CommitResult, String>> {
        let r = self.inner.commit(p, b, o);
        self.wrote(r)
    }
    fn lock(&self, p: &str, id: &str) -> std::result::Result<LockOutcome, String> {
        let r = self.inner.lock(p, id);
        self.wrote(r)
    }
    fn remove(&self, p: &[String]) -> std::result::Result<(), String> {
        let r = self.inner.remove(p);
        self.wrote(r)
    }
    fn exec(&self, c: &str) -> std::result::Result<ExecOut, String> {
        let r = self.inner.exec(c);
        self.wrote(r)
    }
    fn files_containing(&self, p: &[String], t: &str, i: bool) -> std::result::Result<Option<HashSet<String>>, String> {
        self.inner.files_containing(p, t, i)
    }
    fn stat_tree(&self, p: &[String], d: &[String]) -> std::result::Result<Option<(Vec<StatRow>, Vec<Option<String>>)>, String> {
        self.inner.stat_tree(p, d)
    }
    fn list_dirs(&self, d: &[String], r: bool, s: &[String]) -> std::result::Result<Option<DirList>, String> {
        self.inner.list_dirs(d, r, s)
    }
}

fn has_ancestor(p: &str, set: &HashSet<String>) -> bool {
    let mut d = p;
    while !d.is_empty() {
        d = parent(d);
        if !d.is_empty() && set.contains(d) {
            return true;
        }
    }
    false
}

fn record(dirs: &mut HashMap<String, Dir>, d: &DirRow, now: Option<f64>, began: Instant, ended: Instant) {
    let first = dirs.get(&d.path).filter(|o| o.key == d.key).map_or(ended, |o| o.first);
    let long_ago = matches!((now, d.changed), (Some(n), Some(c)) if n - c > LONG_AGO_S);
    dirs.insert(d.path.clone(), Dir { key: d.key.clone(), first, settled: long_ago || began >= first + GRANULARITY });
}
