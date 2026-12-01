//! Signature cleanup for the compact answers: the declaring keyword goes (`def`, `function`, `func`, `fn`), so
//! do `export` / `default` / `pub` / `public`, and the qualified name takes the bare name's place —
//! `def salted_hmac(key, value)` → `fn salted_hmac(key, value)`, a method `public function create_item($r)` →
//! `fn WP_REST_Autosaves_Controller.create_item($r)`. Other modifiers stay (`private static fn …`); in the
//! C family the return type stays in front (`static int Calc.add(int a)`).
//!
//! Never a guess: when the bare name is not where the language puts it, the answer is the kind, the qualified
//! name and the raw signature as stored. The qualified name is printed as given, never rewritten.

/// The language family of a file, by extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lang {
    Python,
    Php,
    Js,
    Rust,
    Go,
    /// Java, C#, C, C++: the return type before the name, no declaring keyword
    CFamily,
    Other,
}

fn lang_of(file: &str) -> Lang {
    let ext = file.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "py" | "pyi" => Lang::Python,
        "php" | "phtml" | "inc" => Lang::Php,
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Lang::Js,
        "rs" => Lang::Rust,
        "go" => Lang::Go,
        "java" | "cs" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Lang::CFamily,
        _ => Lang::Other,
    }
}

const KEYWORDS: &[&str] = &["def", "function", "func", "fn"];
const DROPPED: &[&str] = &["export", "default", "public", "pub"];
const TYPE_KINDS: &[&str] = &["class", "interface", "struct", "enum", "trait", "type", "record", "module", "namespace", "protocol", "union"];

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The byte position of `name` as a whole word in `s`, the first one at or after `from`.
fn word_at(s: &str, name: &str, from: usize) -> Option<usize> {
    let mut i = from;
    while let Some(off) = s.get(i..)?.find(name) {
        let p = i + off;
        let before = s[..p].chars().next_back();
        let after = s[p + name.len()..].chars().next();
        if !before.is_some_and(is_ident) && !after.is_some_and(is_ident) {
            return Some(p);
        }
        i = p + name.len();
    }
    None
}

/// Where the parameter list that starts at `open` (a `(`) ends (the byte after its `)`).
fn close_paren(s: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in s[open..].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// What follows the name: generics, the parameters and a return type; a Python `:` and what follows it, a
/// trailing `{` or `;` go.
fn tail(rest: &str, lang: Lang) -> String {
    let mut r = rest.trim_end().to_string();
    if lang == Lang::Python {
        if let Some(open) = r.find('(') {
            if let Some(end) = close_paren(&r, open) {
                let after = &r[end..];
                // `) -> ret: # comment` keeps `-> ret`
                let ret = after.trim_start().strip_prefix("->").map(|t| t.split(':').next().unwrap_or("").trim());
                r = match ret {
                    Some(t) if !t.is_empty() => format!("{} -> {t}", &r[..end]),
                    _ => r[..end].to_string(),
                };
            }
        } else if let Some(p) = r.find(':') {
            r.truncate(p);
        }
    }
    let r = r.trim_end();
    let r = r.strip_suffix('{').unwrap_or(r).trim_end();
    let r = r.strip_suffix(';').unwrap_or(r).trim_end();
    r.to_string()
}

/// The compact form of one definition: `fn path(params)`, `class Path(Base)`, the raw signature for others.
/// `qualified` = the definition's path (`Class.method`), printed as given.
pub fn clean(kind: &str, name: &str, qualified: &str, signature: &str, file: &str) -> String {
    let fallback = || if signature.is_empty() { format!("{kind} {qualified}") } else { format!("{kind} {qualified}  {signature}") };
    let sig = signature.trim();
    if sig.is_empty() || name.is_empty() {
        return fallback();
    }
    let lang = lang_of(file);
    let is_fn = matches!(kind, "function" | "method" | "constructor" | "getter" | "setter");
    let is_type = TYPE_KINDS.contains(&kind);
    if !is_fn && !is_type {
        // a constant, a variable, a property: the declaration as written
        return sig.to_string();
    }
    let Some(at) = word_at(sig, name, 0) else { return fallback() };
    let (prefix, rest) = (&sig[..at], &sig[at + name.len()..]);
    let words: Vec<&str> = prefix.split_whitespace().collect();
    let keyword = words.iter().any(|w| KEYWORDS.contains(w) || TYPE_KINDS.contains(w));
    let rest_t = rest.trim_start();
    if is_fn {
        // the name is followed by its parameters (or generics, then parameters)
        let ok = rest_t.starts_with('(') || (rest_t.starts_with('<') || rest_t.starts_with('[')) && rest_t.contains('(');
        if !ok {
            return fallback();
        }
        if lang == Lang::Go && words.first() == Some(&"func") {
            // `func (r *T) M(x int) error`: the receiver is in the qualified name
            return format!("fn {qualified}{}", tail(rest, lang));
        }
        if !keyword {
            if lang == Lang::CFamily {
                let kept: Vec<&str> = words.iter().copied().filter(|w| !DROPPED.contains(w)).collect();
                let pre = if kept.is_empty() { String::new() } else { format!("{} ", kept.join(" ")) };
                return format!("{pre}{qualified}{}", tail(rest, lang));
            }
            // a method without a keyword (JS/TS, Python lambdas aside): modifiers only, else not ours to read
            if words.iter().any(|w| !w.chars().all(|c| c.is_ascii_lowercase())) {
                return fallback();
            }
        }
    } else if !keyword {
        return fallback();
    }
    let mods: Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| !KEYWORDS.contains(w) && !DROPPED.contains(w) && !w.starts_with("pub(") && *w != "&" && *w != "*")
        .collect();
    let mods = if mods.is_empty() { String::new() } else { format!("{} ", mods.join(" ")) };
    if is_fn {
        format!("{mods}fn {qualified}{}", tail(rest, lang))
    } else {
        format!("{mods}{qualified}{}", tail(rest, lang))
    }
}

