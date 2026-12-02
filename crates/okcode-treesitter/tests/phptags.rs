//! PHP's direct pass (src/phptags.rs) gives exactly what the query cursors give: the same symbols, imports and
//! references, in the same order. `OKCODE_PHP_CORPUS=<dir>[:<dir>…] cargo test --release -p okcode-treesitter
//! --test phptags -- --ignored` compares every .php file under the directories too.
use okcode_treesitter::{extract_for, extract_for_by_queries};
use std::path::Path;

fn same(path: &str, src: &str) -> Result<(), String> {
    let (a, b) = (extract_for("php", path, src), extract_for_by_queries("php", path, src));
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
        // namespaces, imports (plain, aliased, bare, leading backslash, grouped, grouped qualified, function/const)
        "<?php\nnamespace App\\Http;\nuse App\\Other\\Thing;\nuse App\\Other\\Thing as T, Foo\\Bar;\nuse ArrayAccess;\nuse ArrayAccess as AA;\n\
         use \\Lead\\Slash;\nuse App\\Services\\{Mailer, Logger as Log, Models\\User};\nuse function App\\f, App\\g as h;\nuse const App\\C;\n\
         use function App\\{a, b as c};\n",
        // classes, interfaces, traits, enums, extends/implements (bare, qualified, several), methods, properties, constants
        "<?php\nnamespace N { \ninterface I extends A, \\B\\C, D\\E { const X = 1, Y = X; function m(); }\n\
         abstract class K extends \\P\\Q implements I, J\\L, \\M { use T; public $a, $b = 2; private static ?int $c; const Z = 3;\n\
         public function __construct(private int $p = 1) { parent::__construct(); $this->m(); static::s(); self::t(); }\n\
         function m() { return new K(); } }\n\
         final class F extends Base {} trait T { function t() {} } enum E: string implements I { case A = 'a'; const B = self::A; function e() {} }\n\
         $o = new class(1) extends K implements I { function z() {} };\n}\n",
        // calls: plain, qualified, dynamic, variable function, nested, chained, define (plain, escaped, named arg, not first)
        "<?php\nhelper(1); \\a\\b\\f(2); a\\g(3); $fn(4); $$v(5); ($x)(6); f(g(h()));\n$o->m()->n()?->p(); K::s(); new $cls; new \\A\\B(); new B\\C;\n\
         define('FOO', 1); define(\"BAR\", 2); define('A\\'B', 3); define(name: 'NAMED', value: 4); define($x, 'NOT'); x\\define('NO', 1); DEFINE('UP', 1);\n\
         $f = strlen(...); $g = $o->m(...);\nfunction top() { function inner() {} return array_map('top', [1]); }\n",
        // syntax errors: recovered trees
        "<?php\nclass A extends {\n  function f( { new }\nuse ;\nuse A\\{;\ninterface I extends\ndefine(\n",
        "<?php\nfunction (",
        "",
        "<?php\n",
        "<html><?php echo 'x'; ?></html><?= f() ?>\n",
        "<?php\n// comments\nclass /* c */ A /* d */ implements /* e */ I /* f */ { const /* g */ X = 1; }\nuse /* u */ A\\B /* v */ as /* w */ C;\n",
        "<?php\n$s = 'é'; class Ü extends Ö { function ñ() { return ñ(); } } define('Ç', 1);\n",
    ];
    for (i, s) in srcs.iter().enumerate() {
        same(&format!("s{i}.php"), s).unwrap();
    }
}

/// A truncated file whose recovered tree has a `qualified_name` directly under the root (no class above the clause
/// it seems to sit in) once panicked in the `extends` pattern.
#[test]
fn truncated_qualified_name_at_root() {
    let src = "<?php\nclass Item implements RegistryAware\n{\npublic function __destruct()\n{\n* See {@see \\SimplePie\\SimplePie::get_feed_tags()} for a description of the return value";
    same("t.php", src).unwrap();
    for cut in 0..=src.len() {
        if src.is_char_boundary(cut) {
            same("t.php", &src[..cut]).unwrap();
        }
    }
}

fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&p, out),
            Ok(t) if t.is_file() && p.extension().is_some_and(|x| x == "php" || x == "phtml") => out.push(p),
            _ => {}
        }
    }
}

#[test]
#[ignore]
fn corpus() {
    let Ok(dir) = std::env::var("OKCODE_PHP_CORPUS") else { return };
    let mut files = Vec::new();
    for d in dir.split(':') {
        walk(Path::new(d), &mut files);
    }
    let (mut n, mut bad) = (0, Vec::new());
    for f in &files {
        let Ok(bytes) = std::fs::read(f) else { continue };
        let src = String::from_utf8_lossy(&bytes);
        n += 1;
        if let Err(e) = same(&f.display().to_string(), &src) {
            bad.push(e);
        }
    }
    eprintln!("{n} files compared, {} differ", bad.len());
    assert!(bad.is_empty(), "{}", bad.iter().take(5).cloned().collect::<Vec<_>>().join("\n"));
}
