//! Components that send the okjs analyser into a loop do not stall indexing: each is stopped at the time limit and
//! recorded as not parsed with a reason, the walk completes, and every other file is indexed. Its own process: the
//! test limit is process-global.
use okcode_core::analysis::okjs::TIME_LIMIT_MS;
use okcode_core::workspace::scan::RefreshOpts;
use okcode_core::workspace::{Caps, Workspace};
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn a_looping_component_does_not_stall_the_walk() {
    TIME_LIMIT_MS.store(1000, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("okcode-okjs-limit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let hang = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../okcode-okjs/tests/hang");
    let bad = ["truncated-import.ok.js", "broken-import-list.ok.js", "unterminated-import.ok.js"];
    for b in bad {
        std::fs::copy(hang.join(b), dir.join("src").join(b)).unwrap();
    }
    for i in 0..60 {
        std::fs::write(dir.join("src").join(format!("p{i}.ok.js")), format!("export default {{\n    tag: 'panel-{i}',\n    attr: {{ title: {{}} }},\n    template: `<div>{{{{ title }}}}</div>`,\n}};\n")).unwrap();
        std::fs::write(dir.join("src").join(format!("m{i}.js")), format!("export function helper{i}() {{ return {i}; }}\n")).unwrap();
    }
    let fs = okcode_core::analysis::access::LocalFs::new(&dir).unwrap();
    let ws = Workspace::open("t", Arc::new(fs), Caps::LOCAL_FS, None, Value::Null).unwrap();
    let t = Instant::now();
    ws.refresh(RefreshOpts::default()).expect("the walk completes");
    // three stopped files at 1 s each at most, in parallel or not, plus the rest
    assert!(t.elapsed() < Duration::from_secs(30), "{:?}", t.elapsed());
    {
        let ix = ws.ix.read().unwrap();
        assert_eq!(ix.files.len(), 123);
        for i in 0..60 {
            for rel in [format!("src/p{i}.ok.js"), format!("src/m{i}.js")] {
                let f = &ix.files[&rel];
                assert!(f.parsed && !f.symbols.is_empty(), "{rel}");
            }
        }
        for b in bad {
            let f = &ix.files[&format!("src/{b}")];
            assert!(!f.parsed && f.indexed && f.symbols.is_empty(), "{b}");
            assert!(f.reason.as_deref().is_some_and(|r| r.contains("time limit")), "{b}: {:?}", f.reason);
        }
    }
    let _ = ws.close();
    let _ = std::fs::remove_dir_all(&dir);
}
