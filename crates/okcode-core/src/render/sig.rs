//! Signature cleanup for the compact answers: the declaring keyword goes (`def`, `function`, `func`, `fn`), so
//! do `export` / `pub` / `public` (and `default` in JS/TS), leading attributes and annotations, and the
//! qualified name takes the bare name's place — `def salted_hmac(key, value)` → `fn salted_hmac(key, value)`,
//! a method `public function create_item($r)` → `fn WP_REST_Autosaves_Controller.create_item($r)`. Other
//! modifiers stay (`private static fn …`, `pub(crate) fn …`); in the C family the return type stays in front
//! (`static int Calc.add(int a)`).
//!
//! Never a guess: when the bare name is not where the language puts it (a function's name directly before its
//! parameters, a type's name after its keyword), the answer is the kind, the qualified name and the raw
//! signature as stored. The qualified name is printed as given, never rewritten.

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

const KEYWORDS: &[&str] = &["def", "function", "function*", "func", "fn"];
const TYPE_KINDS: &[&str] = &["class", "interface", "struct", "enum", "trait", "type", "record", "module", "namespace", "protocol", "union"];
/// The words that declare a type (or a module): the kinds, and `mod` (Rust), `package` (Java).
const TYPE_WORDS: &[&str] = &["class", "interface", "struct", "enum", "trait", "type", "record", "module", "namespace", "protocol", "union", "mod", "package"];

