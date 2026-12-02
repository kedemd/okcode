//! Python's tags and imports queries (queries/python/{tags,tags.local,imports}.scm) as one direct pass over the
//! arena, instead of two query cursors over the tree (which cost more than the parse that built it).
//!
//! The result must be exactly what the query cursors give, in the same order: build_symbols keeps the first of
//! two references over one node and lists references in match order. A cursor reports a match when it enters
//! the node of the pattern's last step, so matches come in source (pre-)order of those nodes; matches that end on
//! the same node come in the order of their root (outer first), then of their pattern in the query text. In
//! these patterns that only happens for `x = Foo()` (the `bind` before the call of `Foo`) and for `a.f()` (the
//! upstream call before the local one with the receiver). Every pattern here ends on a named node, and the
//! anchored `.` (first statement of a body) counts named children, comments included, as the cursor does.
//! A change to the .scm files has to change this file too: `tests/pytags.rs` holds the two to each other.
use crate::arena::{Arena, NONE};
use crate::treesitter::{ImportCaps, TagCaps};
use std::sync::OnceLock;
use tree_sitter::Node;

struct Ids {
    identifier: u16,
    string: u16,
    dotted_name: u16,
    wildcard_import: u16,
    error: u16,
    module: u16,
    expression_statement: u16,
    assignment: u16,
    class_definition: u16,
    function_definition: u16,
    call: u16,
    attribute: u16,
    block: u16,
    argument_list: u16,
    aliased_import: u16,
    import_statement: u16,
    import_from_statement: u16,
    f_left: u16,
    f_right: u16,
    f_name: u16,
    f_function: u16,
    f_attribute: u16,
    f_object: u16,
    f_body: u16,
    f_superclasses: u16,
    f_alias: u16,
    f_module_name: u16,
}

fn ids() -> &'static Ids {
    static IDS: OnceLock<Ids> = OnceLock::new();
    IDS.get_or_init(|| {
        let lang: tree_sitter::Language = tree_sitter_python::LANGUAGE.into();
        let k = |n: &str| lang.id_for_node_kind(n, true);
        let f = |n: &str| lang.field_id_for_name(n).map_or(u16::MAX, |f| f.get());
        Ids {
            identifier: k("identifier"),
            string: k("string"),
            dotted_name: k("dotted_name"),
            wildcard_import: k("wildcard_import"),
            error: k("ERROR"),
            module: k("module"),
            expression_statement: k("expression_statement"),
            assignment: k("assignment"),
            class_definition: k("class_definition"),
            function_definition: k("function_definition"),
            call: k("call"),
            attribute: k("attribute"),
            block: k("block"),
            argument_list: k("argument_list"),
            aliased_import: k("aliased_import"),
            import_statement: k("import_statement"),
            import_from_statement: k("import_from_statement"),
            f_left: f("left"),
            f_right: f("right"),
            f_name: f("name"),
            f_function: f("function"),
            f_attribute: f("attribute"),
            f_object: f("object"),
            f_body: f("body"),
            f_superclasses: f("superclasses"),
            f_alias: f("alias"),
            f_module_name: f("module_name"),
        }
    })
}

struct At<'a, 't> {
    a: &'a Arena<'t>,
    ids: &'static Ids,
}

impl<'t> At<'_, 't> {
    fn is(&self, i: usize, kind: u16) -> bool {
        i != NONE && self.a.id[i] == kind
    }
    fn parent(&self, i: usize) -> usize {
        if i == NONE { NONE } else { self.a.p[i] }
    }
    fn node(&self, i: usize) -> Node<'t> {
        self.a.n[i]
    }
    /// The first child of `i` in field `field` that is a `kind` (the children before `before` only).
    fn child(&self, i: usize, field: u16, kind: Option<u16>, before: usize) -> Option<usize> {
        if i == NONE {
            return None;
        }
        let mut c = i + 1;
        while c < self.a.z[i] && c < before {
            if self.a.f[c] == field && kind.is_none_or(|k| self.a.id[c] == k) {
                return Some(c);
            }
            c = self.a.z[c];
        }
        None
    }
    /// `i` is its parent's first named child.
    fn first_named(&self, i: usize) -> bool {
        self.a.p[i] != NONE && self.a.p[i] + 1 == i
    }
    /// `module_name: (_) @import.source` of an import_from_statement: a named node that is not an ERROR.
    fn module_name(&self, stmt: usize, before: usize) -> Option<usize> {
        self.child(stmt, self.ids.f_module_name, None, before).filter(|&m| self.a.id[m] != self.ids.error)
    }
}

