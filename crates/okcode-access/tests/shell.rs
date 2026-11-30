//! The checks of test/access-shell.test.js (shell-facade specifics).

use okcode_access::common::sha1_upper;
use okcode_access::shell::*;
use okcode_access::*;
use okcode_access::{DirList};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

fn ws(files: &[(&str, &[u8])]) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("okcode-shell-{}-{ns}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir_all(&root).unwrap();
    for (p, c) in files {
        let a = root.join(p);
        fs::create_dir_all(a.parent().unwrap()).unwrap();
        fs::write(a, c).unwrap();
    }
    root
}
fn v(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|x| x.to_string()).collect()
}
fn recording() -> (Arc<Mutex<Vec<String>>>, Runner) {
    let calls = Arc::new(Mutex::new(vec![]));
    let local = local_runner(ShellDialect::Bash);
    let c = calls.clone();
    (calls, Arc::new(move |s: &str, i: &[u8]| {
        c.lock().unwrap().push(s.to_string());
        local(s, i)
    }))
}
fn sh(root: &PathBuf, run: Runner) -> Shell {
    Shell::new(root.to_str().unwrap(), run, ShellDialect::Bash).unwrap()
}

#[test]
fn scripts_are_static_per_method() {
    let mut seen: std::collections::HashMap<String, usize> = Default::default();
    for name in ["a b", "it's"] {
        let xjs = format!("{name}/x.js");
        let yjs = format!("{name}/y.js");
        let root = ws(&[(&xjs, b"x")]);
        let (calls, run) = recording();
        let f = sh(&root, run);
        f.list(&ListOpts::default()).unwrap();
        f.stat(&[xjs.clone()], true).unwrap();
        f.read(&[xjs.clone()]).unwrap();
        f.commit(&yjs, b"PAYLOAD-MARKER", &CommitOpts { create: true, expected_hash: None }).unwrap().unwrap();
        f.remove(&[yjs.clone()]).unwrap();
        f.exec("echo hi").unwrap();
        if let LockOutcome::Held(g) = f.lock("z.lock", "op").unwrap() {
            g.release();
        }
        for s in calls.lock().unwrap().iter() {
            assert!(!s.contains(root.to_str().unwrap()));
            assert!(!s.contains(name));
            assert!(!s.contains("PAYLOAD"));
            *seen.entry(s.clone()).or_default() += 1;
        }
        let _ = fs::remove_dir_all(&root);
    }
    for c in seen.values() {
        assert_eq!(c % 2, 0);
    }
}

