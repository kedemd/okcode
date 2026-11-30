//! The local facade: std::fs against a folder on this machine (lib/access/local-fs.js).

use crate::common::*;
use crate::*;
use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// `stat` without hashes uses threads from this many paths on.
const STAT_THREADS_MIN: usize = 512;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp_name() -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let s = SEQ.fetch_add(1, Ordering::Relaxed);
    format!(".okcode-tmp-{}-{:012x}", std::process::id(), (n as u64) ^ (s << 48) ^ s.wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

fn readable(p: &Path) -> bool {
    match CString::new(p.as_os_str().as_encoded_bytes()) {
        // SAFETY: valid NUL-terminated path.
        Ok(c) => unsafe { libc::access(c.as_ptr(), libc::R_OK) == 0 },
        Err(_) => false,
    }
}

fn row_of(rel: String, m: &fs::Metadata) -> FileRow {
    FileRow { path: rel, size: m.len(), mtime: mtime_of(m.mtime(), m.mtime_nsec()) }
}

/// A real directory (not a link to one) and its key.
fn dir_row(abs: &Path, rel: &str) -> Option<DirRow> {
    let m = if rel.is_empty() { fs::metadata(abs) } else { fs::symlink_metadata(abs) }.ok()?;
    m.is_dir().then(|| DirRow {
        path: rel.to_string(),
        key: format!("{}.{:09} {}.{:09} {} {}", m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(), m.dev(), m.ino()),
        changed: Some(mtime_of(m.mtime().max(m.ctime()), 0)),
    })
}

fn is_enoent(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENOTDIR))
}

#[derive(Clone)]
pub struct LocalFs {
    base: PathBuf,
    root: String,
}

impl LocalFs {
    pub fn new(root: impl AsRef<Path>) -> Result<LocalFs, String> {
        let root = root.as_ref();
        if root.as_os_str().is_empty() {
            return Err("localFs(root): root is required".into());
        }
        let base = std::path::absolute(root).map_err(|e| e.to_string())?;
        let root = base.to_string_lossy().into_owned();
        Ok(LocalFs { base, root })
    }

    fn abs(&self, rel: &str) -> Result<PathBuf, String> {
        let mut p = self.base.clone();
        for seg in self.check_path(rel)?.split('/') {
            p.push(seg);
        }
        Ok(p)
    }

    fn abs_dir(&self, rel: &str) -> Result<PathBuf, String> {
        if rel.is_empty() { Ok(self.base.clone()) } else { self.abs(rel) }
    }

    /// `scan_dir` for a directory whose record will be trusted: not being allowed to read it is an empty
    /// directory (as a walk has it), any other failure is an error.
    fn scan_dir_strict(dir: &Path, rel_dir: &str, skip: &HashSet<&str>, out: &mut Vec<FileRow>) -> Result<Vec<(PathBuf, String)>, String> {
        match fs::read_dir(dir).map(|es| es.filter_map(|e| e.err()).next()) {
            Ok(None) => Ok(Self::scan_dir(dir, rel_dir, skip, out)),
            Ok(Some(e)) => Err(e.to_string()),
            Err(e) if is_enoent(&e) || e.kind() == std::io::ErrorKind::PermissionDenied => Ok(vec![]),
            Err(e) => Err(e.to_string()),
        }
    }

    fn walk(&self, dir: &Path, rel_dir: &str, skip: &HashSet<&str>, cap: usize, out: &mut Vec<FileRow>) {
        if out.len() > cap {
            return;
        }
        let subdirs = Self::scan_dir(dir, rel_dir, skip, out);
        for (full, rel) in subdirs {
            self.walk(&full, &rel, skip, cap, out);
        }
    }

