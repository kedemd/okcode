//! The workspace (lib/workspace.js#openWorkspace).
//!
//! One `Workspace` struct whose methods are split by area, one file each (`impl Workspace`
//! blocks), plus this file, `state.rs` (shared state) and `api.rs` (the JS-facing dispatch):
//!
//! | file        | what                                                                          |
//! |-------------|-------------------------------------------------------------------------------|
//! | scan.rs     | compileGitignore, ingest/readMany/ensureTexts/verify/listTree/fullScan/       |
//! |             | refresh/flush, api sync/flush/scanWarnings/stats/close                        |
//! | lookup.rs   | carve/cut/split/label/parseRange, ownerOf/windowAt/fileOf,                    |
//! |             | resolve/textOfFresh/sliceSymbol/analysisOf, api structure/find/               |
//! |             | files/symbols/outline/read/readFile/readAt                                    |
//! | grep.rs     | indexReady/warmUp/grepUniverse/narrow/grepTexts, grepAll, api grep/glob       |
//! | library.rs  | normPath/libraryPath/listLibrary/…/outlineLibrary, isLibraryPath,             |
//! |             | the unindexed (`index: 'none'`) paths of every verb                           |
//! | edit.rs     | classifyCommit, targets/palette/moduleKind/commit/readBack,                   |
//! |             | api editBatch/edit/writeAt/writeWholeFile/syntaxCheck                         |
//! | coverage.rs | api coverage (what was not indexed or parsed, and why)                         |
//! | graph.rs    | cappedList, mentionsOf, edges, api packages/package/ask/mentions/refs/        |
//! |             | importers                                                                     |
//!
//! Each area keeps its own state in an `XState` struct (in its file) and its helpers in its file.
pub mod api;
pub mod calls;
pub mod coverage;
pub mod docs_links;
pub mod calls_types;
pub mod edit;
pub mod graph;
pub mod grep;
mod impact_symbol;
pub mod library;
pub mod lookup;
pub mod scan;
pub mod fresh;
pub mod state;
pub mod needles;
pub mod php_calls;
pub(crate) mod refs;

use crate::error::{Error, Result};
use crate::store::Store;
use okcode_analysis::access::Access;
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, RwLock};

/// workspace.js DEFAULTS (options merged over them).
#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Options {
    pub file_read_lines: usize,
    pub window_lines: usize,
    pub window_max_chars: usize,
    pub outline_max_lines: usize,
    pub read_batch_files: usize,
    pub read_batch_bytes: usize,
    pub text_cache_max_bytes: usize,
    pub auto_flush: bool,
    /// null = the facade's default skip list
    pub skip: Option<Vec<String>>,
    pub library_files: usize,
    pub library_parse_files: usize,
    pub library_scans: usize,
    /// 'full' | 'none'
    pub index: String,
    /// null = TEXT_MAX (indexed) / NONE_TEXT_MAX (unindexed)
    pub text_max: Option<u64>,
    /// Trust that the index is fresh (a file watcher keeps it so): grep skips the per-call freshness
    /// stat of the universe and of its candidates. Default false.
    pub trust_fresh: bool,
    /// See new, renamed and deleted files without a sync (docs/DESIGN.md §6). Default true; needs a
    /// facade with statTree + listDirs.
    pub track_new_files: bool,
    /// A lookup (find, ask, callers, …; not grep/glob) runs the check unless one began this recently.
    pub freshness_window_ms: u64,
    /// grep's trigram index over file content: 'auto' (default: remote stores, and local ones of at least
    /// `trigramMinFiles` indexed files or `trigramMinBytes` of their text), true (always), false (never built, never asked:
    /// the word index / target / scan chain only).
    pub trigram: crate::store::TriMode,
    /// 'auto': local stores build the trigram index from this many indexed files... Default 10000.
    pub trigram_min_files: u64,
    /// ... or this many bytes of indexed text. Default 100 MB.
    pub trigram_min_bytes: u64,
    /// Intersect a large trigram answer with the word index's answer for case-sensitive / ASCII
    /// ignore-case literals (bench config F). Default true.
    pub trigram_and: bool,
    /// ... when the trigram answer has more than this many files. Default 64.
    pub trigram_and_min: usize,
    /// After a scan, build a call graph never built (or not to be trusted at all) in the background, so the first
    /// call-graph question finds it done. Default true; a short-lived host (the CLI) turns it off: its `sync` builds
    /// it in the foreground and a close would only stop it.
    pub call_graph_at_scan: bool,
    /// A grep or glob before the first walk starts that walk in the background. Default true; false = they list the tree
    /// themselves and nothing else (the CLI's store-less grep: a walk would parse every file for nothing).
    pub warm_up: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            file_read_lines: 600,
            window_lines: 12,
            window_max_chars: 1200,
            outline_max_lines: 80,
            read_batch_files: 200,
            read_batch_bytes: 8 * 1024 * 1024,
            text_cache_max_bytes: 24 * 1024 * 1024,
            auto_flush: true,
            skip: None,
            library_files: 20000,
            library_parse_files: 2000,
            library_scans: 4,
            index: "full".into(),
            text_max: None,
            trust_fresh: false,
            track_new_files: true,
            freshness_window_ms: 2000,
            trigram: crate::store::TriMode::Auto,
            trigram_min_files: crate::store::TRI_MIN_FILES,
            trigram_min_bytes: crate::store::TRI_MIN_BYTES,
            trigram_and: true,
            trigram_and_min: 64,
            call_graph_at_scan: true,
            warm_up: true,
        }
    }
}

