//! oxc's parser and the visitors over its AST recurse once per level of nesting, and so does tree-sitter's parser
//! when it releases ambiguous parse stacks: a deeply nested source (generated code, a long `a ? b : c ? …` or
//! `else if` chain, a broken file of `((((`) overflows the caller's stack. That aborts the process, which no panic
//! handler catches. `on_deep_stack` runs such work on a thread with a stack sized for it; shallow sources (nearly
//! all) run in place. Inside it, a nested `on_deep_stack` runs in place (no second look at the source).

/// Up to this estimate the work runs on the caller's stack (seen: at most ~2 KiB of stack per level in release).
const INLINE: usize = 512;
/// The stack of the thread for a deeper source: virtual memory, only the pages touched are used.
const MIN_STACK: usize = 256 << 20;
const MAX_STACK: usize = 1 << 30;

/// An over-estimate of how deep the parse of `src` nests: bracket depth, plus per bracket level the tokens that
/// nest without a bracket. Since the last `,` or `;` of that level: `=`, `=>`, `?`, `:` (assignments, arrows,
/// conditionals, labels) and `<` before a name or `>` (JSX, type arguments; `</` and `/>` take one back); over the
/// whole level: `if`, `else`, `for`, `while`, `do`, `with`, `new` (statements nested without braces, `else if`
/// chains). Strings and comments are not skipped: they can only raise it.
pub fn nesting(src: &str) -> usize {
    // byte classes
    const OPEN: u8 = 1;
    const CLOSE: u8 = 2;
    const RESET: u8 = 3;
    const CHAIN: u8 = 4;
    const LT: u8 = 5;
    const SLASH: u8 = 6;
    const KW: u8 = 7; // a letter a keyword below starts with
    const WORD: u8 = 8;
    const CLASS: [u8; 256] = {
        let mut t = [0u8; 256];
        let mut c = 0;
        while c < 256 {
            let b = c as u8;
            t[c] = match b {
                b'(' | b'[' | b'{' => OPEN,
                b')' | b']' | b'}' => CLOSE,
                b',' | b';' => RESET,
                b'=' | b'?' | b':' => CHAIN,
                b'<' => LT,
                b'/' => SLASH,
                b'd' | b'e' | b'f' | b'i' | b'n' | b'w' => KW,
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$' => WORD,
                0x80..=0xff => WORD,
                _ => 0,
            };
            c += 1;
        }
        t
    };
    let b = src.as_bytes();
    // (chain, keep) of each open bracket level; `base` = the open levels plus their chains and keeps
    let mut open: Vec<(usize, usize)> = Vec::new();
    let (mut base, mut chain, mut keep, mut max) = (0usize, 0usize, 0usize, 0usize);
    let mut i = 0;
    while i < b.len() {
        match CLASS[b[i] as usize] {
            0 => {}
            OPEN => {
                open.push((chain, keep));
                base += 1 + chain + keep;
                (chain, keep) = (0, 0);
                max = max.max(base);
            }
            CLOSE => match open.pop() {
                Some((c, k)) => {
                    base -= 1 + c + k;
                    (chain, keep) = (c, k);
                }
                None => (chain, keep) = (0, 0),
            },
            RESET => chain = 0,
            CHAIN => {
                chain += 1;
                max = max.max(base + chain + keep);
            }
            LT => match b.get(i + 1) {
                Some(b'/') => chain = chain.saturating_sub(1),
                Some(&n) if n.is_ascii_alphabetic() || n == b'>' => {
                    chain += 1;
                    max = max.max(base + chain + keep);
                }
                _ => {}
            },
            SLASH => {
                if b.get(i + 1) == Some(&b'>') {
                    chain = chain.saturating_sub(1);
                }
            }
            k => {
                // a word: skip it whole
                let from = i;
                i += 1;
                while i < b.len() && CLASS[b[i] as usize] >= KW {
                    i += 1;
                }
                if k == KW && matches!(&b[from..i], b"if" | b"else" | b"for" | b"while" | b"do" | b"with" | b"new") {
                    keep += 1;
                    max = max.max(base + chain + keep);
                }
                continue;
            }
        }
        i += 1;
    }
    max
}

/// `f()`, on a thread with a stack big enough for `src` when its nesting is deep (see `nesting`). None: that thread
/// could not be started.
pub fn on_deep_stack<T: Send>(src: &str, f: impl FnOnce() -> T + Send) -> Option<T> {
    if COVERED.with(|c| c.get()) {
        return Some(f());
    }
    // every level of the estimate takes a byte at least
    let n = if src.len() <= INLINE { 0 } else { nesting(src) };
    if n <= INLINE {
        let _covered = Covered::new();
        return Some(f());
    }
    let stack = n.saturating_mul(8 << 10).clamp(MIN_STACK, MAX_STACK);
    std::thread::scope(|s| {
        let run = move || {
            let _covered = Covered::new();
            f()
        };
        let h = std::thread::Builder::new().name("okcode-deep".into()).stack_size(stack).spawn_scoped(s, run).ok()?;
        match h.join() {
            Ok(v) => Some(v),
            Err(p) => std::panic::resume_unwind(p),
        }
    })
}

thread_local! {
    /// this thread runs work `on_deep_stack` has seen to (in place or on its own thread)
    static COVERED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `COVERED` while it lives (restored on the way out, a panic included).
struct Covered(bool);
impl Covered {
    fn new() -> Self {
        Covered(COVERED.with(|c| c.replace(true)))
    }
}
impl Drop for Covered {
    fn drop(&mut self) {
        COVERED.with(|c| c.set(self.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates() {
        assert_eq!(nesting(""), 0);
        assert!(nesting("f(a, b); g([1, 2], {c: 3});") <= 3);
        assert!(nesting(&"(".repeat(1000)) >= 1000);
        assert!(nesting(&format!("x = {}1", "a ? b : ".repeat(600))) >= 600);
        assert!(nesting(&"a => ".repeat(600)) >= 600);
        assert!(nesting(&"<A>".repeat(600)) >= 600);
        assert!(nesting(&"if (a) x; else ".repeat(600)) >= 600);
        // siblings do not add up
        assert!(nesting(&"<li>x</li><br/>".repeat(1000)) <= 3);
        assert!(nesting(&"f(a => a);\n".repeat(1000)) <= 3);
    }

    #[test]
    fn deep_work_runs_on_a_big_stack() {
        fn depth(n: usize) -> usize {
            let pad = std::hint::black_box([0u8; 1024]);
            if n == 0 { pad[0] as usize } else { 1 + depth(n - 1) + pad[1] as usize }
        }
        let src = "(".repeat(100_000);
        // ~100 MiB of recursion: more than any caller's stack
        assert_eq!(on_deep_stack(&src, || depth(100_000)), Some(100_000));
        assert_eq!(on_deep_stack("x", || 7), Some(7));
        // nested: in place, on the deep thread
        let nested = on_deep_stack(&src, || on_deep_stack(&src, || std::thread::current().name().map(String::from)));
        assert_eq!(nested.flatten().flatten().as_deref(), Some("okcode-deep"));
        assert!(!COVERED.with(|c| c.get()));
    }
}
