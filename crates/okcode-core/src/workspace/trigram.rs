//! An in-memory, document-level trigram filter over the cached texts (experiment: `Options::trigram`).
//!
//! Trigrams are over the text's UTF-8 bytes with ASCII letters lowered (non-ASCII bytes kept), so one
//! index answers both a case-sensitive literal and an ignore-case ASCII literal: a file containing the
//! needle (exactly, or ASCII-case-insensitively) contains every lowered trigram of the lowered needle.
//! A file is "vouched" once its current text went through `add`; anything else is a candidate always.
//! Postings are doc ids in ascending order; a changed file gets a new id and its old id goes dead.
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub struct Trigrams {
    ids: HashMap<String, u32>,
    rels: Vec<Option<String>>,
    post: HashMap<u32, Vec<u32>>,
    pub build_ns: u64,
    pub docs_added: u64,
    pub bytes_added: u64,
}

#[inline]
fn tri(a: u8, b: u8, c: u8) -> u32 {
    ((a.to_ascii_lowercase() as u32) << 16) | ((b.to_ascii_lowercase() as u32) << 8) | c.to_ascii_lowercase() as u32
}

fn grams(bytes: &[u8]) -> Vec<u32> {
    let mut v: Vec<u32> = bytes.windows(3).map(|w| tri(w[0], w[1], w[2])).collect();
    v.sort_unstable();
    v.dedup();
    v
}

impl Trigrams {
    pub fn vouched(&self, rel: &str) -> bool {
        self.ids.contains_key(rel)
    }

    pub fn remove(&mut self, rel: &str) {
        if let Some(id) = self.ids.remove(rel) {
            self.rels[id as usize] = None;
        }
    }

    pub fn add(&mut self, rel: &str, text: &str) {
        let t = std::time::Instant::now();
        self.remove(rel);
        let id = self.rels.len() as u32;
        self.rels.push(Some(rel.to_string()));
        self.ids.insert(rel.to_string(), id);
        for g in grams(text.as_bytes()) {
            self.post.entry(g).or_default().push(id);
        }
        self.docs_added += 1;
        self.bytes_added += text.len() as u64;
        self.build_ns += t.elapsed().as_nanos() as u64;
    }

    /// The vouched files that may contain every needle (each already ASCII-lowered or not: folded
    /// here). None = no needle of 3+ bytes, nothing to filter with.
    pub fn query(&self, needles: &[Vec<u8>]) -> Option<HashSet<String>> {
        let mut gs: Vec<u32> = needles.iter().filter(|n| n.len() >= 3).flat_map(|n| grams(n)).collect();
        if gs.is_empty() {
            return None;
        }
        gs.sort_unstable();
        gs.dedup();
        let mut lists: Vec<&[u32]> = Vec::with_capacity(gs.len());
        for g in &gs {
            match self.post.get(g) {
                Some(l) => lists.push(l),
                None => return Some(HashSet::new()),
            }
        }
        lists.sort_by_key(|l| l.len());
        let mut cur: Vec<u32> = lists[0].to_vec();
        for l in &lists[1..] {
            if cur.is_empty() {
                break;
            }
            cur = intersect(&cur, l);
        }
        Some(cur.into_iter().filter_map(|id| self.rels[id as usize].clone()).collect())
    }

    /// Approximate heap bytes: postings, the id maps and the hash tables.
    pub fn memory(&self) -> usize {
        let post: usize = self.post.values().map(|v| v.capacity() * 4).sum::<usize>() + self.post.capacity() * (4 + 24 + 8);
        let rels: usize = self.rels.iter().map(|r| r.as_ref().map_or(0, |s| s.capacity())).sum::<usize>() + self.rels.capacity() * 24;
        let ids: usize = self.ids.keys().map(|k| k.capacity()).sum::<usize>() + self.ids.capacity() * (24 + 4 + 8);
        post + rels + ids
    }

