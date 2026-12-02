//! Thousands of nested definitions (a generated or broken file at the size limit) index in bounded time and memory:
//! symbols past the nesting cap hang off the ancestor at the cap instead of naming every ancestor in their path. Its own
//! process, so the peak memory read below is this test's.
use okcode_treesitter::extract_for;
use std::time::{Duration, Instant};

const SIZE: usize = 512 * 1024;

fn nested(head: &str, open: &str, close: &str) -> String {
    let n = (SIZE - head.len()) / (open.len() + close.len());
    format!("{head}{}{}", open.repeat(n), close.repeat(n))
}

/// The process's peak resident memory in bytes (Linux; None elsewhere).
fn peak_rss() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb: u64 = s.lines().find(|l| l.starts_with("VmHWM:"))?.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

#[test]
fn nested_classes_stay_bounded() {
    let cases = [
        ("php", "x.php", nested("<?php\n", "class A extends B { function f() { ", "} }")),
        ("python", "x.py", (0..3000).map(|i| format!("{}class C{i}:\n", " ".repeat(i))).collect::<String>()),
        ("typescript", "x.ts", nested("", "class A extends B { m() { ", "} }")),
    ];
    for (id, path, src) in &cases {
        // on a thread with room for the parse's recursion (indexing gives it such a stack too)
        let (id, p, src) = (id.to_string(), path.to_string(), src.clone());
        let t = Instant::now();
        let v = std::thread::Builder::new().stack_size(512 << 20).spawn(move || extract_for(&id, &p, &src).unwrap()).unwrap().join().unwrap();
        let took = t.elapsed();
        let syms = v["symbols"].as_array().unwrap();
        let longest = syms.iter().map(|s| s["path"].as_str().unwrap().split('.').count()).max().unwrap();
        let bytes = v.to_string().len();
        eprintln!("{path}: {} symbols, longest path {longest} names, {bytes} bytes of output, {took:?}", syms.len());
        assert!(syms.len() > 400, "{path}");
        assert!(longest <= 66, "{path}: a path of {longest} names");
        // linear: a few hundred bytes per symbol
        assert!(bytes < syms.len() * 2000, "{path}: {bytes} bytes for {} symbols", syms.len());
        assert!(took < Duration::from_secs(30), "{path}: {took:?}");
    }
    if let Some(peak) = peak_rss() {
        eprintln!("peak RSS {} MB", peak >> 20);
        assert!(peak < 1 << 30, "peak RSS {} MB", peak >> 20);
    }
}

#[test]
fn real_depths_keep_their_paths() {
    // ten levels: every ancestor named, as before the cap
    let mut src = String::from("<?php\n");
    for i in 0..10 {
        src.push_str(&format!("function f{i}() {{ "));
    }
    src.push_str(&"}".repeat(10));
    let v = extract_for("php", "y.php", &src).unwrap();
    let paths: Vec<&str> = v["symbols"].as_array().unwrap().iter().map(|s| s["path"].as_str().unwrap()).collect();
    assert!(paths.contains(&"f0.f1.f2.f3.f4.f5.f6.f7.f8.f9"), "{paths:?}");
}
