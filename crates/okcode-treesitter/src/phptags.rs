//! PHP's tags and imports queries (queries/php/{tags,tags.local,imports}.scm) as one direct pass over the arena
//! php.rs walks anyway, instead of two query cursors over the tree (which cost about as much as the parse).
//!
//! The result must be exactly what the query cursors give, in the same order (see pytags.rs for why and for how a
//! cursor orders its matches: by the node of the pattern's last step in source order, then outer root first, then
//! pattern order). Here two matches end on one node only for a method's name (upstream's `@definition.function`,
//! then the local `@definition.method`) and for a name in a class's `implements` list (the local `extends`
//! pattern, rooted at the class, before upstream's `implementation` rooted at the clause). An import with an
//! optional alias is one match either way (the cursor drops the shorter of two matches with one root).
//! A change to the .scm files has to change this file too: `tests/phptags.rs` holds the two to each other.
use crate::arena::{txt, Arena, NONE};
use crate::treesitter::{ImportCaps, TagCaps};
use std::sync::OnceLock;
use tree_sitter::Node;

struct Ids {
    name: u16,
    namespace_name: u16,
    qualified_name: u16,
    variable_name: u16,
    string: u16,
    string_content: u16,
    argument: u16,
    arguments: u16,
    namespace_definition: u16,
    interface_declaration: u16,
    trait_declaration: u16,
    class_declaration: u16,
    enum_declaration: u16,
    function_definition: u16,
    method_declaration: u16,
    class_interface_clause: u16,
    base_clause: u16,
    property_declaration: u16,
    property_element: u16,
    const_element: u16,
    object_creation_expression: u16,
    function_call_expression: u16,
    scoped_call_expression: u16,
    member_call_expression: u16,
    namespace_use_declaration: u16,
    namespace_use_clause: u16,
    namespace_use_group: u16,
    f_name: u16,
    f_function: u16,
    f_arguments: u16,
    f_prefix: u16,
    f_alias: u16,
}