#[test]
fn batched_one_run_for_1201_paths() {
    let names: Vec<String> = (0..1201).map(|i| format!("d/f{i}.js")).collect();
    let files: Vec<(&str, Vec<u8>)> = names.iter().enumerate().map(|(i, n)| (n.as_str(), format!("file {i}").into_bytes())).collect();
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(n, c)| (*n, c.as_slice())).collect();
    let root = ws(&refs);
    let (calls, run) = recording();
    let f = sh(&root, run);
    let st = f.stat(&names, true).unwrap();
    assert_eq!(calls.lock().unwrap().len(), 1);
    match &st[7].1 {
        StatRow::Found { hash, .. } => assert_eq!(hash.as_deref(), Some(sha1_upper(b"file 7").as_str())),
        _ => panic!("missing"),
    }
    let rd = f.read(&names).unwrap();
    assert_eq!(calls.lock().unwrap().len(), 2);
    assert_eq!(rd.len(), 1201);
    assert_eq!(rd[1200].1, b"file 1200");
    assert_eq!(f.list(&ListOpts::default()).unwrap().rows.len(), 1201);
    assert_eq!(calls.lock().unwrap().len(), 3);
    f.remove(&names).unwrap();
    assert_eq!(calls.lock().unwrap().len(), 4);
    assert_eq!(fs::read_dir(root.join("d")).unwrap().count(), 0);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn read_mis_sized_batch_is_reread_per_file() {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    let root = ws(&[("a.js", b"alpha"), ("b.js", b"bravo"), ("c.bin", &[0, 1, 2, 255])]);
    let calls = Arc::new(Mutex::new(0usize));
    let local = local_runner(ShellDialect::Bash);
    let c = calls.clone();
    let run: Runner = Arc::new(move |s, i| {
        *c.lock().unwrap() += 1;
        let out = local(s, i)?;
        if !out.contains("@DATA") {
            return Ok(out);
        }
        let (head, data) = out.split_once("@DATA\n").unwrap();
        let clean: String = data.chars().filter(|c| !c.is_whitespace()).collect();
        let mut bytes = b64.decode(clean).unwrap();
        bytes.push(b'!');
        Ok(format!("{head}@DATA\n{}\n", b64.encode(bytes)))
    });
    let f = sh(&root, run);
    let got = f.read(&v(&["a.js", "nope", "b.js", "c.bin"])).unwrap();
    assert_eq!(*calls.lock().unwrap(), 2);
    let keys: Vec<&str> = got.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["a.js", "b.js", "c.bin"]);
    assert_eq!(got[0].1, b"alpha");
    assert_eq!(got[1].1, b"bravo");
    assert_eq!(got[2].1, [0, 1, 2, 255]);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn commit_transport_failure_is_response_lost() {
    let root = ws(&[("a.js", b"a")]);
    let f = sh(&root, Arc::new(|_, _| Err("simulated: connection dropped after send".into())));
    let r = f.commit("a.js", b"b", &CommitOpts { expected_hash: Some(sha1_upper(b"a")), create: false }).unwrap().unwrap();
    assert_eq!(r.outcome, Outcome::ResponseLost);
    assert!(r.error.unwrap().contains("connection dropped"));
    let g = sh(&root, Arc::new(|_, _| Ok("what?\n".into())));
    let r = g.commit("a.js", b"b", &CommitOpts::default()).unwrap().unwrap();
    assert_eq!(r.outcome, Outcome::ResponseLost);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn commit_corrupt_payload_publishes_nothing() {
    let root = ws(&[("a.js", b"original")]);
    let local = local_runner(ShellDialect::Bash);
    let run: Runner = Arc::new(move |s, i| {
        if s.contains("CORRUPT") { local(s, &i[..i.len() - 4]) } else { local(s, i) }
    });
    let f = sh(&root, run);
    let r = f
        .commit("a.js", b"a replacement long enough to clip", &CommitOpts { expected_hash: Some(sha1_upper(b"original")), create: false })
        .unwrap()
        .unwrap();
    assert_eq!(r.outcome, Outcome::ResponseLost);
    assert!(r.error.unwrap().contains("corrupted"));
    assert_eq!(fs::read(root.join("a.js")).unwrap(), b"original");
    let stray: Vec<_> = fs::read_dir(&root).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().starts_with(".okcode-")).collect();
    assert!(stray.is_empty());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn missing_root_errors_rather_than_missing() {
    let root = std::env::temp_dir().join(format!("okcode-no-such-root-{}", std::process::id()));
    let f = sh(&root, local_runner(ShellDialect::Bash));
    let e = f.stat(&v(&["a.js"]), false).unwrap_err();
    assert!(e.contains("workspace root not found"), "{e}");
    let e = f.list(&ListOpts::default()).unwrap_err();
    assert!(e.contains("workspace root not found"), "{e}");
}

#[test]
fn lock_for_another_host_is_never_broken() {
    let root = ws(&[]);
    let local = local_runner(ShellDialect::Bash);
    let run: Runner = Arc::new(move |s, i| {
        if s.contains("uname -n") { local(&s.replace("$(uname -n)", "elsewhere"), i) } else { local(s, i) }
    });
    let f = sh(&root, run);
    let mut c = std::process::Command::new("true").spawn().unwrap();
    let pid = c.id();
    c.wait().unwrap();
    let host = okcode_access::common::hostname();
    fs::write(root.join("x.lock"), format!(r#"{{"pid":{pid},"host":"{host}","id":"old"}}"#)).unwrap();
    match f.lock("x.lock", "new").unwrap() {
        LockOutcome::Failed(r) => assert_eq!(r, "locked"),
        LockOutcome::Held(_) => panic!("lock was broken"),
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn quote_round_trips_through_sh() {
    for s in ["plain", "it's", "'", "''", "a\"b$c`d\\e", "new\nline", "— unicode"] {
        let out = std::process::Command::new("sh").arg("-c").arg(format!("printf '%s' {}", quote(s))).output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), s);
    }
}

#[test]
fn rejects_empty_root() {
    // Dialect is an enum and run is mandatory in Rust, so only the root check remains.
    assert!(Shell::new("", local_runner(ShellDialect::Bash), ShellDialect::Bash).is_err());
}

// ── stat.sh: its branches, and answers that are not whole ─────────────────

type Edits = &'static [(&'static str, &'static str)];
const BRANCHES: [(&str, Edits); 4] = [
    ("files0", &[]),
    ("xargs", &[("find -L -files0-from", "false")]),
    ("loop", &[("find -L -files0-from", "false"), ("xargs -0 -n 500 true", "false")]),
    ("loop, no mapfile", &[("find -L -files0-from", "false"), ("xargs -0 -n 500 true", "false"), ("mapfile", "false")]),
];

/// `prefix` goes before the script (a PATH with shims), `edits` take a branch away.
fn edited(prefix: String, edits: Edits) -> Runner {
    edited_as(prefix, edits, true)
}

/// `strict`: every edit must apply (else only those that do: the scripts a branch is not about).
fn edited_as(prefix: String, edits: Edits, strict: bool) -> Runner {
    let local = local_runner(ShellDialect::Bash);
    Arc::new(move |s: &str, i: &[u8]| {
        let mut s = format!("{prefix}{s}");
        for (a, b) in edits {
            assert!(!strict || s.contains(a), "{a}");
            s = s.replace(a, b);
        }
        local(&s, i)
    })
}

/// What the script of 15281a2 answers for the same paths.
fn old_stat(root: &PathBuf, names: &[String], hash: bool) -> Vec<(String, StatRow)> {
    use base64::Engine;
    let mut input = format!("{}\0{}\0", root.display(), if hash { 1 } else { 0 }).into_bytes();
    for n in names {
        input.extend_from_slice(n.as_bytes());
        input.push(0);
    }
    let raw = local_runner(ShellDialect::Bash)(include_str!("stat-15281a2.sh"), &input).unwrap();
    let clean: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD.decode(clean).unwrap();
    let t: Vec<String> = String::from_utf8(bytes).unwrap().split('\0').map(String::from).collect();
    let (mut meta, mut hashes, mut i) = (std::collections::HashMap::new(), std::collections::HashMap::new(), 0);
    while i + 1 < t.len() {
        if t[i] == "S" {
            meta.insert(t[i + 1].clone(), t[i + 2].clone());
            i += 3;
        } else {
            hashes.insert(t[i][42..].to_string(), t[i][..40].to_uppercase());
            i += 1;
        }
    }
    names
        .iter()
        .map(|n| {
            let k = format!("./{n}");
            let row = match meta.get(&k) {
                Some(m) if !hash || hashes.contains_key(&k) => {
                    let (size, mtime) = m.split_once(' ').unwrap();
                    StatRow::Found { size: size.parse().unwrap(), mtime: mtime.parse().unwrap(), hash: hashes.get(&k).cloned() }
                }
                _ => StatRow::Missing,
            };
            (n.clone(), row)
        })
        .collect()
}

#[test]
fn stat_branches_answer_as_15281a2() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let mut names: Vec<String> = (0..1201).map(|i| format!("d{}/{}f{i}.js", i % 7, "long".repeat(i % 40))).collect();
    let odd = ["-x", "-odd\nname", "sp ace ", "q'uo\"te", "back\\slash", "\u{5d0}\u{1F600}", "123", "tab\t", "$(id)", "*", "%s%n", "S", "E", "T", "ok", "!", "(", "d0/-type", "n\nl/x"];
    names.extend(odd.map(String::from));
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), n.as_bytes())).collect();
    let root = ws(&files);
    for (i, secs) in [0i64, 1, 499_162_500, 4_000_000_000, -5].into_iter().enumerate() {
        let at = if secs < 0 { std::time::UNIX_EPOCH - std::time::Duration::from_millis(1500) } else { std::time::UNIX_EPOCH + std::time::Duration::new(secs as u64, 123_456_789) };
        fs::File::options().write(true).open(root.join(&names[i])).unwrap().set_modified(at).unwrap();
    }
    for (to, n) in [("123", "link"), ("nowhere", "broken"), ("self", "self"), ("d0", "dirlink"), ("/etc/passwd", "out")] {
        symlink(to, root.join(n)).unwrap();
        names.push(n.into());
    }
    names.extend(["nope", "d0", "d0/f0.js/below", "dirlink/f0.js", "no-dir/x", "noaccess/x", "unreadable"].map(String::from));
    names.push("x".repeat(300));
    fs::write(root.join("unreadable"), "u").unwrap();
    fs::set_permissions(root.join("unreadable"), fs::Permissions::from_mode(0)).unwrap();
    fs::create_dir(root.join("noaccess")).unwrap();
    fs::write(root.join("noaccess/x"), "u").unwrap();
    fs::set_permissions(root.join("noaccess"), fs::Permissions::from_mode(0)).unwrap();
    for hash in [false, true] {
        let want = old_stat(&root, &names, hash);
        assert!(want.iter().filter(|(_, r)| *r != StatRow::Missing).count() > 1200);
        assert_eq!(want, LocalFs::new(&root).unwrap().stat(&names, hash).unwrap());
        for (b, e) in BRANCHES {
            assert_eq!(sh(&root, edited(String::new(), e)).stat(&names, hash).unwrap(), want, "{b} hash {hash}");
        }
    }
    // every path missing, one path, all the same path
    for ns in [v(&["nope"]), v(&["123"]), v(&["123", "123"]), vec!["nope".to_string(); 700]] {
        for (b, e) in BRANCHES {
            assert_eq!(sh(&root, edited(String::new(), e)).stat(&ns, false).unwrap(), old_stat(&root, &ns, false), "{b}");
        }
    }
    fs::set_permissions(root.join("noaccess"), fs::Permissions::from_mode(0o755)).unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_stat_that_died_on_the_way_is_an_error_never_missing_files() {
    use std::os::unix::fs::PermissionsExt;
    let names: Vec<String> = (0..4001).map(|i| format!("d{}/a-rather-long-file-name-{i}.js", i % 7)).collect();
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), n.as_bytes())).collect();
    let root = ws(&files);
    let bin = ws(&[]);
    let shim = |dir: &str, prog: &str, body: &str| -> String {
        let d = bin.join(dir);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(prog), format!("#!/bin/bash\n{body}")).unwrap();
        fs::set_permissions(d.join(prog), fs::Permissions::from_mode(0o755)).unwrap();
        format!("PATH={}:$PATH\n", d.display())
    };
    // The capability probes pass; the real find dies part way (`%T@` is only in the real one).
    let partial = |sig: &str| {
        format!("case \"$*\" in *%T@*) n=$(cat {c} 2>/dev/null || echo 0); echo $((n+1)) > {c}; [ $n -ge $SKIP ] || exec /usr/bin/find \"$@\"; /usr/bin/find \"$@\" | head -c 10000; {sig};; *) exec /usr/bin/find \"$@\";; esac\n", c = bin.join("count").display())
    };
    let reset = || { let _ = fs::remove_file(bin.join("count")); };
    let mut cases: Vec<(String, String)> = vec![];
    for (i, (name, sig)) in [("killed", "kill -9 $$"), ("segv", "kill -SEGV $$"), ("exit 1 half way", "exit 1"), ("exit 0 half way", "exit 0"), ("exit 2", "exit 2"), ("cannot exec", "exit 127")].into_iter().enumerate() {
        let p = shim(&format!("f{i}"), "find", &partial(sig));
        cases.push((format!("find {name}"), format!("{p}export SKIP=0\n")));
        if sig != "kill -SEGV $$" {
            cases.push((format!("later find {name}"), format!("{p}export SKIP=2\n")));
        }
    }
    for (b, e) in BRANCHES {
        for hash in [false, true] {
            for (name, prefix) in &cases {
                let one_find = b == "files0" && !hash;
                if one_find && name.starts_with("later") {
                    continue; // one find, no later one
                }
                reset();
                let r = sh(&root, edited(prefix.clone(), e)).stat(&names, hash);
                assert!(r.is_err(), "{b} hash {hash}: {name}");
            }
        }
        // base64 dies; the answer is cut in transit; the request is cut in transit
        // (5 bytes = the end marker; less leaves every path whole, and the answer good)
        let p = shim("b64", "base64", "head -c 5000 | /usr/bin/base64; kill -9 $$\n");
        assert!(sh(&root, edited(p, e)).stat(&names, false).is_err(), "{b}: base64");
        for cut in [5usize, 6, 80, 5000] {
            let inner = edited(String::new(), e);
            let run: Runner = Arc::new(move |s, i| inner(s, i).map(|o| o.trim_end()[..o.trim_end().len() - cut * 4].to_string()));
            assert!(sh(&root, run).stat(&names, false).is_err(), "{b}: answer cut {cut}");
            let inner = edited(String::new(), e);
            let run: Runner = Arc::new(move |s, i| inner(s, &i[..i.len() - cut]));
            assert!(sh(&root, run).stat(&names, false).is_err(), "{b}: request cut {cut}");
        }
        for out in ["", "\n", "T\n", "!!!"] {
            let run: Runner = Arc::new(move |_, _| Ok(out.to_string()));
            assert!(sh(&root, run).stat(&names, false).is_err());
        }
        // a slow reader (a full pipe) is only slow
        let p = shim("slow", "base64", "sleep 0.3; exec /usr/bin/base64 \"$@\"\n");
        let got = sh(&root, edited(p, e)).stat(&names, false).unwrap();
        assert!(got.iter().all(|(_, r)| *r != StatRow::Missing), "{b}: slow reader");
    }
    // xargs itself, and the sh it runs
    let p = shim("xa", "xargs", "case \"$*\" in *true) exec /usr/bin/xargs \"$@\";; esac\nhead -c 60000 | /usr/bin/xargs \"$@\"; kill -9 $$\n");
    assert!(sh(&root, edited(p, BRANCHES[1].1)).stat(&names, false).is_err(), "xargs killed");
    let p = shim("xs", "sh", "kill -9 $$\n");
    assert!(sh(&root, edited(p, BRANCHES[1].1)).stat(&names, false).is_err(), "xargs' sh killed");
    // hashing: killed is an error, unreadable is missing (contract tests)
    let p = shim("sha", "sha1sum", "[ $# -lt 5 ] && exec /usr/bin/sha1sum \"$@\"; /usr/bin/sha1sum \"$@\" | head -c 1000; kill -9 $$\n");
    assert!(sh(&root, edited(p, &[])).stat(&names, true).is_err(), "sha1sum killed");
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&bin);
}