    /// One directory: its files into `out` (readdir order), its subdirectories returned.
    fn scan_dir(dir: &Path, rel_dir: &str, skip: &HashSet<&str>, out: &mut Vec<FileRow>) -> Vec<(PathBuf, String)> {
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return vec![],
        };
        let mut subdirs: Vec<(PathBuf, String)> = vec![];
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if rel_dir.is_empty() { name.clone() } else { format!("{rel_dir}/{name}") };
            let ft = match e.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if ft.is_dir() {
                if !skip.contains(name.as_str()) && !PRUNE_DOT_DIRS.contains(&name.as_str()) {
                    subdirs.push((e.path(), rel));
                }
                continue;
            }
            // A regular file (not a symlink): the entry's own stat is the file's, relative to the
            // open directory (no second path resolution).
            if !ft.is_file() {
                continue;
            }
            let full = e.path();
            if !readable(&full) {
                continue;
            }
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    out.push(row_of(rel, &m));
                }
            }
        }
        subdirs
    }

    /// The whole tree, its top-level directories walked in parallel; rows come out in exactly the
    /// order of the sequential walk.
    fn walk_parallel(&self, dir: &Path, rel_dir: &str, skip: &HashSet<&str>, out: &mut Vec<FileRow>) {
        let subdirs = Self::scan_dir(dir, rel_dir, skip, out);
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
        if subdirs.len() < 2 || workers < 2 {
            for (full, rel) in subdirs {
                self.walk(&full, &rel, skip, usize::MAX, out);
            }
            return;
        }
        let next = AtomicU64::new(0);
        let slots: Vec<std::sync::Mutex<Vec<FileRow>>> = subdirs.iter().map(|_| std::sync::Mutex::new(Vec::new())).collect();
        std::thread::scope(|sc| {
            for _ in 0..workers.min(subdirs.len()) {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                    let Some((full, rel)) = subdirs.get(i) else { break };
                    let mut rows = Vec::new();
                    self.walk(full, rel, skip, usize::MAX, &mut rows);
                    *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = rows;
                });
            }
        });
        for s in slots {
            out.extend(s.into_inner().unwrap_or_else(|e| e.into_inner()));
        }
    }
}

impl Access for LocalFs {
    fn kind(&self) -> &str {
        "localFs"
    }
    fn local(&self) -> bool {
        true
    }
    fn dialect(&self) -> Dialect {
        Dialect::Posix
    }
    fn root(&self) -> Option<&str> {
        Some(&self.root)
    }
    fn check_path(&self, p: &str) -> Result<String, String> {
        check_path(p, Dialect::Posix)
    }

    fn list(&self, o: &ListOpts) -> Result<ListOut, String> {
        let skip: HashSet<&str> = o.skip.iter().map(|s| s.as_str()).collect();
        let cap = if o.limit > 0 { o.limit } else { usize::MAX };
        let mut out: Vec<FileRow> = vec![];
        let mut start_abs = self.base.clone();
        let mut start_rel = String::new();
        if let Some(u) = o.under.as_deref().filter(|s| !s.is_empty()) {
            start_rel = self.check_path(u)?;
            start_abs = self.abs(&start_rel)?;
            let (real, real_base) = match (fs::canonicalize(&start_abs), fs::canonicalize(&self.base)) {
                (Ok(a), Ok(b)) => (a, b),
                _ => return Ok(ListOut::default()), // not there
            };
            if real != real_base && !real.starts_with(&real_base) {
                return Err(format!("workspace path escapes the root (symlink): {}", serde_json::to_string(u).unwrap_or_default()));
            }
            let lst = fs::symlink_metadata(&start_abs).ok();
            // A symlinked directory that stays inside the root is walked.
            let dir = lst.as_ref().map_or(false, |l| l.is_dir() || (l.file_type().is_symlink() && start_abs.is_dir()));
            if !dir {
                if let Some(l) = lst.filter(|l| l.is_file()) {
                    if readable(&start_abs) {
                        if let Ok(m) = fs::metadata(&start_abs) {
                            let _ = l;
                            out.push(row_of(start_rel, &m));
                        }
                    }
                }
                return Ok(ListOut { rows: out, truncated: false });
            }
        }
        if cap == usize::MAX {
            self.walk_parallel(&start_abs, &start_rel, &skip, &mut out);
        } else {
            self.walk(&start_abs, &start_rel, &skip, cap, &mut out);
        }
        if out.len() > cap {
            out.truncate(cap);
            return Ok(ListOut { rows: out, truncated: true });
        }
        Ok(ListOut { rows: out, truncated: false })
    }

