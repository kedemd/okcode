//! `okcode grep` on a small local workspace without the store: the tree listed and its text files scanned by the same
//! grep (Workspace::grep with no store: the not-ready path, which answers as the indexed one — the index is an
//! accelerator, never a gate). No okdb open, no load of the file records, no walk that re-indexes.
//!
//! Small = below the trigram index's thresholds (store::TRI_MIN_FILES text files, store::TRI_MIN_BYTES of them): where
//! the store would not have that index either. Only for the default store (`<root>/.okcode`, one workspace): a shared
//! `--store` may hold options of its own for the workspace. OKCODE_GREP_FAST=0 turns it off.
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
use okcode_core::store::{TRI_MIN_BYTES, TRI_MIN_FILES};
use okcode_core::workspace::Caps;
use okcode_core::Workspace;
use serde_json::json;
use std::sync::Arc;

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
    let (mut files, mut bytes) = (0u64, 0u64);
    for r in rows.iter().filter(|r| is_textual(&r.path, Some(r.size))) {
        files += 1;
        bytes += r.size;
        if files >= TRI_MIN_FILES || bytes >= TRI_MIN_BYTES {
            return None;
        }
    }
    okcode_core::trace_mark("fast grep: listed");
    ws.prelisted(rows);
    let root = b.root.to_string_lossy().into_owned();
    let w = look::Ws { tw: Arc::new(NativeWs { ws, root: Some(root.clone()) }), root, a };
    Some(look::grep(&w))
}
