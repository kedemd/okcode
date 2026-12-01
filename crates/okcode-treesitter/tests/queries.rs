//! extract_for runs a grammar's tags and imports queries as ONE query (the tags patterns, then the imports
//! patterns: one cursor over the tree instead of two). Its matches, split by pattern, must be exactly the two
//! queries' own matches in the same order: samples per grammar here, and every file of a handled language under
//! `OKCODE_QUERY_CORPUS=<dir>[:<dir>…]` with `cargo test --release -p okcode-treesitter --test queries -- --ignored`.
use okcode_treesitter::query_texts_for;
use std::path::Path;
use tree_sitter::{Parser, Query, QueryCursor, StreamingIterator};

type Match = (usize, Vec<(String, usize, usize)>);

fn run(query: &Query, first: usize, tree: &tree_sitter::Tree, src: &[u8]) -> Vec<Match> {
    let names = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), src);
    let mut out = Vec::new();
    while let Some(m) = matches.next() {
        let caps = m.captures.iter().map(|c| (names[c.index as usize].to_string(), c.node.start_byte(), c.node.end_byte())).collect();
        out.push((m.pattern_index - first, caps));
    }
    out
}

/// Queries compiled once per grammar (what extract_for does too: compiling is the slow part).
struct Compiled {
    tags: Query,
    imports: Query,
    both: Query,
    split: usize,
}

fn same(path: &str, src: &str, cache: &mut Vec<(String, Compiled)>) -> Result<(), String> {
    let Some((lang, tags, imports)) = query_texts_for(path) else { return Ok(()) };
    let key = tags.clone();
    if !cache.iter().any(|(k, _)| *k == key) {
        let both = Query::new(&lang, &format!("{tags}\n{imports}")).unwrap();
        let split = (0..both.pattern_count()).find(|&i| both.start_byte_for_pattern(i) >= tags.len()).unwrap_or(both.pattern_count());
        let c = Compiled { tags: Query::new(&lang, &tags).unwrap(), imports: Query::new(&lang, imports).unwrap(), both, split };
        assert_eq!(c.split, c.tags.pattern_count(), "{path}: the split");
        cache.push((key.clone(), c));
    }
    let c = &cache.iter().find(|(k, _)| *k == key).unwrap().1;
    let mut parser = Parser::new();
    parser.set_language(&lang).unwrap();
    let tree = parser.parse(src, None).unwrap();
    let both = run(&c.both, 0, &tree, src.as_bytes());
    let (t1, i1): (Vec<Match>, Vec<Match>) = both.into_iter().partition(|m| m.0 < c.split);
    let i1: Vec<Match> = i1.into_iter().map(|(p, caps)| (p - c.split, caps)).collect();
    let (t2, i2) = (run(&c.tags, 0, &tree, src.as_bytes()), run(&c.imports, 0, &tree, src.as_bytes()));
    if t1 != t2 {
        return Err(format!("{path}: tags differ ({} vs {} matches)", t1.len(), t2.len()));
    }
    if i1 != i2 {
        return Err(format!("{path}: imports differ ({} vs {} matches)", i1.len(), i2.len()));
    }
    Ok(())
}

#[test]
fn samples() {
    let srcs = [
        ("a.ts", "import x, { y as z } from './m';\nimport * as ns from 'n';\nexport { a } from 'b';\nexport * from 'c';\nconst r = require('r');\n\
                  /** doc */\nexport class A extends B implements C<D>, E { m() { this.n(); new F(); } }\ninterface I extends J<K> {}\n\
                  export const f = () => g(1);\nlet v = new W(); v = h();\ntype T = { a: string };\nenum En { A }\nfunction q(): void {}\n"),
        ("b.tsx", "import React from 'react';\n// c1\n// c2\nexport function App() { return <Panel a={1}><div/><Item/></Panel>; }\nconst o = { k: () => 1 };\n"),
        ("c.py", "import os\nfrom . import x as y\nclass C(B):\n    \"\"\"d\"\"\"\n    def m(self):\n        self.n(); z = Foo()\n"),
        ("d.go", "package p\nimport (\n  \"fmt\"\n  f \"os\"\n)\ntype T struct{}\nfunc (t *T) M() { fmt.Println(1); t.N() }\nconst C = 1\n"),
        ("e.rs", "use a::b::{c, d as e};\nuse f::*;\nmod m;\n/// doc\npub struct S;\nimpl T for S { fn m(&self) { self.n(); g(); } }\nmacro_rules! mm { () => {} }\n"),
        ("f.php", "<?php\nnamespace N;\nuse A\\B as C, D;\nclass K extends L implements M { function m() { $this->n(); new P(); define('X', 1); } }\n"),
        ("g.java", "package p;\nimport a.b.C;\nimport static d.E.*;\n/** doc */\npublic class K extends L implements M { void m() { n(); new P(); } }\n"),
        ("h.cs", "using System;\nusing A = B.C;\nnamespace N { public class K : L, IM { void M() { N(); new P(); } } }\n"),
        ("i.c", "#include <stdio.h>\n#include \"x.h\"\n/* doc */\nstatic int f(int a) { return g(a); }\nstruct S { int x; };\n"),
        ("j.cpp", "#include <vector>\nusing namespace std;\nnamespace n { template<class T> class K : public L { void m() { f(); this->g(); } }; }\n"),
    ];
    let mut cache = Vec::new();
    for (path, s) in srcs {
        same(path, s, &mut cache).unwrap();
    }
}

fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&p, out),
            Ok(t) if t.is_file() && query_texts_for(&p.to_string_lossy()).is_some() => out.push(p),
            _ => {}
        }
    }
}

#[test]
#[ignore]
fn corpus() {
    let Ok(dir) = std::env::var("OKCODE_QUERY_CORPUS") else { return };
    let mut files = Vec::new();
    for d in dir.split(':') {
        walk(Path::new(d), &mut files);
    }
    let (mut n, mut bad, mut cache) = (0, Vec::new(), Vec::new());
    for f in &files {
        let Ok(bytes) = std::fs::read(f) else { continue };
        if bytes.len() > 4 << 20 {
            continue;
        }
        let src = String::from_utf8_lossy(&bytes);
        n += 1;
        if let Err(e) = same(&f.display().to_string(), &src, &mut cache) {
            bad.push(e);
        }
    }
    eprintln!("{n} files compared, {} differ", bad.len());
    assert!(bad.is_empty(), "{}", bad.iter().take(5).cloned().collect::<Vec<_>>().join("\n"));
}