    fn stat(&self, paths: &[String], hash: bool) -> Result<Vec<(String, StatRow)>, String> {
        let files = paths.iter().map(|p| self.abs(p)).collect::<Result<Vec<_>, _>>()?;
        let one = |file: &PathBuf| {
            let row = (|| {
                // stat BEFORE hashing: a racing write then yields a newer hash
                // against an older mtime, which the next stat corrects.
                let m = fs::metadata(file).ok()?;
                if !m.is_file() {
                    return None;
                }
                let h = if hash { Some(sha1_upper(&fs::read(file).ok()?)) } else { None };
                Some(StatRow::Found { size: m.len(), mtime: mtime_of(m.mtime(), m.mtime_nsec()), hash: h })
            })();
            row.unwrap_or(StatRow::Missing)
        };
        let workers = if hash || files.len() < STAT_THREADS_MIN { 1 } else { std::thread::available_parallelism().map_or(1, |n| n.get()).min(4) };
        let rows: Vec<StatRow> = if workers < 2 {
            files.iter().map(one).collect()
        } else {
            let part = |c: &[PathBuf]| c.iter().map(one).collect::<Vec<_>>();
            std::thread::scope(|sc| {
                let hs: Vec<_> = files
                    .chunks(files.len().div_ceil(workers))
                    .map(|c| (c, std::thread::Builder::new().spawn_scoped(sc, move || part(c)).ok()))
                    .collect();
                // No thread to be had (or it panicked): the chunk is done here.
                hs.into_iter().flat_map(|(c, h)| h.and_then(|h| h.join().ok()).unwrap_or_else(|| part(c))).collect()
            })
        };
        Ok(paths.iter().cloned().zip(rows).collect())
    }

    fn stat_tree(&self, paths: &[String], dirs: &[String]) -> Result<Option<(Vec<StatRow>, Vec<Option<String>>)>, String> {
        let abs = dirs.iter().map(|d| self.abs_dir(d)).collect::<Result<Vec<_>, _>>()?;
        let root = fs::metadata(&self.base).map_err(|e| format!("workspace root not found: {e}"))?;
        if !root.is_dir() {
            return Err("workspace root is not a directory".into());
        }
        let files = self.stat(paths, false)?.into_iter().map(|(_, r)| r).collect();
        Ok(Some((files, abs.iter().map(|p| dir_row(p, if *p == self.base { "" } else { "." }).map(|r| r.key)).collect())))
    }