/// `clean` without the qualified name: an outline row, where a member sits under its parent (the bare name),
/// and functions need no `fn` (their parameters say it).
pub fn clean_member(kind: &str, name: &str, signature: &str, file: &str) -> String {
    let c = clean(kind, name, name, signature, file);
    match c.find("fn ") {
        Some(p) if p == 0 || c[..p].ends_with(' ') => format!("{}{}", &c[..p], &c[p + 3..]),
        _ => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python() {
        assert_eq!(clean("function", "salted_hmac", "salted_hmac", "def salted_hmac(key_salt, value, secret=None, *, algorithm=None)", "a/crypto.py"), "fn salted_hmac(key_salt, value, secret=None, *, algorithm=None)");
        assert_eq!(
            clean("function", "_make", "Gen._make", "def _make(self, user, timestamp, secret): # timestamp is number of seconds", "t.py"),
            "fn Gen._make(self, user, timestamp, secret)"
        );
        assert_eq!(clean("method", "go", "K.go", "async def go(self, x: int = 1) -> dict[str, int]:", "k.py"), "async fn K.go(self, x: int = 1) -> dict[str, int]");
        assert_eq!(clean("class", "Signer", "Signer", "class Signer(Base, metaclass=M)", "s.py"), "class Signer(Base, metaclass=M)");
        assert_eq!(clean("class", "Inner", "Outer.Inner", "class Inner:", "s.py"), "class Outer.Inner");
        assert_eq!(clean("constant", "X", "X", "X = \"abc\"", "s.py"), "X = \"abc\"");
    }

    #[test]
    fn php() {
        assert_eq!(clean("function", "wp_set_post_lock", "wp_set_post_lock", "function wp_set_post_lock($post)", "post.php"), "fn wp_set_post_lock($post)");
        assert_eq!(clean("method", "create_item", "C.create_item", "public function create_item($request)", "c.php"), "fn C.create_item($request)");
        assert_eq!(clean("method", "get", "C.get", "private static function &get(array $a): ?array", "c.php"), "private static fn C.get(array $a): ?array");
        assert_eq!(clean("class", "WP_Query", "WP_Query", "final class WP_Query extends Base {", "q.php"), "final class WP_Query extends Base");
    }

    #[test]
    fn js_ts() {
        assert_eq!(clean("function", "add", "add", "export async function add(a: number, b = 2): Promise<number>", "m.ts"), "async fn add(a: number, b = 2): Promise<number>");
        assert_eq!(clean("function", "id", "id", "function id<T>(x: T): T {", "m.ts"), "fn id<T>(x: T): T");
        assert_eq!(clean("method", "save", "Repo.save", "save(x)", "r.js"), "fn Repo.save(x)");
        assert_eq!(clean("method", "save", "Repo.save", "private static async save(x: T): void", "r.ts"), "private static async fn Repo.save(x: T): void");
        assert_eq!(clean("class", "Repo", "Repo", "export default class Repo extends Base<T>", "r.ts"), "class Repo extends Base<T>");
        assert_eq!(clean("interface", "Opts", "Opts", "export interface Opts", "r.ts"), "interface Opts");
    }

    #[test]
    fn rust_go() {
        assert_eq!(clean("function", "run", "run", "pub(crate) async fn run<T: Send>(x: T) -> Result<()>", "a.rs"), "async fn run<T: Send>(x: T) -> Result<()>");
        assert_eq!(clean("method", "new", "Store.new", "pub fn new(path: &str) -> Self {", "a.rs"), "fn Store.new(path: &str) -> Self");
        assert_eq!(clean("struct", "Store", "Store", "pub struct Store<'a>", "a.rs"), "struct Store<'a>");
        assert_eq!(clean("method", "Get", "T.Get", "func (r *T) Get(k string) (string, error)", "a.go"), "fn T.Get(k string) (string, error)");
        assert_eq!(clean("function", "Run", "Run", "func Run(x int) error {", "a.go"), "fn Run(x int) error");
    }

    #[test]
    fn c_family() {
        assert_eq!(clean("method", "add", "Calc.add", "public static int add(int a, int b)", "Calc.java"), "static int Calc.add(int a, int b)");
        assert_eq!(clean("function", "add", "add", "static int add(int a, int b)", "a.c"), "static int add(int a, int b)");
        assert_eq!(clean("class", "Calc", "Calc", "public final class Calc implements Op", "Calc.java"), "final class Calc implements Op");
    }

    #[test]
    fn falls_back_to_the_raw_signature() {
        // the name is not where the language puts it: kind, qualified name, raw signature
        assert_eq!(clean("function", "f", "m.f", "const g = (a) => a", "m.js"), "function m.f  const g = (a) => a");
        assert_eq!(clean("function", "f", "f", "", "m.js"), "function f");
        assert_eq!(clean("method", "get", "A.get", "get = () => 1", "a.ts"), "method A.get  get = () => 1");
        assert_eq!(clean("method", "x", "Q.x", "Weird x(", "a.ts"), "method Q.x  Weird x(");
        // the qualified name is printed as given, whatever it holds
        assert_eq!(clean("function", "f", "a.b$c.f", "def f(x)", "m.py"), "fn a.b$c.f(x)");
    }

    #[test]
    fn members() {
        assert_eq!(clean_member("method", "sign", "def sign(self, value)", "s.py"), "sign(self, value)");
        assert_eq!(clean_member("method", "save", "private static function save()", "s.php"), "private static save()");
        assert_eq!(clean_member("class", "Signer", "class Signer(Base)", "s.py"), "class Signer(Base)");
    }
}
