//! TypeScript's and TSX's direct pass (src/tstags.rs) gives exactly what the query cursor gives: the same matches in
//! the same order, and so the same symbols, imports and references. `OKCODE_TS_CORPUS=<dir>[:<dir>…] cargo test
//! --release -p okcode-treesitter --test tstags -- --ignored` compares every .ts/.mts/.cts/.tsx file under the
//! directories too, and every .js/.jsx/.mjs/.cjs file read as TSX (the JSX fallback's grammar). `repo_corpus` does the
//! same for the repository's own JS (lib/, test/, bin/, scripts/) in every `cargo test`.
//!
//! A difference would be stored with no analyzer-version change and never re-read, so besides the samples: seeded
//! random edits of every sample (`mutants`), the query files' text pinned (`query_text`), and OKCODE_TS_WALK
//! (`cursor` / `verify`, treesitter.rs `TsWalk`) tested here.
use okcode_treesitter::{
    extract_for, extract_for_by_queries, query_texts_for, set_ts_walk, ts_matches, ts_walk, ts_walk_mismatches, TsWalk, TS_IMPORT_PATTERNS, TS_TAG_PATTERNS,
};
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

/// The reviewer's samples: syntax the first samples did not reach (s1), doc runs around anonymous tokens, decorators
/// and extras (s2), ERROR/MISSING nodes (s3), several patterns ending on one node and nested roots (s4), TSX (s5),
/// JS read as TSX (s6). Each group is one file, and each line of it a file of its own too.
const REVIEW: &[(&str, &[&str], &[&str])] = &[
    ("s1", &["ts", "tsx"], &[
        "class A { /** d */ accessor x = () => 1; static accessor y = new B(); /** m */ m() {} }",
        "using r = new Res(); await using q = open();",
        "import data from './d.json' with { type: 'json' };",
        "export * from './e.json' with { type: 'json' };",
        "export type * from './t'; export type * as T from './t'; export type { U } from './u';",
        "import type D, { type E } from './f'; import { type as t2, default as d3 } from './g';",
        "declare const enum CE { A } declare enum DE { B } const enum KE { C }",
        "declare global { interface W { f(): void } var g1: () => void; }",
        "type TL = `a${B}c`; let v: `x${string}` = f`y`; const s = x satisfies Y; const c = [1] as const;",
        "function g<T = Foo, U extends Bar = Baz>(a: T): asserts a is U {}",
        "class P { constructor(@Inject(TOK) private a: Svc, @Opt() b?: Other) {} }",
    ]),
    ("s2", &["ts", "tsx"], &[
        "/** a */ export /** b */ function f() {}",
        "/** c */ export default /** d */ class C {}",
        "x = /** e */ function g() {};  y = /* f */ /* g */ class K {};",
        "const o = { /** h */ m() {}, /** i */ get p() { return 1 }, /* j */ async *q() {} };",
        "class Z { /** k */ @dec /** l */ m() {} /** n */ static { } /** o */ p() {} /** q */ r = 1; /** s */ t() {} ; /** u */ ; v() {} }",
        "/** w */ <!-- html -->\nfunction h() {}",
        "/** x */ ;;; function i() {}",
        "/** y */ label: function j() {}",
        "for (/** z */ const fn = () => 1;;) {}",
        "/** aa */ const a1 = () => 1, a2 = 2, a3 = function () {};",
        "/** ac */ let { c1 } = o, c2 = () => 2;",
    ]),
    ("s3", &["ts", "tsx"], &[
        "class A { /** a */ m( { } /** b */ /** c */ k() {}",
        "/** d */ function ( {}",
        "/** e */ const = function () {};",
        "x = ; /** f */ class {}",
        "new ; new Foo( ; foo.bar( ; a.b.c`",
        "/** g */ function* () {} /** h */ class extends B {}",
        "import { a as } from 'x'; import from 'y'; export { b as } from 'z'; export * as from 'w';",
        "const { p: } = require('q'); const = require('r'); require('s'",
        "interface I extends { } class Q implements , R<> {}",
        "}}}} /** a */ function f() {}",
    ]),
    ("s4", &["ts", "tsx"], &[
        "export const a = new A(), b = B(), c = () => new C(), d = function e() { return e2 = E(); };",
        "x = y = Z();  x = new (class W {})();  p.q = r = () => s = T();",
        "export default q1 = new Q(); export default q2 = q3 = F();",
        "const n1 = require('a')(), n2 = require('b').c, n3 = new (require('d'))();",
        "const r1 = require, r2 = require('e', 'f'), { g, h: i, j = 1, ...k } = require('l');",
        r"var { m } = require('n'); let o1 = require('oA\n'), { p1 } = require('p\x41q');",
        "foo(require('q')); (require('r')); await require('s'); require('t').u(); require?.('v');",
    ]),
    ("s5", &["tsx"], &[
        "const A = <T,>(p: P<T>) => <B<T> {...p}><C.D/><e:f/><G h={<I/>} j={() => <K/>}/>{/* c */}<L></L></B>;",
        "/** doc */ const M = () => <></>;  /** d2 */ function N() { return <N2 /> }",
        "export default class extends React.Component { /** r */ render() { return <O/>; } }",
        "<P",
    ]),
    ("s6", &["js.tsx"], &[
        "/** @flow */ var x = <T>(y: T) => y;",
        "module.exports = { /** a */ f: function () {}, g() {}, h: () => 1 };",
        "exports.k = function k() {}; /** p */ A.prototype.m = function () {};",
        "const z = <div>{a < b}</div>;",
    ]),
];