    fn list_dirs(&self, dirs: &[String], recursive: bool, skip: &[String]) -> Result<Option<DirList>, String> {
        let skip: HashSet<&str> = skip.iter().map(|s| s.as_str()).collect();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64());
        fs::metadata(&self.base).map_err(|e| format!("workspace root not found: {e}"))?;
        let mut todo: Vec<(PathBuf, String)> = dirs.iter().map(|d| Ok((self.abs_dir(d)?, d.clone()))).collect::<Result<_, String>>()?;
        let mut out = DirList { now, ..Default::default() };
        let workers = if recursive { std::thread::available_parallelism().map_or(1, |n| n.get()).min(8) } else { 1 };
        // Level by level; a wide level is shared out among threads.
        while !todo.is_empty() {
            let one = |c: &[(PathBuf, String)]| -> Result<(Vec<FileRow>, Vec<DirRow>, Vec<(PathBuf, String)>), String> {
                let (mut files, mut rows, mut subs) = (vec![], vec![], vec![]);
                for (abs, rel) in c {
                    let Some(row) = dir_row(abs, rel) else { continue };
                    rows.push(row);
                    subs.extend(Self::scan_dir_strict(abs, rel, &skip, &mut files)?);
                }
                Ok((files, rows, subs))
            };
            let parts: Vec<_> = if workers < 2 || todo.len() < 16 {
                vec![one(&todo)]
            } else {
                std::thread::scope(|sc| {
                    let one = &one;
                    let hs: Vec<_> = todo.chunks(todo.len().div_ceil(workers)).map(|c| (c, std::thread::Builder::new().spawn_scoped(sc, move || one(c)).ok())).collect();
                    hs.into_iter().map(|(c, h)| h.and_then(|h| h.join().ok()).unwrap_or_else(|| one(c))).collect()
                })
            };
            todo = vec![];
            for p in parts {
                let (f, d, s) = p?;
                out.files.extend(f);
                out.dirs.extend(d);
                todo.extend(s);
            }
            if !recursive {
                out.dirs.extend(todo.iter().filter_map(|(abs, rel)| dir_row(abs, rel)));
                break;
            }
        }
        Ok(Some(out))
    }

    fn read(&self, paths: &[String]) -> Result<Vec<(String, Vec<u8>)>, String> {
        let files = paths.iter().map(|p| self.abs(p)).collect::<Result<Vec<_>, _>>()?;
        Ok(paths
            .iter()
            .zip(files)
            .filter_map(|(p, file)| {
                let m = fs::metadata(&file).ok()?;
                if !m.is_file() {
                    return None;
                }
                Some((p.clone(), fs::read(&file).ok()?))
            })
            .collect())
    }

    fn commit(&self, p: &str, bytes: &[u8], o: &CommitOpts) -> Option<Result<CommitResult, String>> {
        Some(self.abs(p).map(|file| commit_at(&file, bytes, o)))
    }

    /// The grep pre-filter, natively: which of `paths` contain `text`. Files are read one at a time per
    /// worker (nothing is kept), so memory stays at a file per core. A SUPERSET: a file whose bytes
    /// might decode to something else (a UTF-16 BOM, NUL bytes, invalid UTF-8) is always included.
    fn files_containing(&self, paths: &[String], text: &str, ignore_case: bool) -> Result<Option<HashSet<String>>, String> {
        if text.is_empty() || text.contains(['\0', '\n']) || (ignore_case && !text.is_ascii()) {
            return Ok(None);
        }
        let files = paths.iter().map(|p| self.abs(p)).collect::<Result<Vec<_>, _>>()?;
        let needle: Vec<u8> = if ignore_case { text.to_ascii_lowercase().into_bytes() } else { text.as_bytes().to_vec() };
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8).max(1);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let hits: std::sync::Mutex<HashSet<String>> = std::sync::Mutex::new(HashSet::new());
        std::thread::scope(|sc| {
            for _ in 0..workers {
                sc.spawn(|| {
                    let finder = memchr::memmem::Finder::new(&needle);
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(file) = files.get(i) else { break };
                        let Ok(buf) = fs::read(file) else { continue };
                        if may_contain(&buf, &needle, &finder, ignore_case) {
                            hits.lock().unwrap_or_else(|e| e.into_inner()).insert(paths[i].clone());
                        }
                    }
                });
            }
        });
        Ok(Some(hits.into_inner().unwrap_or_else(|e| e.into_inner())))
    }

    fn remove(&self, paths: &[String]) -> Result<(), String> {
        let files = paths.iter().map(|p| self.abs(p)).collect::<Result<Vec<_>, _>>()?;
        for f in files {
            let _ = fs::remove_file(f);
        }
        Ok(())
    }

    fn lock(&self, lock_path: &str, id: &str) -> Result<LockOutcome, String> {
        self.check_path(lock_path)?;
        let r = acquire_lock(self, &local_liveness, &self_identity(), lock_path, id);
        let file = self.abs(lock_path)?;
        lock_outcome(r, move || {
            let _ = fs::remove_file(file);
        })
    }

    fn exec(&self, command: &str) -> Result<ExecOut, String> {
        match std::process::Command::new("/bin/sh").arg("-c").arg(command).current_dir(&self.base).output() {
            Ok(o) => {
                let out = String::from_utf8_lossy(&o.stdout).into_owned();
                if o.status.success() {
                    Ok(ExecOut { ok: true, out })
                } else {
                    let mut all = format!("{}{}", out, String::from_utf8_lossy(&o.stderr));
                    if all.is_empty() {
                        all = format!("Command failed: {command}");
                    }
                    Ok(ExecOut { ok: false, out: all })
                }
            }
            Err(e) => Ok(ExecOut { ok: false, out: e.to_string() }),
        }
    }
}