    pub fn stats(&self) -> serde_json::Value {
        serde_json::json!({
            "docs": self.ids.len(),
            "deadDocs": self.rels.len() - self.ids.len(),
            "trigrams": self.post.len(),
            "postings": self.post.values().map(Vec::len).sum::<usize>(),
            "memoryBytes": self.memory(),
            "buildMs": self.build_ns as f64 / 1e6,
            "bytesAdded": self.bytes_added,
        })
    }
}

/// Sorted intersection; gallops through the longer list.
fn intersect(small: &[u32], big: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(small.len());
    let mut lo = 0usize;
    for &x in small {
        // gallop
        let mut step = 1usize;
        let mut hi = lo;
        while hi < big.len() && big[hi] < x {
            lo = hi;
            hi += step;
            step <<= 1;
        }
        let hi = hi.min(big.len());
        let p = lo + big[lo..hi].partition_point(|&y| y < x);
        if p < big.len() && big[p] == x {
            out.push(x);
            lo = p + 1;
        } else {
            lo = p;
        }
        if lo >= big.len() {
            break;
        }
    }
    out
}

/// A char no Unicode simple case folding maps anything else onto (no case mapping either way).
fn caseless(ch: char) -> bool {
    let mut l = ch.to_lowercase();
    let mut u = ch.to_uppercase();
    l.next() == Some(ch) && l.next().is_none() && u.next() == Some(ch) && u.next().is_none()
}

/// Cut `s` into the pieces an ignore-case (Unicode-folding) match must contain byte-for-byte modulo
/// ASCII case: cut at non-ASCII chars that have case, and at k/s (KELVIN SIGN, LONG S fold to them).
fn fold_pieces(s: &str, out: &mut Vec<Vec<u8>>) {
    let mut piece = String::new();
    for ch in s.chars() {
        let cut = if ch.is_ascii() { matches!(ch.to_ascii_lowercase(), 'k' | 's') } else { !caseless(ch) };
        if cut {
            if !piece.is_empty() {
                out.push(std::mem::take(&mut piece).into_bytes());
            }
        } else {
            piece.push(ch);
        }
    }
    if !piece.is_empty() {
        out.push(piece.into_bytes());
    }
}

/// Alternatives of required needles: a matching line contains every needle of at least one
/// alternative. None = nothing can be required soundly (scan everything).
/// Literal: itself (case-sensitive, ignore-case ASCII: matched by ASCII folding); a non-ASCII
/// ignore-case literal is matched by the Unicode-folding regex → pieces as for a regex.
/// Regex: top-level alternatives (split at '|' outside groups/classes), each its literal runs outside
/// groups/classes; every alternative must yield a needle of 3+ bytes.
pub fn required_needles(literal: Option<&str>, source: &str, ignore_case: bool) -> Option<Vec<Vec<Vec<u8>>>> {
    if let Some(l) = literal {
        if ignore_case && !l.is_ascii() {
            let mut out = vec![];
            fold_pieces(l, &mut out);
            out.retain(|n| n.len() >= 3);
            return if out.is_empty() { None } else { Some(vec![out]) };
        }
        return Some(vec![vec![l.as_bytes().to_vec()]]);
    }
    let mut alts = vec![];
    for branch in top_level_branches(source) {
        alts.push(branch_needles(&branch, ignore_case)?);
    }
    Some(alts)
}

/// `source` split at '|' outside groups and classes.
fn top_level_branches(source: &str) -> Vec<String> {
    let c: Vec<char> = source.chars().collect();
    let (mut out, mut cur, mut depth, mut i) = (vec![], String::new(), 0usize, 0usize);
    let mut in_class = false;
    while i < c.len() {
        let ch = c[i];
        if ch == '\\' && i + 1 < c.len() {
            cur.push(ch);
            cur.push(c[i + 1]);
            i += 2;
            continue;
        }
        match ch {
            '[' if !in_class => in_class = true,
            ']' if in_class => in_class = false,
            '(' if !in_class => depth += 1,
            ')' if !in_class => depth = depth.saturating_sub(1),
            '|' if !in_class && depth == 0 => {
                out.push(std::mem::take(&mut cur));
                i += 1;
                continue;
            }
            _ => {}
        }
        cur.push(ch);
        i += 1;
    }
    out.push(cur);
    out
}