/// The tags query's matches (upstream tags.scm, then tags.local.scm), in the cursor's order.
pub fn tags<'t>(a: &Arena<'t>) -> Vec<TagCaps<'static, 't>> {
    let t = At { a, ids: ids() };
    let ids = t.ids;
    let mut out: Vec<TagCaps<'static, 't>> = Vec::new();
    for x in 0..a.n.len() {
        let (kind, field, p) = (a.id[x], a.f[x], a.p[x]);
        if kind == ids.string {
            // (class_definition / function_definition body: (block . (expression_statement (string) @doc)))
            let block = t.parent(p);
            if t.is(p, ids.expression_statement) && t.is(block, ids.block) && t.first_named(p) && a.f[block] == ids.f_body {
                let def = t.parent(block);
                if t.is(def, ids.class_definition) || t.is(def, ids.function_definition) {
                    out.push(TagCaps { docs: vec![t.node(x)], ..Default::default() });
                }
            }
            continue;
        }
        if kind != ids.identifier || p == NONE {
            continue;
        }
        let pk = a.id[p];
        // (module (expression_statement (assignment left: (identifier) @name) @definition.constant))
        if field == ids.f_left && pk == ids.assignment {
            let st = t.parent(p);
            if t.is(st, ids.expression_statement) && t.is(t.parent(st), ids.module) {
                out.push(TagCaps { def: Some(("constant", t.node(p))), name: Some(t.node(x)), ..Default::default() });
            }
            continue;
        }
        if field == ids.f_name && (pk == ids.class_definition || pk == ids.function_definition) {
            let k = if pk == ids.class_definition { "class" } else { "function" };
            out.push(TagCaps { def: Some((k, t.node(p))), name: Some(t.node(x)), ..Default::default() });
            continue;
        }
        if field == ids.f_function && pk == ids.call {
            // (assignment left: (identifier) @name right: (call function: (identifier) @of)) @reference.bind — its
            // root is outside the call's, so it comes first
            let asg = t.parent(p);
            if a.f[p] == ids.f_right && t.is(asg, ids.assignment) {
                if let Some(l) = t.child(asg, ids.f_left, Some(ids.identifier), p) {
                    out.push(TagCaps { rf: Some(("bind", t.node(asg))), name: Some(t.node(l)), of: Some(t.node(x)), ..Default::default() });
                }
            }
            // (call function: (identifier) @name) @reference.call
            out.push(TagCaps { rf: Some(("call", t.node(p))), name: Some(t.node(x)), ..Default::default() });
            continue;
        }
        if field == ids.f_attribute && pk == ids.attribute {
            let recv = t.child(p, ids.f_object, Some(ids.identifier), x);
            let pp = t.parent(p);
            if a.f[p] == ids.f_function && t.is(pp, ids.call) {
                // (call function: (attribute attribute: (identifier) @name)) @reference.call, then the local
                // pattern with the receiver
                out.push(TagCaps { rf: Some(("call", t.node(pp))), name: Some(t.node(x)), ..Default::default() });
                if let Some(r) = recv {
                    out.push(TagCaps { rf: Some(("call", t.node(pp))), name: Some(t.node(x)), recv: Some(t.node(r)), ..Default::default() });
                }
            } else if let (Some(r), true) = (recv, t.is(pp, ids.argument_list)) {
                // (class_definition name: (identifier) @of superclasses: (argument_list
                //   (attribute object: (identifier) @recv attribute: (identifier) @name) @reference.extends))
                if let Some(of) = superclass_of(&t, pp) {
                    out.push(TagCaps { rf: Some(("extends", t.node(p))), name: Some(t.node(x)), recv: Some(t.node(r)), of: Some(t.node(of)), ..Default::default() });
                }
            }
            continue;
        }
        if pk == ids.argument_list {
            // (class_definition name: (identifier) @of superclasses: (argument_list (identifier) @reference.extends))
            if let Some(of) = superclass_of(&t, p) {
                out.push(TagCaps { rf: Some(("extends", t.node(x))), of: Some(t.node(of)), ..Default::default() });
            }
        }
    }
    out
}

/// The class name of the class_definition whose `superclasses:` is the argument_list `args`.
fn superclass_of(t: &At, args: usize) -> Option<usize> {
    let class = t.parent(args);
    if t.a.f[args] != t.ids.f_superclasses || !t.is(class, t.ids.class_definition) {
        return None;
    }
    t.child(class, t.ids.f_name, Some(t.ids.identifier), args)
}

/// The imports query's matches, in the cursor's order.
pub fn imports<'t>(a: &Arena<'t>) -> Vec<ImportCaps<'static, 't>> {
    let t = At { a, ids: ids() };
    let ids = t.ids;
    let mut out: Vec<ImportCaps<'static, 't>> = Vec::new();
    for x in 0..a.n.len() {
        let (kind, field, p) = (a.id[x], a.f[x], a.p[x]);
        if p == NONE {
            continue;
        }
        let pk = a.id[p];
        if kind == ids.dotted_name && field == ids.f_name {
            if pk == ids.import_statement {
                // (import_statement name: (dotted_name) @modimport.source) @modimport.stmt
                out.push(ImportCaps { stmt: (t.node(p), "modimport"), source: Some(t.node(x)), local: None, imported: None });
            } else if pk == ids.import_from_statement {
                // (import_from_statement module_name: (_) @import.source name: (dotted_name) @import.name) @import.stmt
                if let Some(m) = t.module_name(p, x) {
                    out.push(ImportCaps { stmt: (t.node(p), "import"), source: Some(t.node(m)), local: Some(t.node(x)), imported: None });
                }
            }
        } else if kind == ids.identifier && field == ids.f_alias && pk == ids.aliased_import && a.f[p] == ids.f_name {
            // name: (aliased_import name: (dotted_name) @X.importedName/@modimport.source alias: (identifier) @X.name)
            let Some(dn) = t.child(p, ids.f_name, Some(ids.dotted_name), x) else { continue };
            let stmt = t.parent(p);
            if t.is(stmt, ids.import_statement) {
                out.push(ImportCaps { stmt: (t.node(stmt), "modimport"), source: Some(t.node(dn)), local: Some(t.node(x)), imported: None });
            } else if t.is(stmt, ids.import_from_statement) {
                if let Some(m) = t.module_name(stmt, p) {
                    out.push(ImportCaps { stmt: (t.node(stmt), "import"), source: Some(t.node(m)), local: Some(t.node(x)), imported: Some(t.node(dn)) });
                }
            }
        } else if kind == ids.wildcard_import && pk == ids.import_from_statement {
            // (import_from_statement module_name: (_) @import.source (wildcard_import)) @import.stmt
            if let Some(m) = t.module_name(p, x) {
                out.push(ImportCaps { stmt: (t.node(p), "import"), source: Some(t.node(m)), local: None, imported: None });
            }
        }
    }
    out
}