/// A PATH whose find (and with `all`, stat, base64, sha1sum, …) is busybox's. None: no busybox here.
fn busybox(all: bool) -> Option<(PathBuf, String)> {
    let bb = ["/usr/bin/busybox", "/bin/busybox"].into_iter().find(|p| std::path::Path::new(p).exists())?;
    let d = ws(&[]);
    for a in if all { &["find", "stat", "base64", "sha1sum", "head", "xargs", "dirname"][..] } else { &["find"][..] } {
        std::os::unix::fs::symlink(bb, d.join(a)).unwrap();
    }
    let p = format!("PATH={}:$PATH\n", d.display());
    Some((d, p))
}

#[test]
fn without_gnu_find_list_and_stat_agree() {
    let odd = ["-x", "new\nline", "sp ace ", "back\\slash", "d/%s", "d/(", "\u{5d0}"];
    let files: Vec<(&str, &[u8])> = odd.iter().map(|n| (*n, n.as_bytes())).collect();
    let root = ws(&files);
    let mut ask: Vec<String> = odd.iter().map(|s| s.to_string()).collect();
    ask.extend(["nope".to_string(), "d".into()]);
    let gnu = sh(&root, edited(String::new(), &[])).stat(&ask, true).unwrap();
    for all in [false, true] {
        let Some((bin, prefix)) = busybox(all) else { return };
        let f = sh(&root, edited(prefix.clone(), &[]));
        let st = f.stat(&ask, true).unwrap();
        let lite = f.stat(&ask, false).unwrap();
        let rows = f.list(&ListOpts::default()).unwrap().rows;
        assert_eq!(rows.len(), odd.len(), "all {all}");
        for (i, (p, r)) in st.iter().enumerate() {
            let (StatRow::Found { size, mtime, hash }, StatRow::Found { size: gs, mtime: gm, hash: gh }) = (r, &gnu[i].1) else {
                assert_eq!((r, &gnu[i].1), (&StatRow::Missing, &StatRow::Missing), "{p}");
                continue;
            };
            assert_eq!((size, hash), (gs, gh));
            // GNU stat: find's own number. busybox: its whole second.
            assert_eq!(*mtime, if all { gm.floor() } else { *gm }, "{p}");
            let l = rows.iter().find(|x| x.path == *p).unwrap();
            assert_eq!((l.size, l.mtime), (*size, *mtime), "list and stat agree on {p}");
            assert_eq!(lite[i].1, StatRow::Found { size: *size, mtime: *mtime, hash: None });
        }
        // a later stat that dies is an error here too
        fs::write(bin.join("cut"), "").unwrap();
        let kill = format!("{prefix}stat() {{ case \"$*\" in *new*) kill -9 $BASHPID;; esac; command stat \"$@\"; }}\n");
        assert!(sh(&root, edited(kill, &[])).stat(&ask, false).is_err(), "all {all}: killed stat");
        let _ = fs::remove_dir_all(&bin);
    }
    let _ = fs::remove_dir_all(&root);
}