pub const NONE_TEXT_MAX: u64 = 32 * 1024 * 1024;
pub const MIN_PIECE_LINES: usize = 3;
pub const MENTIONS_REASON_CAP: usize = 8;

/// Which optional facade methods exist (JS: `typeof access.commit === 'function'`, …).
#[derive(Clone, Copy, Debug, Default)]
pub struct Caps {
    pub commit: bool,
    pub lock: bool,
    pub remove: bool,
    pub exec: bool,
    pub files_containing: bool,
    /// statTree + listDirs
    pub tree: bool,
}

impl Caps {
    /// What lib/access/local-fs.js provides.
    pub const LOCAL_FS: Caps = Caps { commit: true, lock: true, remove: true, exec: true, files_containing: false, tree: true };
}

/// Makes close() final for a Workspace or an Okcode: `enter` admits a call (None once closing), `close`
/// runs the closing work once, after every admitted call has left; a second close waits for the first.
#[derive(Default)]
pub struct Gate {
    st: std::sync::Mutex<GateState>,
    cv: std::sync::Condvar,
}

#[derive(Default)]
struct GateState {
    closing: bool,
    done: bool,
    inflight: usize,
}

pub struct GateGuard<'a>(&'a Gate);

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.0.st.lock().unwrap_or_else(|e| e.into_inner());
        st.inflight -= 1;
        if st.inflight == 0 {
            self.0.cv.notify_all();
        }
    }
}

impl Gate {
    pub fn enter(&self) -> Option<GateGuard<'_>> {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.closing {
            return None;
        }
        st.inflight += 1;
        Some(GateGuard(self))
    }
    pub fn is_closed(&self) -> bool {
        self.st.lock().unwrap_or_else(|e| e.into_inner()).closing
    }
    /// Refuse new calls, wait for those in flight, then run `f` (only the first close runs it; a later
    /// one waits until it is done and gets None).
    pub fn close<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.closing {
            while !st.done {
                st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            return None;
        }
        st.closing = true;
        while st.inflight > 0 {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        drop(st);
        // done even if `f` panics: a second close must never wait forever
        struct Done<'a>(&'a Gate);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.st.lock().unwrap_or_else(|e| e.into_inner()).done = true;
                self.0.cv.notify_all();
            }
        }
        let _done = Done(self);
        Some(f())
    }
}

pub struct Workspace {
    pub id: String,
    pub access: Arc<dyn Access>,
    pub caps: Caps,
    pub store: Option<Arc<Store>>,
    pub opts: Options,
    /// index: 'none'
    pub unindexed: bool,
    pub read_only: bool,
    pub text_max: u64,
    /// files.size > 0 at open (indexReady)
    pub warm_at_start: bool,
    /// the shared index (state.rs)
    pub ix: RwLock<state::Index>,
    // per-area state, each owned by its file
    pub scan: scan::ScanState,
    pub fresh: fresh::FreshState,
    pub lookup: lookup::LookupState,
    pub grep: grep::GrepState,
    pub library: library::LibraryState,
    pub edit: edit::EditState,
    pub graph: graph::GraphState,
    pub calls: calls::CallsState,
    /// serialises the one-time symbol load (`ensure_symbols`)
    pub symbols_load: std::sync::Mutex<()>,
    /// close() is final: refuses new calls, waits for the ones in flight (api.rs)
    pub gate: Gate,
}

impl Workspace {
    /// openWorkspace({ id, access, store, options }): validate, merge
    /// options, load the store into the index and hand it the text source. No walk here.
    pub fn open(id: &str, access: Arc<dyn Access>, caps: Caps, store: Option<Arc<Store>>, options: Value) -> Result<Arc<Workspace>> {
        Self::open_with(id, access, caps, store, options, false)
    }

