//! Sources that send the okjs analyser into a loop (an import cut off inside its string, a broken import list) are
//! stopped at the time limit: not parsed, with a reason; the next file gets a fresh analyser and is analysed as usual.
use okcode_okjs::{analyze, time_limit_reason, Analyzer, ANALYSIS_TIME_LIMIT};
use std::time::{Duration, Instant};

fn repro(name: &str) -> String {
    std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/hang").join(name)).unwrap()
}

const GOOD: &str = "export default {\n    tag: 'my-panel',\n    attr: { title: {} },\n    template: `<div>{{ title }}</div>`,\n};\n";

#[test]
fn looping_sources_stop_at_the_limit() {
    let limit = Duration::from_millis(500);
    for name in ["truncated-import.ok.js", "broken-import-list.ok.js", "unterminated-import.ok.js"] {
        let a = Analyzer::new().unwrap();
        let t = Instant::now();
        let r = a.analyze_raw_within("x.ok.js", &repro(name), limit);
        let took = t.elapsed();
        assert_eq!(r.err(), Some(time_limit_reason()), "{name}");
        assert!(a.is_spent(), "{name}");
        // stopped soon after the limit (QuickJS asks every ~10,000 operations)
        assert!(took < limit + Duration::from_secs(2), "{name}: stopped after {took:?}");
    }
}

#[test]
fn the_default_limit_and_a_fresh_analyser_after() {
    // the per-thread analyser: stopped once at the default limit, then the next file analysed normally
    let t = Instant::now();
    let v = analyze("x.ok.js", &repro("unterminated-import.ok.js")).unwrap();
    let took = t.elapsed();
    assert_eq!(v["parsed"], false);
    assert_eq!(v["reason"].as_str(), Some(time_limit_reason().as_str()));
    assert!(took >= ANALYSIS_TIME_LIMIT && took < ANALYSIS_TIME_LIMIT + Duration::from_secs(3), "{took:?}");
    let t = Instant::now();
    let v = analyze("good.ok.js", GOOD).unwrap();
    assert_eq!(v["parsed"], true, "{v}");
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[test]
fn well_formed_sources_are_untouched() {
    let a = Analyzer::new().unwrap();
    let full = a.analyze_raw("good.ok.js", GOOD).unwrap();
    assert!(!a.is_spent());
    let b = Analyzer::new().unwrap();
    assert_eq!(b.analyze_raw_within("good.ok.js", GOOD, Duration::from_secs(3600)).unwrap(), full);
}
