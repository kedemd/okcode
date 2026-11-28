//! One-way fold pin between okcode's grep and okdb's trigram index: for every code point `a` and every `b`
//! that okcode's ignore-case regex matches for it (regex-syntax 0.8.11 simple case folding, the crate
//! fancy-regex 0.13 compiles okcode's `(?i)` patterns with), okdb's `contains` for a literal holding `a`
//! must return the doc holding `b` (i.e. okdb's `canon(a) == canon(b)`). okdb's `canon` is not linked into
//! okcode (okcode reaches okdb only through its C bridge), so the check runs through `fts.contains` on
//! crafted docs: one doc `@b@` per cased code point, one query `@a@` per cased code point.
//!
//! Needs an okdb with trigram indexes: OKDB_NATIVE_BINARY. Without it the test says so and passes.
use okcode_core::db::{DbHost, DbOptions};
use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};
use serde_json::{json, Value};
use std::collections::HashSet;

fn fold_class(c: char) -> Vec<char> {
    let mut cls = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
    cls.case_fold_simple();
    cls.iter().flat_map(|r| (r.start() as u32..=r.end() as u32).filter_map(char::from_u32)).collect()
}

#[test]
fn okdb_canon_covers_okcode_case_folding() {
    if std::env::var_os("OKDB_NATIVE_BINARY").is_none() {
        eprintln!("\n*** SKIPPED okdb_canon_covers_okcode_case_folding: OKDB_NATIVE_BINARY (an okdb with trigram indexes) is not set — the fold pin was NOT checked ***\n");
        return;
    }
    let classes: Vec<(char, Vec<char>)> =
        (0u32..=0x10FFFF).filter_map(char::from_u32).map(|c| (c, fold_class(c))).filter(|(_, cl)| cl.len() > 1).collect();
    assert!(classes.len() > 2800, "regex-syntax simple folding: {} cased code points", classes.len());
    let dir = std::env::temp_dir().join(format!("okcode-trifold-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = DbHost::new(&dir, DbOptions { raw: json!({ "auth": { "open": true } }) }).unwrap();
    db.open().unwrap();
    let env = "default";
    db.call("env", Some(env), "ensureType", vec![json!("t")]).unwrap();
    let key = |c: char| format!("d{:x}", c as u32);
    let ops: Vec<Value> = classes.iter().map(|(b, _)| json!({ "action": "put", "args": ["t", key(*b), { "c": format!("@{b}@") }] })).collect();
    for chunk in ops.chunks(500) {
        db.call("env", Some(env), "commit", vec![json!(chunk)]).unwrap();
    }
    match db.call("fts", None, "ensure", vec![json!("t"), json!("g"), json!({ "kind": "trigram", "fields": ["c"] }), json!(env)]) {
        Ok(_) => {}
        Err(e) if e.code.as_deref() == Some("FTS_BUILD_CONTINUE") => okcode_core::db::drive_build(&db, "t", "g", env, None).unwrap(),
        Err(e) if e.code.as_deref() == Some("FIELD_RESOLVER_PENDING") => okcode_core::db::drive_build(&db, "t", "g", env, Some(json!(true))).unwrap(),
        Err(e) => panic!("trigram index: {e:?}"),
    }
    let _ = db.call("fts", Some(env), "ready", vec![json!("t"), json!("g"), json!(env)]);
    let mut bad = vec![];
    for (a, cls) in &classes {
        let got = db.call("fts", None, "contains", vec![json!("t"), json!("g"), json!(format!("@{a}@")), json!({}), json!(env)]).unwrap();
        let got: HashSet<String> = got.as_array().expect("trigram contains answers").iter().filter_map(|k| k.as_str().map(String::from)).collect();
        // not vacuous: the answer is the orbit (canon may merge a little more), not the whole type
        assert!(got.len() <= cls.len() + 4, "U+{:04X}: {} candidates for a {}-member orbit", *a as u32, got.len(), cls.len());
        for b in cls {
            if !got.contains(&key(*b)) {
                bad.push(format!("U+{:04X} ~ U+{:04X}", *a as u32, *b as u32));
            }
        }
    }
    let _ = db.close();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(bad.is_empty(), "okdb canon disagrees with okcode's folding on {} pairs: {:?}", bad.len(), &bad[..bad.len().min(20)]);
    eprintln!("{} cased code points: every regex-syntax fold pair is covered by okdb's trigram canon", classes.len());
}