    /// `open`; `walk_now`: the caller walks right after (`refresh`), so the walk's listing starts here, beside the
    /// record load (see `fresh::start_early_walk`).
    pub fn open_with(id: &str, access: Arc<dyn Access>, caps: Caps, store: Option<Arc<Store>>, options: Value, walk_now: bool) -> Result<Arc<Workspace>> {
        if id.is_empty() {
            return Err(Error::msg("openWorkspace needs an id"));
        }
        let opts: Options = if options.is_null() { Options::default() } else { serde_json::from_value(options)? };
        if opts.index != "full" && opts.index != "none" {
            return Err(Error::msg(format!("openWorkspace: index must be 'full' or 'none' (got {:?})", opts.index)));
        }
        let unindexed = opts.index == "none";
        let store = if unindexed { None } else { store };
        let read_only = unindexed || !caps.commit;
        let text_max = opts.text_max.unwrap_or(if unindexed { NONE_TEXT_MAX } else { okcode_analysis::TEXT_MAX });
        let fresh = fresh::FreshState::default();
        let access: Arc<dyn Access> = Arc::new(fresh::Watched { inner: access, epoch: fresh.epoch.clone() });
        // (the conditions of `fresh_on`, under which the walk lists through listDirs)
        if walk_now && store.is_some() && caps.tree && opts.track_new_files {
            let skip = opts.skip.clone().unwrap_or_else(|| okcode_analysis::access::ListOpts::default().skip);
            Workspace::start_early_walk(&fresh, &access, skip);
            // test hook: the record load starts this much later (a change can land between the listing and the load)
            if let Some(ms) = std::env::var("OKCODE_TEST_LOAD_DELAY_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
        }
        let mut ix = state::Index { cache_max_bytes: opts.text_cache_max_bytes, has_store: store.is_some(), ..Default::default() };
        if let Some(st) = &store {
            let __t = std::time::Instant::now();
            let loaded = match st.load() {
                Ok(l) => l,
                Err(e) => {
                    fresh.join_early();
                    return Err(e);
                }
            };
            if std::env::var("OKCODE_TRACE_OPEN").is_ok() { eprintln!("TRACE {} {:.3}s", "load", __t.elapsed().as_secs_f64()); }
            ix.files = loaded.files;
            ix.symbols_pending = !ix.files.is_empty();
            for p in loaded.packages {
                if let Some(n) = p.get("name").and_then(Value::as_str).map(String::from) {
                    ix.packages.insert(n, p);
                }
            }
            // The load decoded every stored row page by page and freed it: hand that memory back to
            // the OS now rather than keep it reserved for the life of the workspace.
            crate::release_free_memory();
        }
        crate::trace_mark("workspace: load");
        let warm_at_start = !ix.files.is_empty();
        let ws = Arc::new(Workspace {
            id: id.to_string(),
            access,
            caps,
            store: store.clone(),
            opts,
            unindexed,
            read_only,
            text_max,
            warm_at_start,
            ix: RwLock::new(ix),
            scan: Default::default(),
            fresh,
            lookup: Default::default(),
            grep: Default::default(),
            library: Default::default(),
            edit: Default::default(),
            graph: Default::default(),
            calls: Default::default(),
            symbols_load: Default::default(),
            gate: Default::default(),
        });
        let _ = ws.calls.me.set(Arc::downgrade(&ws));
        if let Some(st) = &store {
            let weak = Arc::downgrade(&ws);
            st.set_text_source(Some(Arc::new(move |rel: &str, hash: &str| {
                use crate::store::Cached;
                let Some(ws) = weak.upgrade() else { return Cached::Miss };
                // try_read, never read(): okdb's resolvers call this on the JS thread, and a worker can
                // hold (or queue for) the index lock while it waits on that very thread. Contended = busy:
                // the resolver falls back to the stash, then a background facade read (pending,
                // retried by okdb / by a worker's DbHost::call).
                let ix = match ws.ix.try_read() {
                    Ok(ix) => ix,
                    Err(std::sync::TryLockError::WouldBlock) => return Cached::Busy,
                    Err(_) => return Cached::Miss,
                };
                match ix.files.get(rel).filter(|f| f.hash.as_deref() == Some(hash)).and_then(|f| f.content.clone()) {
                    Some(t) => Cached::Text(t),
                    None => Cached::Miss,
                }
            })));
        }
        Ok(ws)
    }

    /// `index` property ('full' | 'none')
    pub fn index_mode(&self) -> &str {
        &self.opts.index
    }

    pub fn read_ix(&self) -> std::sync::RwLockReadGuard<'_, state::Index> {
        self.ix.read().unwrap_or_else(|e| e.into_inner())
    }
    pub fn write_ix(&self) -> std::sync::RwLockWriteGuard<'_, state::Index> {
        self.ix.write().unwrap_or_else(|e| e.into_inner())
    }
}

