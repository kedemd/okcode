//! `okcode grep` on a local workspace without the store: the tree listed and its text files scanned by the same grep
//! (Workspace::grep with no store: the not-ready path, which reads each file once, in parallel, and answers as the
//! indexed one — the index is an accelerator, never a gate). No okdb open, no load of the file records, no walk that
//! re-indexes in front of the answer. Any size: on vscode (20k files) the scan answers a common term in ~0.1 s where
//! the indexed path took ~0.45 s (store open, record load, freshness walk, a word-index query that barely narrows).
//!
//! Past a size (`scan_max_bytes` of text) the store path runs, but only when this workspace's store already exists
//! and has been indexed: a grep never builds the store in front of its answer (on a 2 GB tree that took 7-12 min).
//! No limit on the number of files: at 500k files the scan was faster than the store path for every term measured.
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

/// Past this much text a grep is a read at disk speed once the tree no longer fits the page cache, where the trigram
/// index answers a rare term from a few files: min(8 GB, half the RAM), 2 GB when the RAM is unknown. (A 2.3 GB tree
/// scanned in 0.4-0.9 s warm, 1.2-1.5 s cold: as rg.) `OKCODE_GREP_SCAN_MAX_BYTES` sets it, higher or lower.
pub fn scan_max_bytes() -> u64 {
    if let Some(n) = std::env::var("OKCODE_GREP_SCAN_MAX_BYTES").ok().and_then(|v| v.trim().parse().ok()) {
        return n;
    }
    max_bytes_for(std::fs::read_to_string("/proc/meminfo").ok().as_deref())
}

const GB: u64 = 1_000_000_000;

/// The limit for a /proc/meminfo text (None: not known).
fn max_bytes_for(meminfo: Option<&str>) -> u64 {
    let total = meminfo.and_then(|m| {
        let l = m.lines().find(|l| l.starts_with("MemTotal:"))?;
        let kb: u64 = l.split_whitespace().nth(1)?.parse().ok()?;
        Some(kb * 1024)
    });
    match total {
        Some(t) if t > 0 => (t / 2).min(8 * GB),
        _ => 2 * GB,
    }
}

/// This workspace's store exists and its first index finished (its registry record has a `lastSync`). Opens okdb only
/// when the store folder is there.
fn store_ready(b: &Boot, a: &Args) -> bool {
    if !b.store_dir.is_dir() {
        return false;
    }
    let Ok(s) = crate::open::open_okcode(b, a) else { return false };
    let ready = s.oc.workspaces().ok().and_then(|v| v.as_array().map(|l| l.iter().any(|w| w["id"].as_str() == Some(b.ws_id.as_str()) && crate::open::truthy(&w["lastSync"])))).unwrap_or(false);
    s.close();
    ready
}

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
    // Past the size limit, a store that is ready answers instead (no store yet: scanned all the same). Every listed
    // file is summed first (is_textual per row costs as much as the grep's own filter: only past the limit).
    let max = scan_max_bytes();
    let bytes = |text: bool| rows.iter().filter(|r| !text || is_textual(&r.path, Some(r.size))).map(|r| r.size).sum::<u64>();
    if bytes(false) > max && bytes(true) > max && store_ready(b, a) {
        return None;
    }
    okcode_core::trace_mark("fast grep: listed");
    ws.prelisted(rows);
    let root = b.root.to_string_lossy().into_owned();
    let w = look::Ws { tw: Arc::new(NativeWs { ws, root: Some(root.clone()) }), root, a };
    Some(look::grep(&w))
}

#[cfg(test)]
mod tests {
    #[test]
    fn byte_limit_from_ram() {
        const GB: u64 = super::GB;
        assert_eq!(super::max_bytes_for(Some("MemTotal:       16000000 kB\nMemFree: 1 kB\n")), 8 * GB);
        assert_eq!(super::max_bytes_for(Some("MemFree: 1 kB\nMemTotal:        7812500 kB\n")), 4 * GB);
        assert_eq!(super::max_bytes_for(Some("MemTotal: 1000000 kB\n")), 512_000_000);
        assert_eq!(super::max_bytes_for(Some("nothing here")), 2 * GB);
        assert_eq!(super::max_bytes_for(None), 2 * GB);
    }
}
