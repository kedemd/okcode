//! `okcode grep` on a local workspace without the store: the tree listed and its text files scanned by the same grep
//! (Workspace::grep with no store: the not-ready path, which reads each file once, in parallel, and answers as the
//! indexed one — the index is an accelerator, never a gate). No okdb open, no load of the file records, no walk that
//! re-indexes in front of the answer. Any size: on vscode (20k files) the scan answers a common term in ~0.1 s where
//! the indexed path took ~0.45 s (store open, record load, freshness walk, a word-index query that barely narrows).
//!
//! Up to a ceiling (`SCAN_MAX_FILES` text files / `SCAN_MAX_BYTES`): past it the store path runs, as it does for a
//! shared store.
//!
//! Only for the default store (`<root>/.okcode`, one workspace): a shared `--store` may hold options of its own for
//! the workspace. OKCODE_GREP_FAST=0 turns it off.
//!
//! Freshness: the files are read as they are now, as the indexed path does after its freshness check; but this grep
//! does not bring the index up to date (the next indexed command does).

use crate::args::Args;
use crate::look;
use crate::open::Boot;
use crate::Exit;
use okcode_core::analysis::access::LocalFs;
use okcode_core::analysis::is_textual;
use okcode_core::host::NativeWs;
use okcode_core::workspace::Caps;
use okcode_core::Workspace;
use serde_json::json;
use std::sync::Arc;

/// Above these (text files listed / their bytes) grep takes the store path. vscode (20k text files, 261 MB) scans in
/// ~0.1 s warm; 2 GB is ~8x that, about 1 s warm per grep and far more from a cold disk, every time.
/// (`OKCODE_GREP_SCAN_MAX_BYTES` lowers the byte ceiling: for tests.)
pub const SCAN_MAX_FILES: u64 = 500_000;
pub const SCAN_MAX_BYTES: u64 = 2_000_000_000;

/// None: not for this invocation (the caller opens the store as usual).
pub fn try_run(b: &Boot, a: &Args) -> Option<Result<(), Exit>> {
    if b.shared_store || std::env::var("OKCODE_GREP_FAST").as_deref() == Ok("0") || !b.root.is_dir() {
        return None;
    }
    // flags about the store (validated, and acted on, by the store path): not this one's business
    if ["license", "fts", "trigram", "embedder-config"].iter().any(|f| a.flags.contains_key(*f)) {
        return None;
    }
    let fs = LocalFs::new(&b.root).ok()?;
    let ws = Workspace::open(&b.ws_id, Arc::new(fs), Caps::LOCAL_FS, None, json!({ "callGraphAtScan": false, "warmUp": false })).ok()?;
    let rows = ws.list_tree(&|_: &str| {}).ok()?;
    // The ceiling: past it every grep would read gigabytes (seconds per grep, more from a cold disk), where the trigram
    // index answers a rare term from a few files: the store path, as before.
    // (every listed file first: is_textual per row costs as much as the grep's own filter, so only past the ceiling)
    let max_bytes = std::env::var("OKCODE_GREP_SCAN_MAX_BYTES").ok().and_then(|v| v.parse().ok()).unwrap_or(SCAN_MAX_BYTES);
    let sum = |text: bool| rows.iter().filter(|r| !text || is_textual(&r.path, Some(r.size))).fold((0u64, 0u64), |(f, b), r| (f + 1, b + r.size));
    let over = |(files, bytes): (u64, u64)| files > SCAN_MAX_FILES || bytes > max_bytes;
    if over(sum(false)) && over(sum(true)) {
        return None;
    }
    okcode_core::trace_mark("fast grep: listed");
    ws.prelisted(rows);
    let root = b.root.to_string_lossy().into_owned();
    let w = look::Ws { tw: Arc::new(NativeWs { ws, root: Some(root.clone()) }), root, a };
    Some(look::grep(&w))
}
