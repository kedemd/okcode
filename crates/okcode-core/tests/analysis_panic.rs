//! A panic in one file's analysis (a native analyser's or the host's) fails that file only: the walk completes, the
//! other files are indexed, and the file is recorded as not parsed, with no symbols. Its own process: the host and
//! the test panic marker are process-global.
use okcode_core::host_analysis::{set_claims, set_host, Host};
use okcode_core::workspace::scan::RefreshOpts;
use okcode_core::workspace::{Caps, Workspace};
use serde_json::Value;
use std::sync::Arc;

struct Host1;
impl Host for Host1 {
    fn extract(&self, rel: &str, _text: &str) -> Option<Value> {
        if rel.ends_with("host_bad.php") {
            panic!("host analyser bug");
        }
        None
    }
    fn version_for(&self, _rel: &str) -> Option<Option<String>> {
        None
    }
}

#[test]
fn a_panicking_file_does_not_stop_the_walk() {
    let dir = std::env::temp_dir().join(format!("okcode-analysis-panic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let _ = okcode_core::analysis::parse::PANIC_MARK.set("OKCODE_TEST_PANIC_MARK");
    for i in 0..200 {
        std::fs::write(dir.join("src").join(format!("f{i}.php")), format!("<?php\nfunction good_{i}() {{ return {i}; }}\n")).unwrap();
        std::fs::write(dir.join("src").join(format!("g{i}.py")), format!("def py_good_{i}():\n    return {i}\n")).unwrap();
    }
    std::fs::write(dir.join("src/native_bad.py"), "def bad():\n    return 'OKCODE_TEST_PANIC_MARK'\n").unwrap();
    std::fs::write(dir.join("src/host_bad.php"), "<?php\nfunction host_bad() {}\n").unwrap();
    set_host(Arc::new(Host1));
    set_claims(vec!["php".into()], false);
    let fs = okcode_core::analysis::access::LocalFs::new(&dir).unwrap();
    let ws = Workspace::open("t", Arc::new(fs), Caps::LOCAL_FS, None, Value::Null).unwrap();
    ws.refresh(RefreshOpts::default()).expect("the walk completes");
    {
        let ix = ws.ix.read().unwrap();
        assert_eq!(ix.files.len(), 402);
        for i in 0..200 {
            for (rel, name) in [(format!("src/f{i}.php"), format!("good_{i}")), (format!("src/g{i}.py"), format!("py_good_{i}"))] {
                let f = &ix.files[&rel];
                assert!(f.parsed, "{rel}");
                assert!(f.symbols.iter().any(|s| s.name() == Some(name.as_str())), "{rel}: {name}");
            }
        }
        for rel in ["src/native_bad.py", "src/host_bad.php"] {
            let f = &ix.files[rel];
            assert!(!f.parsed && f.indexed, "{rel}");
            assert!(f.symbols.is_empty(), "{rel}");
            assert!(f.reason.as_deref().is_some_and(|r| r.starts_with("analysis failed:")), "{rel}: {:?}", f.reason);
        }
    }
    let cov = ws.coverage(Default::default()).unwrap();
    assert_eq!(cov["totals"]["failed"], 2, "{cov}");
    let _ = ws.close();
    let _ = std::fs::remove_dir_all(&dir);
}
