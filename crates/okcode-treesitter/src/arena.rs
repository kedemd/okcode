//! The named nodes of a tree in source order with their parents: what the scope-aware passes (php.rs,
//! pyvalues.rs) walk. No recursion (a long concatenation is a very deep tree), no `Node::parent` (a walk
//! from the root each time).
use std::cell::RefCell;
use std::num::NonZeroU16;
use tree_sitter::Node;

pub const NONE: usize = usize::MAX;

pub struct Arena<'t> {
    pub n: Vec<Node<'t>>,
    /// each node's kind, read once
    k: Vec<&'static str>,
    /// each node's kind id (`Node::kind_id`)
    pub id: Vec<u16>,
    /// the field each node is in its parent's (0: none)
    pub f: Vec<u16>,
    /// parent index (NONE for the root)
    pub p: Vec<usize>,
    /// one past the last index of the node's subtree
    pub z: Vec<usize>,
    /// field name → the grammar's field id, looked up once per name
    fields: RefCell<Vec<(&'static str, Option<NonZeroU16>)>>,
}

impl<'t> Arena<'t> {
    pub fn new(root: Node<'t>) -> Self {
        let mut a = Arena { n: vec![], k: vec![], id: vec![], f: vec![], p: vec![], z: vec![], fields: RefCell::new(Vec::new()) };
        let mut open: Vec<usize> = Vec::new(); // NONE for an anonymous node on the path
        // kind id → kind name, read from the grammar once per kind (`Node::kind` is a C string → str each time)
        let mut names: Vec<&'static str> = vec![""; root.language().node_kind_count()];
        let mut cur = root.walk();
        loop {
            let node = cur.node();
            let parent = open.iter().rev().copied().find(|&i| i != NONE).unwrap_or(NONE);
            if node.is_named() {
                let i = a.n.len();
                a.n.push(node);
                let id = node.kind_id();
                let k = match names.get_mut(usize::from(id)) {
                    Some(k) if k.is_empty() => {
                        *k = node.kind();
                        *k
                    }
                    Some(k) => *k,
                    None => node.kind(), // ERROR
                };
                a.k.push(k);
                a.id.push(id);
                a.f.push(cur.field_id().map_or(0, |f| f.get()));
                a.p.push(parent);
                a.z.push(i + 1);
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
        if i == NONE { "" } else { self.k[i] }
    }
    pub fn parent_kind(&self, i: usize) -> &'static str {
        self.kind(self.p[i])
    }
    pub fn field(&self, i: usize, name: &'static str) -> Option<usize> {
        let id = {
            let mut f = self.fields.borrow_mut();
            match f.iter().find(|(n, _)| std::ptr::eq(*n, name) || *n == name) {
                Some(&(_, id)) => id,
                None => {
                    let id = self.n[i].language().field_id_for_name(name);
                    f.push((name, id));
                    id
                }
            }
        };
        // a field's node is a direct child: a named one is among `i`'s children here (an anonymous one is not
        // in the arena)
        let c = self.n[i].child_by_field_id(id?.get())?.id();
        let mut x = i + 1;
        while x < self.z[i] {
            if self.n[x].id() == c {
                return Some(x);
            }
            x = self.z[x];
        }
        None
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
