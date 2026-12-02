//! TypeScript's and TSX's direct pass (src/tstags.rs) gives exactly what the query cursor gives: the same matches in
//! the same order, and so the same symbols, imports and references. `OKCODE_TS_CORPUS=<dir>[:<dir>…] cargo test
//! --release -p okcode-treesitter --test tstags -- --ignored` compares every .ts/.mts/.cts/.tsx file under the
//! directories too, and every .js/.jsx/.mjs/.cjs file read as TSX (the JSX fallback's grammar).
use okcode_treesitter::{extract_for, extract_for_by_queries, query_texts_for, ts_matches, TS_IMPORT_PATTERNS, TS_TAG_PATTERNS};
use std::path::Path;

fn first_diff(a: &str, b: &str) -> String {
    let at = a.bytes().zip(b.bytes()).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
    let from = at.saturating_sub(200);
    let cut = |s: &str| s.get(from..(at + 200).min(s.len())).unwrap_or("").to_string();
    format!("differs at {at}\n  direct:  …{}\n  queries: …{}", cut(a), cut(b))
}

fn same(path: &str, src: &str) -> Result<(), String> {
    let (d, q) = (ts_matches(path, src, true)?, ts_matches(path, src, false)?);
    for (what, d, q) in [("tags", &d.0, &q.0), ("imports", &d.1, &q.1)] {
        if d != q {
            let at = d.iter().zip(q.iter()).position(|(x, y)| x != y).unwrap_or(d.len().min(q.len()));
            return Err(format!(
                "{path}: {what} match {at} of {}/{}\n  direct:  {:?}\n  queries: {:?}",
                d.len(),
                q.len(),
                d.get(at.saturating_sub(1)..(at + 2).min(d.len())),
                q.get(at.saturating_sub(1)..(at + 2).min(q.len()))
            ));
        }
    }
    let (a, b) = (extract_for("typescript", path, src), extract_for_by_queries("typescript", path, src));
    let (a, b) = (format!("{a:?}"), format!("{b:?}"));
    if a == b { Ok(()) } else { Err(format!("{path}: {}", first_diff(&a, &b))) }
}

