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
        if s.starts_with('[') && !s.starts_with("[[") && s.len() > 1 && s[1..].starts_with(|c: char| c.is_ascii_uppercase()) {
            // a C# attribute: [Theory], [TestCaseSource(nameof(X))]
            match close_group(s, 0) {
                Some(e) => s = &s[e..],
                None => return s,
            }
        } else if s.starts_with("#[") {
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
    if sig.starts_with('#') {
        // a preprocessor line (#if …) inside the declaration: not ours to read
        return fallback();
    }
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
    // `object ICloneable.Clone()`: an explicit interface member, whose interface the qualified name does not say
    if prefix.ends_with('.') {
        return fallback();
    }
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

    // ── the differential's rules, independent of the code under test (no shared name finder) ──────────────

    /// Tokens: identifiers/numbers, `::` `=>` `->`, string literals ("…", `…`), any other single character.
    fn tokens(s: &str) -> Vec<String> {
        let c: Vec<char> = s.chars().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < c.len() {
            let ch = c[i];
            if ch.is_whitespace() {
                i += 1;
            } else if is_ident(ch) {
                let j = (i..c.len()).find(|&k| !is_ident(c[k])).unwrap_or(c.len());
                out.push(c[i..j].iter().collect());
                i = j;
            } else if ch == '"' || ch == '`' {
                let mut j = i + 1;
                while j < c.len() && c[j] != ch {
                    j += if c[j] == '\\' { 2 } else { 1 };
                }
                let j = (j + 1).min(c.len());
                out.push(c[i..j].iter().collect());
                i = j;
            } else {
                let two: String = c[i..(i + 2).min(c.len())].iter().collect();
                if matches!(two.as_str(), "::" | "=>" | "->") {
                    out.push(two);
                    i += 2;
                } else {
                    out.push(ch.to_string());
                    i += 1;
                }
            }
        }
        out
    }

    const MODIFIERS: &[&str] = &["async", "static", "abstract", "unsafe", "const", "virtual", "override", "final", "private", "protected", "extern", "inline", "readonly", "get", "set", "sealed", "synchronized", "native", "internal", "partial"];

    /// Why `out` (the compact form of `raw`) breaks a rule; empty when it keeps them all.
    fn check(kind: &str, name: &str, path: &str, raw: &str, file: &str, out: &str, member: bool) -> Vec<&'static str> {
        let mut why = Vec::new();
        let is_code = matches!(kind, "function" | "method" | "constructor" | "getter" | "setter") || TYPE_KINDS.contains(&kind);
        let raw = raw.trim();
        let fallback = out == format!("{kind} {path}  {raw}") || out == raw;
        let lang = lang_of(file);
        let py = lang == Lang::Python;
        // (iv) shape: the qualified name once; no declaring keyword left; no growth beyond the name's
        if (is_code || path != name) && !out.contains(path) {
            why.push("qualified name missing");
        }
        if fallback || !is_code {
            return why;
        }
        // whole-word occurrences (the compact form's own `fn ` / `type ` keyword is no occurrence)
        let words_at = |hay: &str, w: &str| -> Vec<usize> {
            (0..hay.len())
                .filter(|&i| hay.is_char_boundary(i) && hay[i..].starts_with(w))
                .filter(|&i| !hay[..i].chars().next_back().is_some_and(is_ident) && !hay[i + w.len()..].chars().next().is_some_and(is_ident))
                .filter(|&i| !(matches!(w, "fn" | "type") && hay[i + w.len()..].starts_with(' ') && hay[i + w.len() + 1..].starts_with(w)))
                .collect()
        };
        if words_at(out, path).len() != 1 && words_at(raw, name).len() < 2 {
            why.push("qualified name not once");
        }
        let before = &out[..out.find(path).unwrap_or(0)];
        if [" def ", "function ", "func "].iter().any(|k| format!(" {before}").contains(k)) {
            why.push("declaring keyword left");
        }
        if out.len() > raw.len() + path.len().saturating_sub(name.len()) + 5 && !raw.contains("=>") {
            why.push("longer than the raw signature");
        }
        for pat in [":: ", ") fn ", "fn fn "] {
            if out.contains(pat) && !raw.contains(pat) {
                why.push("mangled");
            }
        }
        let word_at = |hay: &str, w: &str| words_at(hay, w).first().copied();
        // (i) token conservation: the output, without fn/type and the qualified name, is an in-order subsequence
        // of the raw tokens; raw tokens left out are of the allowed kinds
        // an arrow binding: the name is followed by `=` or `: Type =` / `:` and an arrow (`name = (x) =>`)
        let arrow = lang == Lang::Js && raw.contains("=>") && {
            let rt = tokens(raw);
            rt.iter().position(|t| t == name).is_some_and(|k| rt.get(k + 1).is_some_and(|n| n == "=" || n == ":"))
        };
        // the qualified name stands where the bare name stood (its first whole-word occurrence)
        let word = word_at(out, path);
        let marked = match word {
            Some(i) => format!("{} \u{1} {}", &out[..i], &out[i + path.len()..]),
            None => out.to_string(),
        };
        let mut ot = tokens(&marked);
        if let Some(k) = ot.iter().position(|t| t == "\u{1}") {
            ot.splice(k..=k, tokens(name));
            // the compact form's own keyword (fn / fn* / type), right before the name
            let raw_type = tokens(raw).iter().any(|t| t == "type");
            let kw = ot[..k].iter().rposition(|t| t == "fn" || (t == "type" && !raw_type)).filter(|&p| ot[p + 1..k].iter().all(|t| t == "*"));
            if let Some(p) = kw {
                ot.drain(p..k);
            }
        }
        // an arrow's `async` stands after its name in the raw text
        let ot: Vec<String> = ot.into_iter().filter(|t| !(arrow && (t == "(" || t == ")" || t == "async"))).collect();
        if raw.contains("//") || raw.contains("/*") {
            // a declaration stored with comments and body text: only the shape checks above
            return why;
        }
        let rt = tokens(raw);
        let allowed = |t: &str| {
            matches!(t, "def" | "function" | "func" | "fn" | "export" | "public" | "pub" | "default" | "const" | "let" | "var" | "=" | "{" | ";" | ":" | "*" | "&" | "::" | "#" | "@" | "[" | "]" | "(" | ")" | "?")
                || t == name
                || (arrow && t == "async")
        };
        let mut j = 0;
        let mut skipped_bad = false;
        let mut in_body = false;
        let mut depth_attr = 0i32;
        let mut annot = 0usize;
        let mut annot_paren = 0i32;
        for t in &ot {
            while j < rt.len() && rt[j] != *t {
                let r = rt[j].as_str();
                // `@a.b.C(…)`: an annotation, all of it
                if r == "@" {
                    annot = j + 1;
                }
                let in_annot = annot > 0 && (annot_paren > 0 || (r != "(" && (r == "@" || r == "." || r.chars().all(is_ident))) || (r == "(" && j > 0 && rt[j - 1] != "@"));
                if in_annot && r == "(" {
                    annot_paren += 1;
                }
                if annot_paren > 0 && r == ")" {
                    annot_paren -= 1;
                }
                if !in_annot {
                    annot = 0;
                }
                if r == "=>" {
                    in_body = true;
                }
                // attributes, a Go receiver, a qualifier, a Python comment: tokens of any kind
                // `#[…]` (Rust, PHP) and leading `[…]` (C#) attributes
                if r == "[" && (depth_attr > 0 || j == 0 || matches!(rt[j - 1].as_str(), "#" | "]")) {
                    depth_attr += 1;
                }
                let attr = r.starts_with('@') || depth_attr > 0 || (r == "#" && rt.get(j + 1).is_some_and(|x| x == "["));
                if depth_attr > 0 && r == "]" {
                    depth_attr -= 1;
                }
                let go_recv = lang == Lang::Go && rt.first().is_some_and(|f| f == "func") && rt[..j].iter().filter(|x| *x == ")").count() == 0 && j > 0;
                let qual = rt.get(j + 1).is_some_and(|x| x == "::");
                let annotation = j > 0 && rt[j - 1] == "@" || (j > 1 && rt[j - 2] == "@");
                if !(allowed(r) || attr || go_recv || qual || annotation || in_annot || in_body || r == "pub" || (lang == Lang::Rust && r.starts_with("pub"))) {
                    skipped_bad = true;
                }
                j += 1;
            }
            if j == rt.len() {
                why.push("output token not in the raw text, in order");
                return why;
            }
            j += 1;
        }
        // what follows the output's last token: a body, a trailing { ; :, a Python comment
        let rest_ok = rt[j..].iter().all(|t| matches!(t.as_str(), "{" | ";" | ":")) || (py && rt[j..].first().is_some_and(|t| t == ":" || t == "#")) || arrow;
        if skipped_bad || !rest_ok {
            why.push("raw token dropped");
        }
        // (iii) modifiers before the name stay; what stands between the name and its parameters stays
        let is_fn = !TYPE_KINDS.contains(&kind);
        let at = (0..raw.len())
            .filter(|&i| raw.is_char_boundary(i) && raw[i..].starts_with(name))
            .filter(|&i| !raw[..i].chars().next_back().is_some_and(is_ident))
            .find(|&i| raw[i + name.len()..].starts_with(['(', '<', '?']))
            .filter(|_| is_fn);
        if arrow {
            // an arrow keeps its async; its body is not read
            let rt = tokens(raw);
            let k = rt.iter().position(|t| t == name).unwrap_or(0);
            let bound = rt[k..].iter().position(|t| t == "=" || t == ":").map(|e| k + e + 1);
            let is_async = bound.is_some_and(|b| rt.get(b).is_some_and(|t| t == "async")) || rt.windows(2).take(k + 4).any(|w| w[0] == "=" && w[1] == "async");
            if is_async && !tokens(out).iter().any(|t| t == "async") {
                why.push("modifier dropped");
            }
        } else if let Some(at) = at {
            let pre = tokens(&raw[..at]);
            for m in MODIFIERS {
                let as_modifier = pre.iter().enumerate().any(|(k, t)| t == m && pre.get(k + 1).is_none_or(|n| n != "::"));
                if as_modifier && !(arrow && *m == "const") && !tokens(out).iter().any(|t| t == m) {
                    why.push("modifier dropped");
                }
            }
            let after_raw = &raw[at + name.len()..];
            let after_out = &out[word.map_or(0, |p| p + path.len())..];
            let gen = |a: &str| a[..a.find('(').unwrap_or(0)].to_string();
            if !arrow && gen(after_raw) != gen(after_out) && !member {
                why.push("text between the name and its parameters changed");
            }
            // (ii) tail equality: after the parameter group, up to a trailing { ; or Python :
            if !arrow {
                let close = |a: &str| a.find('(').and_then(|o| close_group(a, o));
                if let (Some(cr), Some(co)) = (close(after_raw), close(after_out)) {
                    let mut tr = after_raw[cr..].trim().to_string();
                    if py {
                        // `-> T:` and `: # comment` end at the colon that ends the header
                        let end = tr.char_indices().filter(|(_, c)| *c == ':').map(|(k, _)| k).find(|k| tr[*k + 1..].trim().is_empty() || tr[*k + 1..].trim_start().starts_with('#'));
                        if let Some(k) = end {
                            tr.truncate(k);
                        }
                    }
                    let tr = tr.trim().trim_end_matches(['{', ';']).trim();
                    let to = after_out[co..].trim();
                    if tr != to && !(py && tr.starts_with('#')) {
                        why.push("tail after the parameters changed");
                    }
                }
            }
        }
        why
    }

    /// One dumped symbol through `clean` and `clean_member` (the outline's path); no panic either way.
    fn check_both(kind: &str, name: &str, path: &str, sig: &str, file: &str) -> (bool, Vec<String>) {
        let mut bad = Vec::new();
        let run = |member: bool| std::panic::catch_unwind(|| if member { clean_member(kind, name, sig, file) } else { clean(kind, name, path, sig, file) });
        let mut fell_back = false;
        for (member, q) in [(false, path), (true, name)] {
            match run(member) {
                Err(_) => bad.push(format!("panic ({})", if member { "member" } else { "find" })),
                Ok(out) => {
                    if !member {
                        fell_back = out == format!("{kind} {path}  {}", sig.trim());
                    }
                    for w in check(kind, name, q, sig, file, &out, member) {
                        bad.push(format!("{w}{}: {sig:?} -> {out:?}", if member { " (member)" } else { "" }));
                    }
                }
            }
        }
        (fell_back, bad)
    }

    fn run_lines(text: &str, per: &mut std::collections::BTreeMap<String, (usize, usize)>, bad: &mut Vec<String>, show: &str) -> usize {
        let mut bad_n = 0;
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let v: serde_json::Value = serde_json::from_str(line).expect("json line");
            let g = |k: &str| v[k].as_str().unwrap_or("").to_string();
            let (file, kind, name, path, sig) = (g("file"), g("kind"), g("name"), g("path"), g("signature"));
            let ext = file.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
            let is_code = matches!(kind.as_str(), "function" | "method" | "constructor" | "getter" | "setter") || TYPE_KINDS.contains(&kind.as_str());
            let (fell_back, why) = check_both(&kind, &name, &path, &sig, &file);
            if is_code {
                let e = per.entry(ext.clone()).or_default();
                e.0 += 1;
                e.1 += usize::from(fell_back);
            }
            // OKCODE_SIG_SHOW=<ext> prints that language's fallbacks; <ext>:all every compact form
            if is_code && fell_back && show == ext {
                println!("FALLBACK {file} {kind} {name}: {sig:?}");
            }
            if show == format!("{ext}:all") {
                println!("SHOW {kind} {sig:?} -> {:?}", clean(&kind, &name, &path, &sig, &file));
            }
            if !why.is_empty() {
                bad_n += 1;
                if bad.len() < 60 {
                    bad.push(format!("{file} {kind} {path}: {}", why.join(" | ")));
                }
            }
        }
        bad_n
    }

    /// The rules over a committed sample: every fallback shape, and a slice of okcode's and okdb's own code.
    #[test]
    fn sample() {
        let mut per = Default::default();
        let mut bad = Vec::new();
        let n = run_lines(include_str!("sig_sample.jsonl"), &mut per, &mut bad, "");
        assert_eq!(n, 0, "{}", bad.join("\n"));
    }

    /// Differential over real code (opt-in; corpora are not committed): OKCODE_SIG_CORPUS=a.jsonl:b.jsonl, lines
    /// { file, kind, name, path, signature } as scripts/dump-signatures.js writes them, every symbol through
    /// `clean` and `clean_member` under the rules of `check`. Prints the fallback rate per language.
    ///   OKCODE_SIG_CORPUS=… cargo test --release -p okcode-core --lib render::sig::tests::corpus -- --ignored --nocapture
    #[test]
    #[ignore]
    fn corpus() {
        let Ok(list) = std::env::var("OKCODE_SIG_CORPUS") else { return };
        let show = std::env::var("OKCODE_SIG_SHOW").unwrap_or_default();
        let mut per: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
        let mut bad: Vec<String> = Vec::new();
        let mut bad_n = 0usize;
        for f in list.split(':').filter(|f| !f.is_empty()) {
            let text = std::fs::read_to_string(f).unwrap_or_else(|e| panic!("{f}: {e}"));
            bad_n += run_lines(&text, &mut per, &mut bad, &show);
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