/// A find with -printf whose `-path` never matches the sentinels (bfs, uutils): `which` picks the ones it lacks.
#[test]
fn a_find_without_the_sentinel_only_costs_speed() {
    use std::os::unix::fs::PermissionsExt;
    let names: Vec<String> = (0..40).map(|i| format!("d/f{i}")).chain(["-x".into(), "new\nline".into(), "nope".into(), "d".into()]).collect();
    let files: Vec<(&str, &[u8])> = names[..42].iter().map(|n| (n.as_str(), n.as_bytes())).collect();
    let root = ws(&files);
    for (lacks, why) in [("./.", "files0"), (".//.", "slices"), ("*", "both")] {
        let bin = ws(&[]);
        let hide = if lacks == "*" { "./.|.//.".to_string() } else { lacks.to_string() };
        fs::write(
            bin.join("find"),
            format!("#!/bin/bash\na=(); p=\nfor x; do if [ \"$p\" = -path ]; then case $x in {hide}) x=/never;; esac; fi; a+=(\"$x\"); p=$x; done\nexec /usr/bin/find \"${{a[@]}}\"\n"),
        )
        .unwrap();
        fs::set_permissions(bin.join("find"), fs::Permissions::from_mode(0o755)).unwrap();
        let prefix = format!("PATH={}:$PATH\n", bin.display());
        for hash in [false, true] {
            let want = old_stat(&root, &names, hash);
            assert_eq!(sh(&root, edited(prefix.clone(), &[])).stat(&names, hash).unwrap(), want, "{why} hash {hash}");
            let e: Edits = &[("find -L -files0-from", "false")];
            if !hash {
                assert_eq!(sh(&root, edited(prefix.clone(), e)).stat(&names, hash).unwrap(), want, "{why}, no files0");
            }
        }
        let rows = sh(&root, edited(prefix, &[])).list(&ListOpts::default()).unwrap().rows;
        let st = sh(&root, edited(String::new(), &[])).stat(&names, false).unwrap();
        for r in rows {
            assert!(st.iter().any(|(p, s)| *p == r.path && *s == StatRow::Found { size: r.size, mtime: r.mtime, hash: None }), "{}", r.path);
        }
        let _ = fs::remove_dir_all(&bin);
    }
    let _ = fs::remove_dir_all(&root);
}