/// Every sample file, as (path, text): SAMPLES, then REVIEW's groups and lines in each of their extensions.
fn all_samples() -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = SAMPLES.iter().map(|(p, s)| (p.to_string(), s.to_string())).collect();
    for (name, exts, lines) in REVIEW {
        for ext in *exts {
            v.push((format!("{name}.{ext}"), lines.join("\n")));
            for (i, l) in lines.iter().enumerate() {
                v.push((format!("{name}-{i}.{ext}"), l.to_string()));
            }
        }
    }
    v
}

#[test]
fn samples() {
    for (path, src) in all_samples() {
        same(&path, &src).unwrap();
    }
}

/// xorshift64*: the mutants are the same on every run.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Seeded random edits of every sample (character deletes, token inserts, swaps of neighbours; ~5,000 edits in all),
/// each mutant read as .ts and as .tsx: broken code is where the cursor's rules (ERROR parents, MISSING nodes, doc
/// runs cut by stray tokens) are hardest to follow.
#[test]
fn mutants() {
    const TOKENS: &[&str] = &[
        "/** x */", "// c\n", "/* y */", ";", "{", "}", "(", ")", "<", ">", "[", "]", ",", "=", "=>", "@d ", "class ", "function ", "const ",
        "import ", "export ", "from ", "require('m')", "'", "\"", "`", "\n", " ", "a", "A", ".", "*", "<B/>", "new ", "extends ", "as ",
    ];
    let samples = all_samples();
    let mut rng = Rng(0x5eed_0f_75_7a95);
    let (mut edits, mut mutants, mut bad) = (0usize, 0usize, Vec::new());
    'all: loop {
        for (path, src) in &samples {
            let mut chars: Vec<char> = src.chars().collect();
            for _ in 0..1 + rng.below(3) {
                match rng.below(3) {
                    0 if !chars.is_empty() => {
                        chars.remove(rng.below(chars.len()));
                    }
                    1 if chars.len() > 1 => {
                        let i = rng.below(chars.len() - 1);
                        chars.swap(i, i + 1);
                    }
                    _ => {
                        let at = rng.below(chars.len() + 1);
                        let t = TOKENS[rng.below(TOKENS.len())];
                        chars.splice(at..at, t.chars());
                    }
                }
                edits += 1;
            }
            let text: String = chars.into_iter().collect();
            let stem = path.split('.').next().unwrap_or("m");
            for ext in ["ts", "tsx"] {
                if let Err(e) = same(&format!("{stem}-m{mutants}.{ext}"), &text) {
                    bad.push(format!("{e}\n  mutant text: {text:?}"));
                }
            }
            mutants += 1;
            if edits >= 5000 {
                break 'all;
            }
        }
    }
    eprintln!("{mutants} mutants ({edits} edits), {} differ", bad.len());
    assert!(bad.is_empty(), "{}", bad.iter().take(3).cloned().collect::<Vec<_>>().join("\n"));
}