fn branch_needles(source: &str, ignore_case: bool) -> Option<Vec<Vec<u8>>> {
    let c: Vec<char> = source.chars().collect();
    let mut runs: Vec<String> = vec![];
    let mut cur = String::new();
    let mut depth = 0usize;
    let mut i = 0usize;
    let flush = |cur: &mut String, runs: &mut Vec<String>| {
        if !cur.is_empty() {
            runs.push(std::mem::take(cur));
        }
    };
    while i < c.len() {
        let ch = c[i];
        if ch == '\\' {
            if i + 1 >= c.len() {
                return None;
            }
            let e = c[i + 1];
            i += 2;
            if depth == 0 && e.is_ascii_punctuation() {
                cur.push(e);
            } else {
                flush(&mut cur, &mut runs);
            }
            continue;
        }
        if ch == '[' {
            flush(&mut cur, &mut runs);
            i += 1;
            while i < c.len() && c[i] != ']' {
                if c[i] == '\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        match ch {
            '(' => {
                flush(&mut cur, &mut runs);
                depth += 1;
            }
            '|' => return None,
            ')' => {
                flush(&mut cur, &mut runs);
                depth = depth.saturating_sub(1);
            }
            '?' | '*' => {
                cur.pop();
                flush(&mut cur, &mut runs);
            }
            '{' => {
                // a quantifier (or a literal brace): drop the char before it and skip to the '}'
                cur.pop();
                flush(&mut cur, &mut runs);
                while i < c.len() && c[i] != '}' {
                    i += 1;
                }
            }
            '+' | '.' | '^' | '$' => flush(&mut cur, &mut runs),
            _ if depth == 0 => cur.push(ch),
            _ => {}
        }
        i += 1;
    }
    flush(&mut cur, &mut runs);
    let mut out: Vec<Vec<u8>> = vec![];
    for r in runs {
        if !ignore_case {
            out.push(r.into_bytes());
            continue;
        }
        fold_pieces(&r, &mut out);
    }
    out.retain(|n| n.len() >= 3);
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn needles() {
        let one = |v: Vec<&[u8]>| Some(vec![v.into_iter().map(|x| x.to_vec()).collect::<Vec<_>>()]);
        assert_eq!(required_needles(None, r"foo\.bar\(", false), one(vec![b"foo.bar("]));
        assert_eq!(required_needles(None, r"ab?cdef", false), one(vec![b"cdef"]));
        assert_eq!(required_needles(None, r"a|bcde", false), None);
        assert_eq!(required_needles(None, r"TODO|FIXME", false), Some(vec![vec![b"TODO".to_vec()], vec![b"FIXME".to_vec()]]));
        assert_eq!(required_needles(None, r"(TODO|FIXME)", false), None);
        assert_eq!(required_needles(None, r"[|]abcd", false), one(vec![b"abcd"]));
        assert_eq!(required_needles(None, r"def\s+(\w+)_init", false), one(vec![b"def", b"_init"]));
        assert_eq!(required_needles(None, r"(foo)?barbaz", false), one(vec![b"barbaz"]));
        assert_eq!(required_needles(None, r"maskable", true), one(vec![b"able"]));
        assert_eq!(required_needles(None, r"[abc]xyz{2}", false), None);
        assert_eq!(required_needles(None, r"abcd{2,3}efgh", false), one(vec![b"abc", b"efgh"]));
        assert_eq!(required_needles(Some("你好"), "你好", true), one(vec!["你好".as_bytes()]));
        assert_eq!(required_needles(Some("übermath"), "übermath", true), one(vec![b"bermath"]));
        assert!(!caseless('\u{212A}') && !caseless('ſ') && caseless('你'));
    }
    #[test]
    fn query_sound() {
        let mut t = Trigrams::default();
        t.add("a", "Hello World");
        t.add("b", "hello there");
        t.add("a", "changed");
        let q = t.query(&[b"hello".to_vec()]).unwrap();
        assert!(q.contains("b") && !q.contains("a"));
        assert!(t.query(&[b"xx".to_vec()]).is_none());
    }
}