/// statTree / listDirs: bash answers as localFs (keys excepted: same where both use find's form).
#[test]
fn tree_bash_agrees_with_local() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let root = ws(&[("a.js", b"a"), ("d/b.js", b"b"), ("d/e e/c.js", b"c"), ("d/node_modules/x.js", b"x"), ("d/.cache/y", b"y"), ("n\nl/z", b"z"), ("-d/w", b"w")]);
    fs::create_dir_all(root.join("empty/deeper")).unwrap();
    symlink("d", root.join("dlink")).unwrap();
    fs::create_dir(root.join("shut")).unwrap();
    fs::write(root.join("shut/s"), "s").unwrap();
    fs::set_permissions(root.join("shut"), fs::Permissions::from_mode(0)).unwrap();
    let local = LocalFs::new(&root).unwrap();
    let skip: Vec<String> = DEFAULT_SKIP.iter().map(|s| s.to_string()).collect();
    let norm = |l: DirList| {
        let mut f: Vec<(String, u64, f64)> = l.files.into_iter().map(|r| (r.path, r.size, r.mtime)).collect();
        let mut d: Vec<String> = l.dirs.into_iter().map(|r| r.path).collect();
        f.sort_by(|a, b| a.0.cmp(&b.0));
        d.sort();
        (f, d)
    };
    let dirs = v(&["", "d", "nope", "a.js", "dlink", "n\nl", "-d", "shut"]);
    let paths = v(&["a.js", "d", "nope", "dlink/b.js"]);
    let bb = busybox(true);
    let mut ways: Vec<(&str, Edits, String)> = BRANCHES.iter().map(|(b, e)| (*b, *e, String::new())).collect();
    if let Some((_, p)) = &bb {
        ways.push(("busybox", &[], p.clone()));
    }
    for (b, e, pre) in ways {
        let f = sh(&root, edited_as(pre.clone(), e, false));
        for (asked, rec) in [(v(&[""]), true), (dirs.clone(), false), (v(&["d", "-d"]), true)] {
            let mut want = norm(local.list_dirs(&asked, rec, &skip).unwrap().unwrap());
            if b == "busybox" {
                want.0.iter_mut().for_each(|x| x.2 = x.2.floor());
            }
            assert_eq!(norm(f.list_dirs(&asked, rec, &skip).unwrap().unwrap()), want, "{b} {asked:?} {rec}");
        }
        let full: Vec<String> = norm(local.list_dirs(&v(&[""]), true, &skip).unwrap().unwrap()).0.into_iter().map(|x| x.0).collect();
        let mut listed: Vec<String> = f.list(&ListOpts::default()).unwrap().rows.into_iter().map(|r| r.path).collect();
        listed.sort();
        assert_eq!(listed, full, "{b}: recursive from the root is list()");
        let (rows, keys) = f.stat_tree(&paths, &dirs).unwrap().unwrap();
        let (lrows, lkeys) = local.stat_tree(&paths, &dirs).unwrap().unwrap();
        let floor = |r: &StatRow| match r {
            StatRow::Found { size, mtime, .. } if b == "busybox" => StatRow::Found { size: *size, mtime: mtime.floor(), hash: None },
            r => r.clone(),
        };
        assert_eq!(rows, lrows.iter().map(floor).collect::<Vec<_>>(), "{b}");
        let present: Vec<bool> = keys.iter().map(|k| k.is_some()).collect();
        if b == "busybox" {
            // whole seconds: the key of a directory changed within the second may not move
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
        // local: a link to a directory is not one; bash follows it (it is then a different key from "d")
        assert_eq!(present, vec![true, true, false, false, true, true, true, true], "{b}");
        assert_eq!(lkeys.iter().map(|k| k.is_some()).collect::<Vec<_>>(), vec![true, true, false, false, false, true, true, true]);
        let before = keys.clone();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(root.join("d/new.js"), "n").unwrap();
        let after = f.stat_tree(&paths, &dirs).unwrap().unwrap().1;
        assert_ne!(after[1], before[1], "{b}: a new entry changes the key");
        assert_eq!(after[0], before[0], "{b}: not its parent's");
        fs::remove_file(root.join("d/new.js")).unwrap();
        // the listing as much as the stat must come back whole
        let inner = edited_as(pre.clone(), e, false);
        let cut: Runner = Arc::new(move |s, i| inner(s, i).map(|o| o[..o.len() - 6].to_string()));
        assert!(sh(&root, cut.clone()).list_dirs(&v(&[""]), true, &skip).is_err(), "{b}");
        assert!(sh(&root, cut).stat_tree(&paths, &dirs).is_err(), "{b}");
    }
    fs::set_permissions(root.join("shut"), fs::Permissions::from_mode(0o755)).unwrap();
    let _ = fs::remove_dir_all(&root);
}