fn ids() -> &'static Ids {
    static IDS: OnceLock<Ids> = OnceLock::new();
    IDS.get_or_init(|| {
        let lang: tree_sitter::Language = tree_sitter_php::LANGUAGE_PHP.into();
        let k = |n: &str| lang.id_for_node_kind(n, true);
        let f = |n: &str| lang.field_id_for_name(n).map_or(u16::MAX, |f| f.get());
        Ids {
            name: k("name"),
            namespace_name: k("namespace_name"),
            qualified_name: k("qualified_name"),
            variable_name: k("variable_name"),
            string: k("string"),
            string_content: k("string_content"),
            argument: k("argument"),
            arguments: k("arguments"),
            namespace_definition: k("namespace_definition"),
            interface_declaration: k("interface_declaration"),
            trait_declaration: k("trait_declaration"),
            class_declaration: k("class_declaration"),
            enum_declaration: k("enum_declaration"),
            function_definition: k("function_definition"),
            method_declaration: k("method_declaration"),
            class_interface_clause: k("class_interface_clause"),
            base_clause: k("base_clause"),
            property_declaration: k("property_declaration"),
            property_element: k("property_element"),
            const_element: k("const_element"),
            object_creation_expression: k("object_creation_expression"),
            function_call_expression: k("function_call_expression"),
            scoped_call_expression: k("scoped_call_expression"),
            member_call_expression: k("member_call_expression"),
            namespace_use_declaration: k("namespace_use_declaration"),
            namespace_use_clause: k("namespace_use_clause"),
            namespace_use_group: k("namespace_use_group"),
            f_name: f("name"),
            f_function: f("function"),
            f_arguments: f("arguments"),
            f_prefix: f("prefix"),
            f_alias: f("alias"),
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
    /// The first child of `i` that is a `kind` in field `field` (`None`: any field), among those before `before`.
    fn child(&self, i: usize, field: Option<u16>, kind: u16, before: usize) -> Option<usize> {
        if i == NONE {
            return None;
        }
        let mut c = i + 1;
        while c < self.a.z[i] && c < before {
            if self.a.id[c] == kind && field.is_none_or(|f| self.a.f[c] == f) {
                return Some(c);
            }
            c = self.a.z[c];
        }
        None
    }
    /// The first child of `i` that is a `kind` in field `field` (`None`: any field), after the child `after`.
    fn child_after(&self, i: usize, field: Option<u16>, kind: u16, after: usize) -> Option<usize> {
        if i == NONE || after == NONE {
            return None;
        }
        let mut c = self.a.z[after];
        while c < self.a.z[i] {
            if self.a.id[c] == kind && field.is_none_or(|f| self.a.f[c] == f) {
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
    /// `i` is its parent's last named child.
    fn last_named(&self, i: usize) -> bool {
        self.a.p[i] != NONE && self.a.z[i] == self.a.z[self.a.p[i]]
    }
    /// `name: (name) @of` of the class/interface declaration `decl` (before `before`).
    fn decl_name(&self, decl: usize, before: usize) -> Option<usize> {
        self.child(decl, Some(self.ids.f_name), self.ids.name, before)
    }
}

/// The tags query's matches (upstream tags.scm, then tags.local.scm), in the cursor's order.
pub fn tags<'t>(a: &Arena<'t>, src: &[u8]) -> Vec<TagCaps<'static, 't>> {
    let t = At { a, ids: ids() };
    let ids = t.ids;
    let mut out: Vec<TagCaps<'static, 't>> = Vec::new();
    let def = |out: &mut Vec<TagCaps<'static, 't>>, kind: &'static str, node: usize, name: usize| {
        out.push(TagCaps { def: Some((kind, t.node(node))), name: Some(t.node(name)), ..Default::default() });
    };
    let rf = |out: &mut Vec<TagCaps<'static, 't>>, kind: &'static str, node: usize, name: usize| {
        out.push(TagCaps { rf: Some((kind, t.node(node))), name: Some(t.node(name)), ..Default::default() });
    };
    // (DECL name: (name) @of (CLAUSE [(name) @reference.extends (qualified_name (name) @reference.extends .)])) for a
    // name `x` directly in `clause`: the class_declaration/base_clause, class_declaration/class_interface_clause and
    // interface_declaration/base_clause patterns
    let extends = |out: &mut Vec<TagCaps<'static, 't>>, x: usize, clause: usize| {
        let decl = t.parent(clause);
        let ok = if t.is(clause, ids.base_clause) {
            t.is(decl, ids.class_declaration) || t.is(decl, ids.interface_declaration)
        } else {
            t.is(clause, ids.class_interface_clause) && t.is(decl, ids.class_declaration)
        };
        // `ok` first: in a recovered tree the clause's parent can be missing (`decl` NONE: a name under the root)
        if let Some(of) = ok.then(|| t.decl_name(decl, clause)).flatten() {
            out.push(TagCaps { rf: Some(("extends", t.node(x))), of: Some(t.node(of)), ..Default::default() });
        }
    };
    for x in 0..a.n.len() {
        let (kind, field, p) = (a.id[x], a.f[x], a.p[x]);
        if p == NONE {
            continue;
        }
        let pk = a.id[p];
        if kind == ids.name {
            let named = field == ids.f_name;
            if named && (pk == ids.interface_declaration || pk == ids.trait_declaration) {
                def(&mut out, "interface", p, x);
            } else if named && pk == ids.class_declaration {
                def(&mut out, "class", p, x);
            } else if named && pk == ids.function_definition {
                def(&mut out, "function", p, x);
            } else if named && pk == ids.method_declaration {
                def(&mut out, "function", p, x);
                def(&mut out, "method", p, x);
            } else if named && pk == ids.enum_declaration {
                def(&mut out, "enum", p, x);
            } else if named && (pk == ids.scoped_call_expression || pk == ids.member_call_expression) {
                rf(&mut out, "call", p, x);
            } else if field == ids.f_function && pk == ids.function_call_expression {
                // (function_call_expression function: (name) @name) @reference.call
                rf(&mut out, "call", p, x);
            } else if pk == ids.const_element {
                // (const_element . (name) @name) @definition.constant
                if t.first_named(x) {
                    def(&mut out, "constant", p, x);
                }
            } else if pk == ids.class_interface_clause {
                extends(&mut out, x, p);
                // (class_interface_clause [(name) (qualified_name)] @name) @reference.implementation
                rf(&mut out, "implementation", p, x);
            } else if pk == ids.base_clause {
                extends(&mut out, x, p);
            } else if pk == ids.qualified_name {
                let pp = t.parent(p);
                if t.is(pp, ids.object_creation_expression) {
                    // (object_creation_expression [(qualified_name (name) @name) …]) @reference.class
                    rf(&mut out, "class", pp, x);
                } else if t.is(pp, ids.function_call_expression) && a.f[p] == ids.f_function {
                    // (function_call_expression function: [(qualified_name (name) @name) …]) @reference.call
                    rf(&mut out, "call", pp, x);
                } else if t.last_named(x) {
                    extends(&mut out, x, pp);
                }
            } else if pk == ids.variable_name {
                let pp = t.parent(p);
                if t.is(pp, ids.property_element) && t.is(t.parent(pp), ids.property_declaration) {
                    // (property_declaration (property_element (variable_name (name) @name))) @definition.field
                    def(&mut out, "field", t.parent(pp), x);
                } else if t.is(pp, ids.object_creation_expression) {
                    // (object_creation_expression [… (variable_name (name) @name)]) @reference.class
                    rf(&mut out, "class", pp, x);
                } else if t.is(pp, ids.function_call_expression) && a.f[p] == ids.f_function {
                    // (function_call_expression function: [… (variable_name (name)) @name]) @reference.call
                    rf(&mut out, "call", pp, p);
                }
            }
        } else if kind == ids.namespace_name {
            // (namespace_definition name: (namespace_name) @name) @definition.module
            if field == ids.f_name && pk == ids.namespace_definition {
                def(&mut out, "module", p, x);
            }
        } else if kind == ids.qualified_name {
            if pk == ids.class_interface_clause {
                rf(&mut out, "implementation", p, x);
            }
        } else if kind == ids.string_content && pk == ids.string {
            // ((function_call_expression function: (name) @_fn arguments: (arguments . (argument (string
            //   (string_content) @name)))) @definition.constant (#eq? @_fn "define"))
            let arg = t.parent(p);
            let args = t.parent(arg);
            let call = t.parent(args);
            if t.is(arg, ids.argument) && t.is(args, ids.arguments) && t.first_named(arg) && a.f[args] == ids.f_arguments && t.is(call, ids.function_call_expression) {
                if t.child(call, Some(ids.f_function), ids.name, args).is_some_and(|f| txt(t.node(f), src) == "define") {
                    def(&mut out, "constant", call, x);
                }
            }
        }
    }
    out
}

/// The imports query's matches, in the cursor's order.
pub fn imports<'t>(a: &Arena<'t>) -> Vec<ImportCaps<'static, 't>> {
    let t = At { a, ids: ids() };
    let ids = t.ids;
    let mut out: Vec<ImportCaps<'static, 't>> = Vec::new();
    for x in 0..a.n.len() {
        if a.id[x] != ids.namespace_use_clause {
            continue;
        }
        let p = a.p[x];
        let first = x + 1;
        let (stmt, source, imported) = if t.is(p, ids.namespace_use_declaration) {
            let q = t.child(x, None, ids.qualified_name, a.z[x]);
            if let Some(q) = q {
                // (namespace_use_declaration (namespace_use_clause (qualified_name prefix: (namespace_name) @import.source
                //   (name) @import.importedName) alias: (name)? @import.name)) @import.stmt
                let Some(prefix) = t.child(q, Some(ids.f_prefix), ids.namespace_name, a.z[q]) else { continue };
                let Some(name) = t.child_after(q, None, ids.name, prefix) else { continue };
                (p, Some(prefix), name)
            } else if first < a.z[x] && a.id[first] == ids.name {
                // (namespace_use_declaration (namespace_use_clause . (name) @import.importedName alias: (name)? @import.name))
                (p, None, first)
            } else {
                continue;
            }
        } else if t.is(p, ids.namespace_use_group) && t.is(t.parent(p), ids.namespace_use_declaration) {
            // (namespace_use_declaration (namespace_name) @import.source (namespace_use_group (namespace_use_clause
            //   . (name) @import.importedName alias: (name)? @import.name))) @import.stmt
            let decl = t.parent(p);
            let Some(prefix) = t.child(decl, None, ids.namespace_name, p) else { continue };
            if !(first < a.z[x] && a.id[first] == ids.name) {
                continue;
            }
            (decl, Some(prefix), first)
        } else {
            continue;
        };
        let alias = t.child_after(x, Some(ids.f_alias), ids.name, imported);
        out.push(ImportCaps { stmt: (t.node(stmt), "import"), source: source.map(|s| t.node(s)), local: alias.map(|l| t.node(l)), imported: Some(t.node(imported)) });
    }
    out
}