/// Big inputs: a long run of commented functions (each doc run looks at the previous sibling: must not be quadratic),
/// a 50k-deep expression, an import with 20k specifiers. The walk (with its parse) must stay within a few seconds even
/// in a debug build; the comparison with the cursor checks the matches.
#[test]
fn stress() {
    let funcs: String = (0..100_000).map(|i| format!("// c\n// d\nfunction f{i}(){{}}\n")).collect();
    let deep = format!("x = {}a;\n", "a+".repeat(50_000));
    let specs = format!("import {{ {} }} from 'm';\n", (0..20_000).map(|i| format!("s{i} as t{i}")).collect::<Vec<_>>().join(", "));
    for (path, src) in [("funcs.ts", &funcs), ("deep.ts", &deep), ("specs.ts", &specs)] {
        let t = std::time::Instant::now();
        let direct = ts_matches(path, src, true).unwrap();
        let took = t.elapsed();
        eprintln!("{path}: {} tags + {} imports matches, direct walk (with the parse) {took:?}", direct.0.len(), direct.1.len());
        assert!(took < std::time::Duration::from_secs(3), "{path}: the direct walk took {took:?}");
        // the cursor keeps states per specifier and steps them all on every node (2,000 specifiers: ~110 s in a debug
        // build): it checks a 300-specifier import
        let small;
        let (path, src) = if path == "specs.ts" {
            small = format!("import {{ {} }} from 'm';\n", (0..300).map(|i| format!("s{i} as t{i}")).collect::<Vec<_>>().join(", "));
            ("specs-300.ts", &small)
        } else {
            (path, src)
        };
        // matches only: extract_for's nesting pass (build_symbols) is quadratic in the definitions either way
        let direct = if path == "specs-300.ts" { ts_matches(path, src, true).unwrap() } else { direct };
        let t = std::time::Instant::now();
        let cursor = ts_matches(path, src, false).unwrap();
        eprintln!("{path}: cursor {:?}", t.elapsed());
        assert!(direct == cursor, "{path}: the walk differs from the cursor");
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

/// The five TypeScript query files' text, pinned: tstags.rs re-implements them pattern by pattern, so an edited
/// pattern (even with the pattern count unchanged) must fail here first.
#[test]
fn query_text() {
    const PINNED: u64 = 0x28c0_edb2_2e99_4eaa;
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("queries/typescript");
    let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a
    for f in ["tags.scm", "tags.upstream-js.scm", "tags.local.scm", "tags.tsx.scm", "imports.scm"] {
        let text = std::fs::read(dir.join(f)).unwrap();
        for b in f.bytes().chain([0]).chain(text).chain([0]) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    assert_eq!(
        h, PINNED,
        "queries/typescript/*.scm changed (hash {h:#018x}): src/tstags.rs reads these patterns by hand. Re-check every \
         pattern there against the new text (and tests/tstags.rs's samples), then pin the new hash here"
    );
}

/// OKCODE_TS_WALK: `cursor` reads with the query cursor; `verify` runs both and, on a difference, counts it, reports it
/// and uses the cursor's result (seen here by sabotaging the walk).
#[test]
fn walk_modes() {
    let (path, src) = SAMPLES[0];
    let direct = format!("{:?}", extract_for("typescript", path, src));
    let cursor = format!("{:?}", extract_for_by_queries("typescript", path, src));
    for mode in [TsWalk::Cursor, TsWalk::Verify] {
        set_ts_walk(Some(mode), false);
        let before = ts_walk_mismatches();
        assert_eq!(format!("{:?}", extract_for("typescript", path, src)), cursor, "{mode:?}");
        assert_eq!(ts_walk_mismatches(), before, "{mode:?}: no difference to report");
    }
    set_ts_walk(Some(TsWalk::Verify), true);
    let before = ts_walk_mismatches();
    assert_eq!(format!("{:?}", extract_for("typescript", path, src)), cursor, "verify falls back to the cursor");
    assert!(ts_walk_mismatches() > before, "verify reports the difference");
    set_ts_walk(Some(TsWalk::Direct), true);
    assert_eq!(format!("{:?}", extract_for("typescript", path, src)), direct, "the sabotage acts only in verify");
    set_ts_walk(None, false);
    assert_eq!(format!("{:?}", extract_for("typescript", path, src)), direct);
    // the variable itself, read once per process: in a child process each
    for (value, want) in [("cursor", "Cursor"), ("verify", "Verify"), ("", "Direct")] {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "walk_mode_of_env", "--include-ignored", "--nocapture"])
            .env("OKCODE_TS_WALK", value)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        assert!(text.contains(&format!("ts_walk={want}")), "OKCODE_TS_WALK={value}: {text}");
    }
}

/// walk_modes' child: prints the mode the environment selects.
#[test]
#[ignore]
fn walk_mode_of_env() {
    println!("ts_walk={:?}", ts_walk());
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

fn compare_files(dirs: &[std::path::PathBuf]) -> (usize, Vec<String>) {
    let mut files = Vec::new();
    for d in dirs {
        walk(d, &mut files);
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
    (n, bad)
}

/// The repository's own JavaScript (read as TSX), in every `cargo test`.
#[test]
fn repo_corpus() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dirs: Vec<_> = ["lib", "test", "bin", "scripts"].iter().map(|d| root.join(d)).filter(|d| d.is_dir()).collect();
    let (n, bad) = compare_files(&dirs);
    eprintln!("{n} repository files compared, {} differ", bad.len());
    assert!(bad.is_empty(), "{}", bad.iter().take(5).cloned().collect::<Vec<_>>().join("\n"));
}

#[test]
#[ignore]
fn corpus() {
    let Ok(dir) = std::env::var("OKCODE_TS_CORPUS") else { return };
    let dirs: Vec<_> = dir.split(':').map(std::path::PathBuf::from).collect();
    let (n, bad) = compare_files(&dirs);
    eprintln!("{n} files compared, {} differ", bad.len());
    assert!(bad.is_empty(), "{}", bad.iter().take(5).cloned().collect::<Vec<_>>().join("\n"));
}
