//! A host's `analyzerVersionFor` (a JS analysis host: a round trip to the JS thread) is asked on the walk's own thread
//! and with no index lock held, never on the leaf pool: a JS thread waiting on that lock, or a leaf pool shared with
//! work that waits on it, could otherwise deadlock. Its own process: the host is process-global.
use okcode_core::host_analysis::{set_claims, set_host, Host};
use okcode_core::workspace::scan::RefreshOpts;
use okcode_core::workspace::{Caps, Workspace};
use serde_json::Value;
use std::sync::{Arc, Mutex, OnceLock};

static WS: OnceLock<Arc<Workspace>> = OnceLock::new();
static CALLS: Mutex<Vec<(String, String, bool)>> = Mutex::new(Vec::new());

struct Stub;
impl Host for Stub {
    fn extract(&self, _rel: &str, _text: &str) -> Option<Value> {
        None
    }
    fn version_for(&self, rel: &str) -> Option<Option<String>> {
        let thread = std::thread::current().name().unwrap_or("").to_string();
        // a lock held by the caller (even a read guard on this very thread) makes try_write fail
        let free = WS.get().is_none_or(|ws| ws.ix.try_write().is_ok());
        CALLS.lock().unwrap().push((rel.to_string(), thread, free));
        Some(Some("stub-1".into()))
    }
}

#[test]
fn host_versions_are_asked_off_the_leaf_pool_and_outside_the_index_lock() {
    let dir = std::env::temp_dir().join(format!("okcode-walkhost-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    for i in 0..3000 {
        std::fs::write(dir.join("src").join(format!("f{i}.ts")), format!("export const v{i} = {i};\n")).unwrap();
    }
    set_host(Arc::new(Stub));
    set_claims(vec!["typescript".into()], false);
    let fs = okcode_core::analysis::access::LocalFs::new(&dir).unwrap();
    let ws = Workspace::open("t", Arc::new(fs), Caps::LOCAL_FS, None, Value::Null).unwrap();
    let _ = WS.set(ws.clone());
    ws.refresh(RefreshOpts::default()).unwrap();
    // second walk: every row untouched, so its analyser version is what decides (`restale`); a new host generation
    // empties the version cache, so the host is asked again
    set_claims(vec!["typescript".into()], false);
    CALLS.lock().unwrap().clear();
    ws.refresh(RefreshOpts { force: true, ..Default::default() }).unwrap();
    let calls = CALLS.lock().unwrap().clone();
    assert!(!calls.is_empty(), "the host was asked");
    for (rel, thread, free) in &calls {
        assert!(!thread.starts_with("okcode-leaf"), "{rel} asked on {thread}");
        assert!(*free, "{rel} asked while the index lock was held");
    }
    let _ = ws.close();
    let _ = std::fs::remove_dir_all(&dir);
}
