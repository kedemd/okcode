//! The check before a lookup (docs/DESIGN.md §6): one round trip that tells what moved on disk, new,
//! renamed and deleted files included, and brings the index up to date with it.
use super::scan::{dot_prune, own_transient, Gitignore, Row};
use super::Workspace;
use crate::error::{Error, Result};
use okcode_analysis::access::{DirList, DirRow, StatRow, DEFAULT_SKIP};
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
    /// when the last good check BEGAN
    ok: Option<Instant>,
    /// when the last failed one began
    bad: Option<Instant>,
}

#[derive(Default)]
pub struct FreshState {
    checks: Mutex<Checks>,
    cv: Condvar,
    tree: Mutex<Tree>,
}

thread_local! {
    /// this thread's current call was preceded by a good check of its own window 0
    static CHECKED: Cell<bool> = const { Cell::new(false) };
    /// full_scan is on this thread's stack
    static RECORDING: Cell<bool> = const { Cell::new(false) };
    /// a walk on this thread is recording directories
    static PENDING: Cell<Option<(DirList, Option<StatRow>, Instant, Instant)>> = const { Cell::new(None) };
}

pub(super) fn just_checked() -> bool {
    CHECKED.with(|c| c.get())
}

pub struct Checked(bool);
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

    /// Before `method`: the check, when the verb wants one.
    pub(super) fn freshen(&self, method: &str) -> Checked {
        let was = CHECKED.with(|c| c.get());
        let window = match method {
            "grep" | "glob" => 0,
            "find" | "ask" | "files" | "symbols" | "outline" | "mentions" | "refs" | "importers" | "callers" | "callees" | "impact" | "docs"
            | "coverage" | "subtypes" | "supertypes" | "structure" | "packages" | "stats" => self.opts.freshness_window_ms,
            _ => {
                CHECKED.with(|c| c.set(false));
                return Checked(was);
            }
        };
        let ok = self.check_fresh(Duration::from_millis(window));
        CHECKED.with(|c| c.set(ok && window == 0));
        Checked(was)
    }

    pub(super) fn freshen_miss(&self) -> bool {
        self.check_fresh(Duration::ZERO)
    }

    /// True: a check that began no earlier than `window` before this call went well.
    pub fn check_fresh(&self, window: Duration) -> bool {
        if !self.fresh_on() || self.opts.trust_fresh || !lock(&self.fresh.tree).valid {
            return false; // the open walks; a cold grep must not wait for it
        }
        let arrived = Instant::now();
        let since = arrived.checked_sub(window).unwrap_or(arrived);
        let begun;
        {
            let mut c = lock(&self.fresh.checks);
            loop {
                if c.ok.is_some_and(|t| t >= since) {
                    return true;
                }
                if c.bad.is_some_and(|t| t >= arrived) {
                    return false;
                }
                if !c.running {
                    break;
                }
                c = self.fresh.cv.wait(c).unwrap_or_else(|e| e.into_inner());
            }
            c.running = true;
            begun = Instant::now();
        }
        struct Done<'a>(&'a FreshState, Instant, bool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                let mut c = lock(&self.0.checks);
                c.running = false;
                *(if self.2 { &mut c.ok } else { &mut c.bad }) = Some(self.1);
                self.0.cv.notify_all();
            }
        }
        let mut done = Done(&self.fresh, begun, false);
        done.2 = self.run_check();
        done.2
    }

    /// One check, alone with the walks (`scanning`).
    fn run_check(&self) -> bool {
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
        let ok = match self.check_once() {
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
        }
        ok
    }

    fn check_once(&self) -> Result<()> {
        let (paths, recorded): (Vec<String>, Vec<(u64, Option<f64>)>) = self.read_ix().files.values().map(|f| (f.rel.clone(), (f.size, f.mtime))).unzip();
        let (dirs, unsettled, keys, ignore, young_ignore) = {
            let t = lock(&self.fresh.tree);
            if !t.valid {
                return Err(Error::msg("no recorded tree"));
            }
            let dirs: Vec<String> = t.dirs.keys().cloned().collect();
            let unsettled: Vec<bool> = dirs.iter().map(|d| !t.dirs[d].settled).collect();
            let keys: Vec<String> = dirs.iter().map(|d| t.dirs[d].key.clone()).collect();
            let young = t.ignore_rec.values().any(|d| !d.settled);
            (dirs, unsettled, keys, t.ignore.clone(), young)
        };
        let mut ask = paths.clone();
        ask.push(GITIGNORE.into());
        let (mut rows, now_keys) = self.access.stat_tree(&ask, &dirs).map_err(Error::msg)?.ok_or_else(|| Error::msg("not supported"))?;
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
            .zip(&recorded)
            .zip(&rows)
            .filter(|((p, _), row)| {
                ix.files.get(*p).is_some_and(|f| match row {
                    StatRow::Found { size, mtime, .. } => f.size != *size || f.mtime != Some(*mtime),
                    StatRow::Missing => true,
                })
            })
            .map(|((p, _), _)| p.clone())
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
        let mut seen = HashSet::new();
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
        // .gitignore first: one changed after this is seen by the next check.
        let ignore = self.access.stat_tree(&[GITIGNORE.to_string()], &[]).ok()??.0.pop();
        let began = Instant::now();
        let mut got = self.access.list_dirs(&[String::new()], true, skip).ok()??;
        let files = std::mem::take(&mut got.files);
        if !got.dirs.iter().any(|d| d.path.is_empty()) {
            return None;
        }
        PENDING.with(|p| p.set(Some((got, ignore, began, Instant::now()))));
        Some(files)
    }

    pub(super) fn fresh_listed(&self, ignore_text: Option<&str>) {
        let pending = PENDING.with(|p| p.take());
        if !RECORDING.with(|r| r.get()) {
            return; // a cold grep's own listing: nothing is taken in, nothing recorded
        }
        let mut t = lock(&self.fresh.tree);
        t.valid = false;
        let Some((got, ignore, began, ended)) = pending else { return };
        let gi = Gitignore::compile(ignore_text.unwrap_or(""));
        let mut old = std::mem::take(&mut t.dirs);
        for d in &got.dirs {
            if d.path.is_empty() || (!d.path.contains('\u{FFFD}') && !dot_prune().is_match(&format!("{}/", d.path)) && !gi.matches(&d.path) && self.access.check_path(&d.path).is_ok()) {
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

    /// How many directories the check stats (0: it does not run).
    pub fn fresh_dirs(&self) -> usize {
        let t = lock(&self.fresh.tree);
        if t.valid { t.dirs.len() } else { 0 }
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