/// Words the compact form leaves out: visibility that is the default, and JS/TS export forms.
fn dropped(w: &str, lang: Lang) -> bool {
    matches!(w, "export" | "public" | "pub") || (w == "default" && lang == Lang::Js)
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The end (byte after) of the bracket group opening at `open` (`(`, `[`, `{` or `<`), skipping string literals;
/// None when it does not close.
fn close_group(s: &str, open: usize) -> Option<usize> {
    close_group_in(s, open, false)
}

/// `close_group` where a `'` opens a string only as a char literal (`'a'`, `'\n'`): Rust, where `'a` is a lifetime.
fn close_group_in(s: &str, open: usize, rust: bool) -> Option<usize> {
    let b = s.as_bytes();
    let (o, c) = match b[open] {
        b'(' => (b'(', b')'),
        b'[' => (b'[', b']'),
        b'{' => (b'{', b'}'),
        b'<' => (b'<', b'>'),
        _ => return None,
    };
    let mut depth = 0i32;
    let mut i = open;
    while i < b.len() {
        let ch = b[i];
        let lifetime = rust && ch == b'\'' && !(b.get(i + 2) == Some(&b'\'') || (b.get(i + 1) == Some(&b'\\') && b[i + 2..].iter().take(8).any(|c| *c == b'\'')));
        if (ch == b'"' || ch == b'\'' || ch == b'`') && !lifetime {
            // a string literal: to its unescaped end
            let q = ch;
            i += 1;
            while i < b.len() && b[i] != q {
                if b[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
        } else if ch == o || (o != b'<' && matches!(ch, b'(' | b'[' | b'{')) {
            depth += 1;
        } else if ch == c || (o != b'<' && matches!(ch, b')' | b']' | b'}')) {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

/// The first `:` outside brackets and strings (Python's end of a header).
fn top_colon(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'(' | b'[' | b'{' => i = close_group(s, i)?.saturating_sub(1),
            b':' => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Leading attributes and annotations (`#[Route(...)]`, `@Named("x")`, `@Override`) go.
fn strip_attributes(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if s.starts_with("#[") {
            match close_group(s, 1) {
                Some(e) => s = &s[e..],
                None => return s,
            }
        } else if let Some(r) = s.strip_prefix('@') {
            let n = r.find(|c: char| !(is_ident(c) || c == '.')).unwrap_or(r.len());
            if n == 0 {
                return s;
            }
            let r = &r[n..];
            s = if r.starts_with('(') { close_group(r, 0).map_or(r, |e| &r[e..]) } else { r };
        } else {
            return s;
        }
    }
}

/// Where `name` stands as a function's name: a whole word directly followed by its parameters, or by generics
/// whose closing bracket is directly followed by them. The first such occurrence.
fn fn_name_at(s: &str, name: &str, rust: bool) -> Option<usize> {
    let mut i = 0;
    while let Some(off) = s.get(i..)?.find(name) {
        let p = i + off;
        i = p + name.len();
        let before = s[..p].chars().next_back();
        if before.is_some_and(is_ident) || s[i..].chars().next().is_some_and(is_ident) {
            continue;
        }
        let rest = &s[i..];
        let t = rest.trim_start();
        // a TS optional member: `add?(key: string)`
        let (t, q) = match t.strip_prefix('?') {
            Some(r) => (r, 1),
            None => (t, 0),
        };
        let at = i + (rest.len() - t.len() - q) + q;
        if t.starts_with('(') {
            return Some(p);
        }
        if t.starts_with('<') || t.starts_with('[') {
            if let Some(e) = close_group_in(s, at, rust) {
                if s[e..].starts_with('(') {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Where `name` stands as a type's name: right after its keyword.
fn type_name_at(s: &str, name: &str) -> Option<usize> {
    let mut i = 0;
    while let Some(off) = s.get(i..)?.find(name) {
        let p = i + off;
        i = p + name.len();
        if s[..p].chars().next_back().is_some_and(is_ident) || s[i..].chars().next().is_some_and(is_ident) {
            continue;
        }
        if s[..p].split_whitespace().next_back().is_some_and(|w| TYPE_WORDS.contains(&w)) {
            return Some(p);
        }
    }
    None
}

/// The prefix's words; a `pub(…)` visibility stays one word.
fn words(prefix: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in prefix.split_whitespace() {
        match out.last_mut() {
            Some(last) if last.starts_with("pub(") && !last.contains(')') => {
                last.push(' ');
                last.push_str(w);
            }
            _ => out.push(w.to_string()),
        }
    }
    out
}

/// What follows the name: generics, the parameters and a return type; a Python `:` and what follows it, a
/// trailing `{` or `;` go.
fn tail(rest: &str, lang: Lang) -> String {
    let r = rest.trim_end();
    let r = if lang == Lang::Python {
        let lead = r.len() - r.trim_start_matches('[').len();
        // PEP 695 generics before the parameters: `def f[T](x)`
        let start = if lead > 0 { close_group(r, 0).unwrap_or(0) } else { 0 };
        match r[start..].find('(').map(|o| start + o) {
            Some(open) if r[start..open].trim().is_empty() => match close_group(r, open) {
                Some(end) => {
                    let after = r[end..].trim_start();
                    match after.strip_prefix("->") {
                        Some(ret) => {
                            let ret = ret.trim_start();
                            let ret = &ret[..top_colon(ret).unwrap_or(ret.len())];
                            format!("{} -> {}", &r[..end], ret.trim_end())
                        }
                        None => r[..end].to_string(),
                    }
                }
                // cut short (a stored signature ends at 300 characters): as stored
                None => r.to_string(),
            },
            _ => r[..top_colon(r).unwrap_or(r.len())].to_string(),
        }
    } else {
        r.to_string()
    };
    let r = r.trim_end();
    let r = r.strip_suffix('{').unwrap_or(r).trim_end();
    let r = r.strip_suffix(';').unwrap_or(r).trim_end();
    r.to_string()
}

/// A JS/TS arrow function bound to the name — `[export] const name = [async] [<T>](params)[: ret] => body`,
/// `name: (params) =>`, `name = x =>` — as `[async] fn name<T>(params): ret` (the body goes). None when the text is
/// not exactly that shape (a typed binding `const f: T = …` included): the caller then reads it as usual.
fn arrow(sig: &str, name: &str, qualified: &str, member: bool) -> Option<String> {
    let mut i = 0;
    let p = loop {
        let off = sig.get(i..)?.find(name)?;
        let p = i + off;
        i = p + name.len();
        if !sig[..p].chars().next_back().is_some_and(is_ident) && !sig[i..].chars().next().is_some_and(is_ident) {
            break p;
        }
    };
    let prefix = words(&sig[..p]);
    if !prefix.iter().all(|w| matches!(w.as_str(), "export" | "default" | "const" | "let" | "var" | "static" | "readonly" | "public" | "private" | "protected")) {
        return None;
    }
    let after = sig[p + name.len()..].trim_start();
    // `name = …`, a typed binding `name: Type = …` (the type is kept), or an object member `name: …`
    let mut ty = "";
    let after = if let Some(a) = after.strip_prefix('=').filter(|a| !a.starts_with('=') && !a.starts_with('>')) {
        a
    } else {
        let t = after.strip_prefix(':')?;
        match lone_eq(t) {
            Some(eq) => {
                ty = t[..eq].trim();
                if ty.is_empty() {
                    return None;
                }
                &t[eq + 1..]
            }
            None => t,
        }
    }
    .trim_start();
    let (is_async, after) = match after.strip_prefix("async") {
        Some(a) if a.starts_with(|c: char| c.is_whitespace() || c == '(' || c == '<') => (true, a.trim_start()),
        _ => (false, after),
    };
    let (generics, after) = if after.starts_with('<') {
        let e = close_group(after, 0)?;
        (&after[..e], after[e..].trim_start())
    } else {
        ("", after)
    };
    let (params, after) = if after.starts_with('(') {
        let e = close_group(after, 0)?;
        (after[..e].to_string(), &after[e..])
    } else {
        // one bare parameter: `x => …`
        let n = after.find(|c: char| !is_ident(c)).unwrap_or(after.len());
        if n == 0 || !generics.is_empty() {
            return None;
        }
        (format!("({})", &after[..n]), &after[n..])
    };
    let at = after.find("=>")?;
    let between = after[..at].trim();
    let ret = match between.strip_prefix(':') {
        Some(r) if !r.trim().is_empty() => format!(": {}", r.trim()),
        None if between.is_empty() => String::new(),
        _ => return None,
    };
    let mods = prefix.iter().filter(|w| matches!(w.as_str(), "static" | "readonly" | "private" | "protected")).map(|w| format!("{w} ")).collect::<String>();
    let ty = if ty.is_empty() { String::new() } else { format!(": {ty} ") };
    Some(format!("{mods}{}{}{qualified}{ty}{generics}{params}{ret}", if is_async { "async " } else { "" }, if member { "" } else { "fn " }))
}

/// The first `=` outside brackets and strings that is an assignment (not `=>`, `==`, `<=`, `>=`, `!=`): where a
/// typed binding's value starts. Generics count as brackets (`Record<K, (a: A) => B>`).
fn lone_eq(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' | b'`' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'>' if i > 0 && b[i - 1] != b'=' => depth -= 1,
            b'=' if depth == 0 => {
                let next = b.get(i + 1).copied();
                let prev = if i > 0 { b[i - 1] } else { b' ' };
                if next != Some(b'>') && next != Some(b'=') && !matches!(prev, b'=' | b'!' | b'<' | b'>') {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The compact form of one definition: `fn path(params)`, `class Path(Base)`, the raw signature for others.
/// `qualified` = the definition's path (`Class.method`), printed as given.
pub fn clean(kind: &str, name: &str, qualified: &str, signature: &str, file: &str) -> String {
    clean_as(kind, name, qualified, signature, file, false)
}

/// An outline row, where a member sits under its parent: the bare name, and no `fn` (the parameters say it).
pub fn clean_member(kind: &str, name: &str, signature: &str, file: &str) -> String {
    clean_as(kind, name, name, signature, file, true)
}

fn clean_as(kind: &str, name: &str, qualified: &str, signature: &str, file: &str, member: bool) -> String {
    let raw = signature.trim();
    let fallback = || if raw.is_empty() { format!("{kind} {qualified}") } else { format!("{kind} {qualified}  {raw}") };
    if raw.is_empty() || name.is_empty() {
        return fallback();
    }
    let lang = lang_of(file);
    let is_fn = matches!(kind, "function" | "method" | "constructor" | "getter" | "setter");
    let is_type = TYPE_KINDS.contains(&kind);
    if !is_fn && !is_type {
        // a constant, a variable, a property: the declaration as written; a member also says its kind and
        // qualified name (`prop Author.name  name = models.CharField(...)`: the next call needs file#Author.name)
        if qualified == name {
            return raw.to_string();
        }
        let k = match kind {
            "property" => "prop",
            "constant" => "const",
            "variable" => "var",
            k => k,
        };
        return format!("{k} {qualified}  {raw}");
    }
    let sig = strip_attributes(raw);
    if is_type && lang == Lang::Go {
        // Go stores `Command struct`, `PositionalArgs func(cmd *Command, args []string) error`: name first
        if let Some(rest) = sig.strip_prefix(name).filter(|r| r.starts_with(char::is_whitespace) || r.starts_with('[')) {
            return format!("type {qualified}{}", tail(rest, lang));
        }
    }
    if is_fn && lang == Lang::Js {
        if let Some(a) = arrow(sig, name, qualified, member) {
            return a;
        }
    }
    let found = if is_fn { fn_name_at(sig, name, lang == Lang::Rust) } else { type_name_at(sig, name) };
    let Some(at) = found else { return fallback() };
    let mut prefix = &sig[..at];
    let rest = &sig[at + name.len()..];
    // a qualifier before the name (`int Calc::add`, `Foo::Foo`): the qualified name says it
    while let Some(p) = prefix.strip_suffix("::") {
        let id = p.trim_end_matches(is_ident);
        if id.len() == p.len() {
            return fallback();
        }
        prefix = id;
    }
    let ws = words(prefix);
    if lang == Lang::Go && is_fn && ws.first().map(String::as_str) == Some("func") {
        // `func (r *T) M(x int) error`: the receiver is in the qualified name
        return format!("{}{qualified}{}", if member { "" } else { "fn " }, tail(rest, lang));
    }
    let keyword = ws.iter().any(|w| if is_fn { KEYWORDS.contains(&w.as_str()) } else { TYPE_WORDS.contains(&w.as_str()) });
    let kept: Vec<&String> = ws.iter().filter(|w| !dropped(w, lang)).collect();
    if is_fn && !keyword {
        if lang == Lang::CFamily {
            // the return type stays in front, as written
            let mut pre = kept.iter().map(|w| w.as_str()).collect::<Vec<_>>().join(" ");
            if !pre.is_empty() && !pre.ends_with('*') && !pre.ends_with('&') {
                pre.push(' ');
            }
            return format!("{pre}{qualified}{}", tail(rest, lang));
        }
        // a method without a keyword (JS/TS): modifiers only (`static`, `async`, `get`, `*`), else not ours to read
        if !kept.iter().all(|w| w.as_str() == "*" || w.starts_with("pub(") || w.chars().all(|c| c.is_ascii_lowercase())) {
            return fallback();
        }
    } else if !keyword {
        return fallback();
    }
    let star = ws.iter().any(|w| w == "*" || w == "function*");
    let mods: Vec<&str> = kept.iter().map(|w| w.as_str()).filter(|w| !KEYWORDS.contains(w) && *w != "*" && *w != "&").collect();
    let mods = if mods.is_empty() { String::new() } else { format!("{} ", mods.join(" ")) };
    if is_fn {
        let kw = match (member, star) {
            (true, false) => "",
            (true, true) => "*",
            (false, false) => "fn ",
            (false, true) => "fn* ",
        };
        format!("{mods}{kw}{qualified}{}", tail(rest, lang))
    } else {
        format!("{mods}{qualified}{}", tail(rest, lang))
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
        assert_eq!(clean("property", "name", "Author.name", "name = models.CharField(max_length=50)", "m.py"), "prop Author.name  name = models.CharField(max_length=50)");
        assert_eq!(clean("constant", "MAX", "Cfg.MAX", "MAX = 3", "m.py"), "const Cfg.MAX  MAX = 3");
        assert_eq!(clean_member("property", "name", "name = models.CharField()", "m.py"), "name = models.CharField()");
        // brackets and colons inside strings and types, PEP 695
        assert_eq!(clean("function", "f", "f", "def f(sep=\")\", x=1) -> str:", "m.py"), "fn f(sep=\")\", x=1) -> str");
        assert_eq!(clean("function", "f", "f", "def f(x) -> Literal[\"a:b\"]:", "m.py"), "fn f(x) -> Literal[\"a:b\"]");
        assert_eq!(clean("class", "A", "A", "class A[T: int]:", "m.py"), "class A[T: int]");
        assert_eq!(clean("function", "g", "g", "def g[T](x: T) -> T:", "m.py"), "fn g[T](x: T) -> T");
    }

    #[test]
    fn php() {
        assert_eq!(clean("function", "wp_set_post_lock", "wp_set_post_lock", "function wp_set_post_lock($post)", "post.php"), "fn wp_set_post_lock($post)");
        assert_eq!(clean("method", "create_item", "C.create_item", "public function create_item($request)", "c.php"), "fn C.create_item($request)");
        assert_eq!(clean("method", "get", "C.get", "private static function &get(array $a): ?array", "c.php"), "private static fn C.get(array $a): ?array");
        assert_eq!(clean("class", "WP_Query", "WP_Query", "final class WP_Query extends Base {", "q.php"), "final class WP_Query extends Base");
        assert_eq!(clean("method", "index", "C.index", "#[Route('/index', name: 'index')] public function index()", "c.php"), "fn C.index()");
    }

    #[test]
    fn js_ts() {
        assert_eq!(clean("function", "add", "add", "export async function add(a: number, b = 2): Promise<number>", "m.ts"), "async fn add(a: number, b = 2): Promise<number>");
        assert_eq!(clean("function", "id", "id", "function id<T>(x: T): T {", "m.ts"), "fn id<T>(x: T): T");
        assert_eq!(clean("method", "save", "Repo.save", "save(x)", "r.js"), "fn Repo.save(x)");
        assert_eq!(clean("method", "save", "Repo.save", "private static async save(x: T): void", "r.ts"), "private static async fn Repo.save(x: T): void");
        assert_eq!(clean("class", "Repo", "Repo", "export default class Repo extends Base<T>", "r.ts"), "class Repo extends Base<T>");
        assert_eq!(clean("interface", "Opts", "Opts", "export interface Opts", "r.ts"), "interface Opts");
        assert_eq!(clean("method", "get", "A.get", "get get()", "a.ts"), "get fn A.get()");
        assert_eq!(clean("method", "gen", "A.gen", "async *gen(x)", "a.ts"), "async fn* A.gen(x)");
        assert_eq!(clean("function", "gen", "gen", "export function* gen(x)", "a.js"), "fn* gen(x)");
        // arrow functions: the body goes
        assert_eq!(clean("function", "fetcher", "fetcher", "const fetcher = async (k: string) => createResponse(k)", "a.ts"), "async fn fetcher(k: string)");
        assert_eq!(clean("function", "rAF", "rAF", "export const rAF = (f: (...a: any[]) => void): number => f()", "a.ts"), "fn rAF(f: (...a: any[]) => void): number");
        assert_eq!(clean("function", "provider", "o.provider", "provider: () =>", "a.tsx"), "fn o.provider()");
        assert_eq!(clean("function", "fetcher", "fetcher", "const fetcher = k => createResponse(k, { delay: 50 })", "a.ts"), "fn fetcher(k)");
        assert_eq!(clean("function", "initCache", "initCache", "export const initCache = <Data = any>(provider: Cache<Data>): [Cache<Data>] => { …", "a.ts"), "fn initCache<Data = any>(provider: Cache<Data>): [Cache<Data>]");
        assert_eq!(clean_member("function", "go", "go = async () => 1", "a.ts"), "async go()");
        // a typed binding keeps its type; the body goes
        assert_eq!(clean("function", "m", "m", "const m: Middleware = next => (k) => next(k)", "a.ts"), "fn m: Middleware (next)");
        assert_eq!(clean("function", "u", "u", "const u: Unloader = unloadOptions => { const s = 1 …", "a.ts"), "fn u: Unloader (unloadOptions)");
        assert_eq!(clean("function", "f", "f", "export const f: Record<string, (a: A) => B> = async (x: X): Promise<Y> => go(x)", "a.ts"), "async fn f: Record<string, (a: A) => B> (x: X): Promise<Y>");
        assert_eq!(clean("function", "f", "f", "const f: T = 1 + 2", "a.ts"), "function f  const f: T = 1 + 2");
        // optional members
        assert_eq!(clean("method", "add", "Cache.add", "add?(key: string, value: V): void", "a.ts"), "fn Cache.add?(key: string, value: V): void");
        assert_eq!(clean("method", "get", "C.get", "get?<T>(k: K): T", "a.ts"), "fn C.get?<T>(k: K): T");
    }

    #[test]
    fn rust_go() {
        assert_eq!(clean("function", "run", "run", "pub(crate) async fn run<T: Send>(x: T) -> Result<()>", "a.rs"), "pub(crate) async fn run<T: Send>(x: T) -> Result<()>");
        assert_eq!(clean("function", "page", "page", "pub(in crate::render) fn page(v: &View)", "a.rs"), "pub(in crate::render) fn page(v: &View)");
        assert_eq!(clean("method", "new", "Store.new", "pub fn new(path: &str) -> Self {", "a.rs"), "fn Store.new(path: &str) -> Self");
        assert_eq!(clean("struct", "Store", "Store", "pub struct Store<'a>", "a.rs"), "struct Store<'a>");
        assert_eq!(clean("method", "Get", "T.Get", "func (r *T) Get(k string) (string, error)", "a.go"), "fn T.Get(k string) (string, error)");
        assert_eq!(clean("function", "Run", "Run", "func Run(x int) error {", "a.go"), "fn Run(x int) error");
        assert_eq!(clean("method", "Close", "Close.Close", "func (c *Close) Close() error", "a.go"), "fn Close.Close() error");
        assert_eq!(clean("method", "Set", "Set.Set", "func (s Set[T]) Set(v T) bool", "a.go"), "fn Set.Set(v T) bool");
        assert_eq!(clean("function", "target_at", "target_at", "fn target_at<'a>(targets: &'a [T], offset: i64) -> Option<&'a T>", "a.rs"), "fn target_at<'a>(targets: &'a [T], offset: i64) -> Option<&'a T>");
        assert_eq!(clean("function", "f", "f", "fn f(c: char) -> bool { c == ')' }", "a.rs"), "fn f(c: char) -> bool { c == ')' }");
        assert_eq!(clean("module", "common", "common", "pub mod common;", "lib.rs"), "mod common");
        assert_eq!(clean("type", "Command", "Command", "Command struct", "c.go"), "type Command struct");
        assert_eq!(clean("type", "PositionalArgs", "PositionalArgs", "PositionalArgs func(cmd *Command, args []string) error", "c.go"), "type PositionalArgs func(cmd *Command, args []string) error");
    }

    #[test]
    fn c_family() {
        assert_eq!(clean("method", "add", "Calc.add", "public static int add(int a, int b)", "Calc.java"), "static int Calc.add(int a, int b)");
        assert_eq!(clean("function", "add", "add", "static int add(int a, int b)", "a.c"), "static int add(int a, int b)");
        assert_eq!(clean("class", "Calc", "Calc", "public final class Calc implements Op", "Calc.java"), "final class Calc implements Op");
        assert_eq!(clean("module", "com.google.gson", "com.google.gson", "package com.google.gson;", "A.java"), "package com.google.gson");
        assert_eq!(clean("method", "add", "Calc.add", "int Calc::add(int a)", "a.cpp"), "int Calc.add(int a)");
        assert_eq!(clean("method", "List", "C.List", "public List<Foo> List(int a)", "C.cs"), "List<Foo> C.List(int a)");
        assert_eq!(clean("method", "run", "R.run", "default void run()", "R.java"), "default void R.run()");
        assert_eq!(clean("method", "add", "C.add", "@Named(\"add\") public int add(int a)", "C.java"), "int C.add(int a)");
        assert_eq!(clean("function", "node", "node", "struct node *node(int x)", "a.c"), "struct node *node(int x)");
        assert_eq!(clean("method", "Foo", "Foo.Foo", "Foo::Foo(int x) : a_(x)", "a.cpp"), "Foo.Foo(int x) : a_(x)");
        assert_eq!(clean("method", "operator +", "Vec.operator +", "public static Vec operator +(Vec a, Vec b)", "V.cs"), "static Vec Vec.operator +(Vec a, Vec b)");
    }

    #[test]
    fn falls_back_to_the_raw_signature() {
        // the name is not where the language puts it: kind, qualified name, raw signature
        assert_eq!(clean("function", "f", "m.f", "const g = (a) => a", "m.js"), "function m.f  const g = (a) => a");
        assert_eq!(clean("function", "f", "f", "", "m.js"), "function f");
        assert_eq!(clean("method", "get", "A.get", "get = () => 1", "a.ts"), "fn A.get()");
        assert_eq!(clean("method", "x", "Q.x", "Weird x(", "a.ts"), "method Q.x  Weird x(");
        // the qualified name is printed as given, whatever it holds
        assert_eq!(clean("function", "f", "a.b$c.f", "def f(x)", "m.py"), "fn a.b$c.f(x)");
        // a stored signature cut at 300 characters: as stored after the name
        let long = format!("def f(a, {}…", "b".repeat(300));
        assert_eq!(clean("function", "f", "f", &long, "m.py"), format!("fn f(a, {}…", "b".repeat(300)));
    }

    #[test]
    fn members() {
        assert_eq!(clean_member("method", "sign", "def sign(self, value)", "s.py"), "sign(self, value)");
        assert_eq!(clean_member("method", "save", "private static function save()", "s.php"), "private static save()");
        assert_eq!(clean_member("class", "Signer", "class Signer(Base)", "s.py"), "class Signer(Base)");
        // a fallback keeps its raw text, `fn ` inside it included
        assert_eq!(clean_member("method", "go", "go = fn () => 1", "a.ts"), "method go  go = fn () => 1");
        assert_eq!(clean_member("method", "gen", "async *gen(x)", "a.ts"), "async *gen(x)");
    }

    /// Differential over real code (opt-in; corpora are not committed): OKCODE_SIG_CORPUS=a.jsonl:b.jsonl, lines
    /// { file, kind, name, path, signature } as scripts/dump-signatures.js writes them. Every symbol's compact
    /// form must (i) hold its qualified name, (ii) hold the raw parameter text, or be the fallback holding the
    /// whole raw signature, (iii) never show `:: `, `) fn ` or `fn fn`. Prints the fallback rate per language.
    ///   OKCODE_SIG_CORPUS=… cargo test --release -p okcode-core --lib render::sig::tests::corpus -- --ignored --nocapture
    #[test]
    #[ignore]
    fn corpus() {
        let Ok(list) = std::env::var("OKCODE_SIG_CORPUS") else { return };
        let mut per: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
        let mut bad: Vec<String> = Vec::new();
        let mut bad_n = 0usize;
        for f in list.split(':').filter(|f| !f.is_empty()) {
            let text = std::fs::read_to_string(f).unwrap_or_else(|e| panic!("{f}: {e}"));
            for line in text.lines() {
                let v: serde_json::Value = serde_json::from_str(line).expect("json line");
                let g = |k: &str| v[k].as_str().unwrap_or("").to_string();
                let (file, kind, name, path, sig) = (g("file"), g("kind"), g("name"), g("path"), g("signature"));
                let out = clean(&kind, &name, &path, &sig, &file);
                let ext = file.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
                let is_code = matches!(kind.as_str(), "function" | "method" | "constructor" | "getter" | "setter") || TYPE_KINDS.contains(&kind.as_str());
                let raw = sig.trim();
                let fallback = out == format!("{kind} {path}  {raw}");
                // OKCODE_SIG_SHOW=<ext> prints that language's fallbacks; <ext>:all every compact form
                let show = std::env::var("OKCODE_SIG_SHOW").unwrap_or_default();
                if is_code && fallback && show == ext {
                    println!("FALLBACK {file} {kind} {name}: {raw:?}");
                }
                if show == format!("{ext}:all") {
                    println!("SHOW {kind} {raw:?} -> {out:?}");
                }
                if is_code {
                    let e = per.entry(ext).or_default();
                    e.0 += 1;
                    e.1 += usize::from(fallback);
                }
                let mut why: Vec<&str> = Vec::new();
                if (is_code || path != name) && !out.contains(&path) {
                    why.push("qualified name missing");
                }
                if is_code && !fallback {
                    let s = strip_attributes(raw);
                    let at = if TYPE_KINDS.contains(&kind.as_str()) { type_name_at(s, &name) } else { fn_name_at(s, &name, lang_of(&file) == Lang::Rust) };
                    let at = if lang_of(&file) == Lang::Js && arrow(s, &name, &path, false).is_some() { None } else { at };
                    if at.is_none() {
                        // read another way (an arrow): its parameter group, as printed, is in the raw text
                        let t = out.splitn(2, path.as_str()).nth(1).unwrap_or("");
                        let t = t.trim_start_matches(|c: char| c == '<').trim_start();
                        let g = t.find('(').and_then(|o| close_group(t, o).map(|e| &t[o..e])).unwrap_or("");
                        if !g.is_empty() && !raw.contains(g) && !raw.contains(g.trim_start_matches('(').trim_end_matches(')')) {
                            why.push("parameters changed");
                        }
                    }
                    if let Some(at) = at {
                        let rest = s[at + name.len()..].trim_start();
                        // the parameters: right after the name, or after its generics
                        let o = if rest.starts_with('<') || rest.starts_with('[') { close_group(rest, 0).filter(|e| rest[*e..].starts_with('(')) } else { Some(0).filter(|_| rest.starts_with('(')) };
                        let params = o.and_then(|o| close_group(rest, o).map(|e| &rest[o..e]));
                        if let Some(p) = params {
                            if !out.contains(p) {
                                why.push("parameters changed");
                            }
                        }
                    }
                }
                for pat in [":: ", ") fn ", "fn fn "] {
                    if out.contains(pat) && !raw.contains(pat) {
                        why.push("mangled");
                    }
                }
                if !why.is_empty() {
                    bad_n += 1;
                    if bad.len() < 40 {
                        bad.push(format!("{}: {file} {kind} {path}: {raw:?} -> {out:?}", why.join(", ")));
                    }
                }
            }
        }
        for (ext, (n, fb)) in &per {
            println!("{ext:6} {n:7} code symbols, {fb:6} fallbacks ({:.1}%)", 100.0 * *fb as f64 / (*n).max(1) as f64);
        }
        for b in &bad {
            println!("BAD {b}");
        }
        assert_eq!(bad_n, 0, "{bad_n} signatures break a rule");
    }
}

