//! The named nodes of a tree in source order with their parents: what the scope-aware passes (php.rs,
//! pyvalues.rs) walk. No recursion (a long concatenation is a very deep tree), no `Node::parent` (a walk
//! from the root each time).
use std::collections::HashMap;
use tree_sitter::Node;

pub const NONE: usize = usize::MAX;

pub struct Arena<'t> {
    pub n: Vec<Node<'t>>,
    /// parent index (NONE for the root)
    pub p: Vec<usize>,
    /// one past the last index of the node's subtree
    pub z: Vec<usize>,
    by_id: HashMap<usize, usize>,
}

impl<'t> Arena<'t> {
    pub fn new(root: Node<'t>) -> Self {
        let mut a = Arena { n: vec![], p: vec![], z: vec![], by_id: HashMap::new() };
        let mut open: Vec<usize> = Vec::new(); // NONE for an anonymous node on the path
        let mut cur = root.walk();
        loop {
            let node = cur.node();
            let parent = open.iter().rev().copied().find(|&i| i != NONE).unwrap_or(NONE);
            if node.is_named() {
                let i = a.n.len();
                a.n.push(node);
                a.p.push(parent);
                a.z.push(i + 1);
                a.by_id.insert(node.id(), i);
                open.push(i);
            } else {
                open.push(NONE);
            }
            if cur.goto_first_child() {
                continue;
            }
            loop {
                if let Some(i) = open.pop().filter(|&i| i != NONE) {
                    a.z[i] = a.n.len();
                }
                if cur.goto_next_sibling() {
                    break;
                }
                if !cur.goto_parent() {
                    return a;
                }
            }
        }
    }
    pub fn kind(&self, i: usize) -> &'static str {
        if i == NONE { "" } else { self.n[i].kind() }
    }
    pub fn parent_kind(&self, i: usize) -> &'static str {
        self.kind(self.p[i])
    }
    pub fn field(&self, i: usize, name: &str) -> Option<usize> {
        self.n[i].child_by_field_name(name).and_then(|c| self.by_id.get(&c.id()).copied())
    }
    pub fn children(&self, i: usize) -> Vec<usize> {
        let mut v = Vec::new();
        let mut c = i + 1;
        while c < self.z[i] {
            v.push(c);
            c = self.z[c];
        }
        v
    }
    /// `inner` is `outer` or inside it.
    pub fn within(&self, inner: usize, outer: usize) -> bool {
        outer <= inner && inner < self.z[outer]
    }
    /// The nearest proper ancestor whose kind `f` accepts.
    pub fn up(&self, i: usize, f: impl Fn(&str) -> bool) -> Option<usize> {
        let mut x = self.p[i];
        while x != NONE {
            if f(self.kind(x)) {
                return Some(x);
            }
            x = self.p[x];
        }
        None
    }
}

pub fn txt<'a>(n: Node, src: &'a [u8]) -> &'a str {
    std::str::from_utf8(&src[n.start_byte()..n.end_byte()]).unwrap_or("")
}