/// Publish BYTES atomically or refuse: a completed temp file in the target's
/// directory is published by link(2) for create (atomic fail-if-exists) or
/// rename(2) for replace (never across devices). The temp file is always removed.
fn commit_at(file: &Path, bytes: &[u8], o: &CommitOpts) -> CommitResult {
    let dir = file.parent().unwrap_or(Path::new("."));
    let want = sha1_upper(bytes);

    let lst = match fs::symlink_metadata(file) {
        Ok(m) => Some(m),
        Err(e) if is_enoent(&e) => None,
        Err(e) => return CommitResult::err(Outcome::NoAtomic, e.to_string()),
    };
    if lst.as_ref().map_or(false, |l| l.file_type().is_symlink()) {
        return CommitResult::of(Outcome::Symlink);
    }
    if o.create {
        if lst.is_some() {
            return CommitResult::of(Outcome::Exists);
        }
        if let Err(e) = fs::create_dir_all(dir) {
            return CommitResult::err(Outcome::NoAtomic, e.to_string());
        }
    } else if !lst.as_ref().map_or(false, |l| l.is_file()) {
        return CommitResult::of(Outcome::Missing);
    }

    let tmp = dir.join(tmp_name());
    let r = (|| {
        let w = fs::OpenOptions::new().write(true).create_new(true).mode(0o666).open(&tmp).and_then(|mut f| {
            f.write_all(bytes)?;
            f.flush()
        });
        if let Err(e) = w {
            return CommitResult::err(Outcome::NoAtomic, e.to_string());
        }
        // Mode bits survive an edit (the executable bit, notably).
        if !o.create {
            if let Some(l) = &lst {
                if let Err(e) = fs::set_permissions(&tmp, fs::Permissions::from_mode(l.mode() & 0o7777)) {
                    return CommitResult::err(Outcome::NoAtomic, e.to_string());
                }
            }
        }
        if o.create {
            return match fs::hard_link(&tmp, file) {
                Ok(()) => CommitResult::ok(want.clone()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => CommitResult::of(Outcome::Exists),
                Err(e) => {
                    if fs::symlink_metadata(file).is_ok() {
                        CommitResult::of(Outcome::Exists)
                    } else {
                        // No hard links here: never fall back to a clobbering rename.
                        CommitResult::err(Outcome::NoAtomic, e.to_string())
                    }
                }
            };
        }
        // Re-hash the destination immediately before the rename (the narrowest
        // window this primitive can achieve; a non-cooperating writer can still land in it).
        let cur = match fs::symlink_metadata(file) {
            Ok(c) => c,
            Err(_) => return CommitResult::of(Outcome::Missing),
        };
        if cur.file_type().is_symlink() {
            return CommitResult::of(Outcome::Symlink);
        }
        if !cur.is_file() {
            return CommitResult::of(Outcome::Missing);
        }
        let current = match fs::read(file) {
            Ok(b) => sha1_upper(&b),
            Err(_) => return CommitResult::of(Outcome::Missing),
        };
        if let Some(eh) = o.expected_hash.as_ref().filter(|h| !h.is_empty()) {
            if current != eh.to_uppercase() {
                return CommitResult { current: Some(current), ..CommitResult::of(Outcome::Stale) };
            }
        }
        match fs::metadata(&tmp) {
            Ok(t) if t.dev() != cur.dev() => {
                return CommitResult::err(Outcome::NoAtomic, "temp and target on different devices")
            }
            Err(e) => return CommitResult::err(Outcome::NoAtomic, e.to_string()),
            _ => {}
        }
        match fs::rename(&tmp, file) {
            Ok(()) => CommitResult::ok(want.clone()),
            Err(e) => CommitResult::err(Outcome::NoAtomic, e.to_string()),
        }
    })();
    let _ = fs::remove_file(&tmp);
    r
}

/// `buf` contains `needle` (lowercase ASCII when `ignore_case`), or might once decoded.
fn may_contain(buf: &[u8], needle: &[u8], finder: &memchr::memmem::Finder, ignore_case: bool) -> bool {
    if buf.starts_with(&[0xff, 0xfe]) || buf.starts_with(&[0xfe, 0xff]) || memchr::memchr(0, buf).is_some() || std::str::from_utf8(buf).is_err() {
        return true;
    }
    if !ignore_case {
        return finder.find(buf).is_some();
    }
    // Unicode lowercasing turns these into ASCII letters (KELVIN SIGN → k, İ → i̇): such a file may match.
    if memchr::memmem::find(buf, "\u{212A}".as_bytes()).is_some() || memchr::memmem::find(buf, "\u{130}".as_bytes()).is_some() {
        return true;
    }
    let (lo, up) = (needle[0], needle[0].to_ascii_uppercase());
    let n = needle.len();
    let mut at = 0;
    while let Some(off) = memchr::memchr2(lo, up, &buf[at..]) {
        let i = at + off;
        if i + n > buf.len() {
            return false;
        }
        if buf[i..i + n].eq_ignore_ascii_case(needle) {
            return true;
        }
        at = i + 1;
    }
    false
}
