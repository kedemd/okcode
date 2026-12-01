//! Python's direct pass (src/pytags.rs) gives exactly what the query cursors give: the same symbols, imports and
//! references, in the same order. `OKCODE_PY_CORPUS=<dir> cargo test -p okcode-treesitter --test pytags -- --ignored`
//! compares every .py file under a directory too.
use okcode_treesitter::{extract_for, extract_for_by_queries};
use std::path::Path;

fn same(path: &str, src: &str) -> Result<(), String> {
    let (a, b) = (extract_for("python", path, src), extract_for_by_queries("python", path, src));
    let (a, b) = (format!("{a:?}"), format!("{b:?}"));
    if a == b {
        Ok(())
    } else {
        let at = a.bytes().zip(b.bytes()).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
        let from = at.saturating_sub(200);
        Err(format!("{path}: differs at {at}\n  direct:  …{}\n  queries: …{}", &a[from..(at + 200).min(a.len())], &b[from..(at + 200).min(b.len())]))
    }
}

#[test]
fn samples() {
    let srcs = [
        "import os\nclass C:\n    def m(self):\n        self.n()\n        x = Foo()\n        x.bar()\n        os.path.join('a')\n        force_str(1)\n",
        // module constants, docs (first statement only, a comment first, a tuple of strings), chained and typed
        // assignments, bind vs call order, receivers, extends (plain, dotted, keyword, call)
        "\"\"\"Mod doc.\"\"\"\nX = 1\nY: int = 2\nZ: str\na = b = Foo()\nq = mod.Make()\nr = make()\n\
         class A(B, mod.Mixin, metaclass=M):\n    \"\"\"A doc.\"\"\"\n    k = 1\n    def f(self, x=g()):\n        # lead\n        \"not a doc?\"\n        return self.f(x).g(h(1))\n\
         class D(a.b.C, f(), *rest):\n    'one', 'two'\n    def __init__(self):\n        y = Bar(z=Baz())\n        y.run(); self.x.y()\n\
         @dec\ndef top():\n    '''Top.'''\n    def inner():\n        \"in\"\n    lambda: call()\n    print('x')\n",
        // imports: plain, dotted, aliased, several, relative, parenthesised, wildcard, nested in functions
        "import a\nimport a.b.c as d, e\nfrom . import x\nfrom ..p.q import (r, s as t,)\nfrom m import *\nfrom .z import w as v, u\n\
         def f():\n    import late\n    from k import j\n    return j(late)\n",
        // syntax errors: recovered trees, a missing name, an incomplete import
        "class A(:\n    def f(self\n        return g(\nfrom x import\nimport\nx = Foo(\n",
        "def f(:\n    '''d'''\n    a.b(\n",
        "",
        "# only a comment\n",
        "s = 'é' * 3\nclass Ü(Ö):\n    'dóc'\n    def ñ(self): return ñ()\n",
    ];
    for (i, s) in srcs.iter().enumerate() {
        same(&format!("s{i}.py"), s).unwrap();
    }
}

fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&p, out),
            Ok(t) if t.is_file() && p.extension().is_some_and(|x| x == "py") => out.push(p),
            _ => {}
        }
    }
}

#[test]
#[ignore]
fn corpus() {
    let Ok(dir) = std::env::var("OKCODE_PY_CORPUS") else { return };
    let mut files = Vec::new();
    for d in dir.split(':') {
        walk(Path::new(d), &mut files);
    }
    let (mut n, mut bad) = (0, Vec::new());
    for f in &files {
        let Ok(bytes) = std::fs::read(f) else { continue };
        let Ok(src) = String::from_utf8(bytes) else { continue };
        n += 1;
        if let Err(e) = same(&f.display().to_string(), &src) {
            bad.push(e);
        }
    }
    eprintln!("{n} files compared, {} differ", bad.len());
    assert!(bad.is_empty(), "{}", bad.iter().take(5).cloned().collect::<Vec<_>>().join("\n"));
}