const SAMPLES: &[(&str, &str)] = &[
    // docs: a run of comments, a `;` or a decorator or a statement breaking it, a blank line (no break), the
    // constructor (no doc pattern match), class expressions, generators, declarators with several functions
    ("a.ts", "/** A. */\n// more\nexport class A extends B implements C<D>, E {\n  /** m doc */\n  // two\n  m() { this.n(); new F(); }\n\
              // c1\n  ;\n  // c2\n  k(): void {}\n  // dec\n  @dec() d() {}\n  /** ctor */ constructor() { super(); }\n  static #p = 1;\n\
              get g() { return 1 }\n  /* a */ /* b */ 'q'() {}\n}\n\n// lone\n\nfunction f() {}\n/** g */\nfunction* gen() {}\n\
              const h = function named() {}, i = () => 1, j = 2;\nvar v1 = () => 0, v2 = function () {};\nlet { d1, d2 } = o;\n\
              // e\nexport const ex = () => g(1);\nexport let el = 1, em = async () => 2;\nconst K = class Inner { x() {} };\n\
              const L = class { y() {} };\n/** z */ export default class {}\n"),
    // assignments, pairs, calls, members, new, export =, binds
    ("b.ts", "a = () => 1;\nobj.p = function () {};\nobj['q'] = () => 2;\nthis.r = () => 3;\n(x) = () => 4;\n\
              const o = { k: () => 1, 'l': () => 2, m: 3, n() {}, [c]: () => 4, p: function () {} };\n\
              f(); require('x'); g.h(); this.i(); a.b.c(); (d)(); e?.f(); new G(); new a.B(); new (c())(); new H;\n\
              let x = new Foo(), y = Bar(), z = new a.Baz(), w = baz.qux();\nx = new Foo(); y = Bar(); x.y = Z(); [p] = Q();\n\
              export = foo;\n"),
    ("c.ts", "export = 1;\n"),
    ("d.ts", "export = a = new A();\n"),
    ("e.ts", "export default x = f();\nexport default y = () => 1;\n"),
    // types, interfaces, enums, signatures, modules, heritage
    ("f.ts", "interface I extends J<K>, L, M.N {\n  m(): void;\n  p: string;\n}\ntype T = { a: string; b: U<V> };\nenum En { A, B }\n\
              declare function sig(a: number): string;\nabstract class Ab extends Base implements I, J<X> {\n  abstract am(): void;\n  m(x: Y): Z { return x }\n}\n\
              class Cl extends mixin(A) implements I {}\nclass Cm extends a.b implements x.Y {}\nnamespace Ns { export const q = 1; }\n\
              module Mo.Inner { }\ndeclare module 'quoted' { }\nfunction over(a: string): void;\nfunction over(a: any) {}\n\
              let t: Foo = new Foo<Bar>();\nconst fa = (a: A, b: B<C>): D => a;\n"),
    // imports and re-exports, require forms, escapes in a source string (several fragments)
    ("g.ts", "import x, { y as z, w, type T, 'str' as s } from './m';\nimport * as ns from 'n';\nimport './side';\nimport type { Q } from 'q';\n\
              import def, * as all from 'both';\nimport esc from 'a\\u0041b\\nc';\nimport {} from 'empty';\nimport e2 from '';\nimport r = require('old');\n\
              export { a, b as c, default as dd } from 'b';\nexport * from 'c';\nexport * as nsx from 'd';\nexport { local };\n\
              const r1 = require('r'), r2 = require('s');\nvar r3 = require('t');\nlet { a1, b1: c1, ...rest } = require('u');\n\
              const { d1 } = require(`tpl`);\nconst [e1] = require('v');\nrequire('w');\nrequire('x1', 'x2');\nfoo.require('y');\n\
              const notreq = req('z');\nexport { k } from 'k\\'s';\nfunction inner() { const n = require('nested'); require('bare'); }\n"),
    // syntax errors: recovered trees, definitions inside ERROR nodes (no docs), missing names
    ("h.ts", "class A {\n  // doc\n  m( {\n  }\n  /** k */ k() {}\n}\nfunction (\n/** f */ function f() {}\nconst = () => 1;\nimport { from 'x';\n\
              interface extends J {}\nclass B extends {}\nlet q = new ;\nexport = ;\n"),
    // definitions whose parent is an ERROR node: the definition matches, without the comments before it
    ("h2.ts", "if (\n// c\nfunction f() {}\n"),
    ("h3.ts", "class { // c\n m() {} ]\n"),
    ("h4.ts", "foo(\n/** d */\nclass A {}\n"),
    ("i.ts", "// a\n/* b */ function f() {\n  // inner\n  function g() {}\n}\n/** x */\n@dec\nclass D {}\n"),
    ("j.ts", ""),
    ("k.ts", "// only a comment\n"),
    ("l.ts", "const s = 'é';\nclass Ü extends Ö { ñ() { return ñ(); } }\n// ü\nfunction ß() {}\n"),
    // TSX: components (capitalised) vs elements, member names, fragments, docs on components
    ("m.tsx", "import React from 'react';\n// c1\n// c2\nexport function App() { return <Panel a={1}><div/><Item/><a.B/><>x</><lower/></Panel>; }\n\
               const o = { k: () => 1 };\n/** W */\nconst W = () => <Wrap><Inner x={<Deep/>}/></Wrap>;\nclass V extends React.Component { render() { return <X/>; } }\n"),
    ("n.tsx", "const a = <T,>(x: T) => x;\nfunction f() { return <div>{items.map(i => <Row key={i}/>)}</div> }\n<Broken\n"),
];

#[test]
fn samples() {
    for (path, src) in SAMPLES {
        same(path, src).unwrap();
    }
}

/// tstags.rs numbers the patterns: a change to the .scm files must show here.
#[test]
fn pattern_counts() {
    for (path, tsx) in [("x.ts", false), ("x.tsx", true)] {
        let (lang, tags, imports) = query_texts_for(path).unwrap();
        let t = tree_sitter::Query::new(&lang, &tags).unwrap();
        let i = tree_sitter::Query::new(&lang, imports).unwrap();
        assert_eq!(t.pattern_count(), TS_TAG_PATTERNS[usize::from(tsx)], "{path}: tags patterns");
        assert_eq!(i.pattern_count(), TS_IMPORT_PATTERNS, "{path}: imports patterns");
    }
}

fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&p, out),
            Ok(t) if t.is_file() && p.extension().is_some_and(|x| ["ts", "mts", "cts", "tsx", "js", "jsx", "mjs", "cjs"].iter().any(|e| x == *e)) => out.push(p),
            _ => {}
        }
    }
}

#[test]
#[ignore]
fn corpus() {
    let Ok(dir) = std::env::var("OKCODE_TS_CORPUS") else { return };
    let mut files = Vec::new();
    for d in dir.split(':') {
        walk(Path::new(d), &mut files);
    }
    let (mut n, mut bad) = (0, Vec::new());
    for f in &files {
        let Ok(bytes) = std::fs::read(f) else { continue };
        if bytes.len() > 4 << 20 {
            continue;
        }
        let src = String::from_utf8_lossy(&bytes);
        n += 1;
        let mut path = f.display().to_string();
        if f.extension().is_some_and(|x| ["js", "jsx", "mjs", "cjs"].iter().any(|e| x == *e)) {
            path.push_str(".tsx");
        }
        if let Err(e) = same(&path, &src) {
            bad.push(e);
        }
    }
    eprintln!("{n} files compared, {} differ", bad.len());
    assert!(bad.is_empty(), "{}", bad.iter().take(5).cloned().collect::<Vec<_>>().join("\n"));
}
