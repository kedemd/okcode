//! TypeScript's and TSX's tags and imports queries (queries/typescript/{tags,tags.upstream-js,tags.local,tags.tsx,
//! imports}.scm) as one direct pass over the arena, instead of one query cursor with ~50 patterns over the tree.
//!
//! The result must be exactly what the cursor gives, in the same order (build_symbols keeps the first of two
//! references over one node, the first doc of a definition, and lists references in match order). How the cursor
//! orders matches (tree-sitter 0.25 query.c): a match is reported when the cursor enters the node of the pattern's
//! last step, so matches come in source (pre-)order of those nodes. Matches that end on one node come in the order
//! of the cursor's state list: by the depth of the pattern's root (outer first), then by pattern index (`P`
//! below), then, for one pattern and root, in the order of the nodes that differ (the state that takes a node is
//! kept before the copy that skips it). Every last step here is a named node, so the arena (named nodes only)
//! visits every node a match can end on; each node's matches are collected with (root, pattern) and sorted.
//! No pattern here can leave a finished match waiting for a longer one (the cursor's "deferred" matches, which
//! would come out when it leaves the root's parent): no quantifier or optional comes after a pattern's last
//! capture.
//!
//! The upstream `( (comment)* @doc . (X) )` patterns: a state starts at every comment (not inside an ERROR node:
//! these patterns have siblings at the root, so they are not "rooted") and one at every X. A comment state repeats
//! only on the immediately next sibling (anonymous nodes count: a `;` between two comments ends the run); the step
//! to X is anchored, which skips anonymous nodes but no named one. Of the states that reach X, the one with the
//! most comments drops the others (longest match, same step). So X gets the run of comments that ends at its
//! previous named sibling, each one directly after the one before it; none in an ERROR node. Every X here is a
//! "rooted" start (its alternatives end in dead-end steps), so X itself still matches inside an ERROR node.
//!
//! Predicates: `#not-eq? @name "constructor"`, `#not-match? @name "^(require)$"`, `#match? @name "^[A-Z]"`,
//! `#eq? @_require "require"` drop the match (the Rust binding filters after the cursor; the dropped state took
//! part in the longest-match rule like any other, which changes nothing here). `#strip!`/`#select-adjacent!`
//! are not evaluated (treesitter.rs).
//!
//! A change to the .scm files has to change this file too: `tests/tstags.rs` holds the two to each other (it also
//! pins the pattern counts below).
use crate::arena::{Arena, NONE};
use crate::treesitter::{ImportCaps, TagCaps};
use std::sync::OnceLock;
use tree_sitter::Node;

/// Pattern indexes in the combined tags query (tags.scm, then tags.upstream-js.scm, tags.local.scm, tags.tsx.scm).
mod p {
    // tags.scm
    pub const FUNCTION_SIGNATURE: u8 = 0;
    pub const METHOD_SIGNATURE: u8 = 1;
    pub const ABSTRACT_METHOD_SIGNATURE: u8 = 2;
    pub const ABSTRACT_CLASS: u8 = 3;
    pub const MODULE: u8 = 4;
    pub const INTERFACE: u8 = 5;
    pub const TYPE_ANNOTATION: u8 = 6;
    pub const NEW_IDENTIFIER: u8 = 7;
    // tags.upstream-js.scm
    pub const DOC_METHOD: u8 = 8;
    pub const DOC_CLASS: u8 = 9;
    pub const DOC_FUNCTION: u8 = 10;
    pub const DOC_LEXICAL: u8 = 11;
    pub const DOC_VARIABLE: u8 = 12;
    pub const ASSIGN_FUNCTION: u8 = 13;
    pub const PAIR_FUNCTION: u8 = 14;
    pub const CALL: u8 = 15;
    pub const MEMBER_CALL: u8 = 16;
    pub const NEW_ANY: u8 = 17;
    pub const EXPORT_CONSTANT: u8 = 18;
    // tags.local.scm
    pub const CLASS: u8 = 19;
    pub const FUNCTION: u8 = 20;
    pub const METHOD: u8 = 21;
    pub const TYPE_ALIAS: u8 = 22;
    pub const ENUM: u8 = 23;
    pub const TOP_LEXICAL: u8 = 24;
    pub const TOP_VARIABLE: u8 = 25;
    pub const TOP_EXPORT_LEXICAL: u8 = 26;
    pub const TOP_EXPORT_VARIABLE: u8 = 27;
    pub const DECLARATOR_FUNCTION: u8 = 28;
    pub const MEMBER_CALL_RECV: u8 = 29;
    pub const DECLARATOR_BIND: u8 = 30;
    pub const ASSIGN_BIND: u8 = 31;
    pub const CLASS_EXTENDS: u8 = 32;
    pub const CLASS_IMPLEMENTS: u8 = 33;
    pub const ABSTRACT_EXTENDS: u8 = 34;
    pub const ABSTRACT_IMPLEMENTS: u8 = 35;
    pub const INTERFACE_EXTENDS: u8 = 36;
    // tags.tsx.scm
    pub const JSX_OPENING: u8 = 37;
    pub const JSX_SELF_CLOSING: u8 = 38;
}

/// How many patterns the tags query has (tests/tstags.rs checks it against the compiled query).
#[doc(hidden)]
pub const TAG_PATTERNS: [usize; 2] = [37, 39];
/// How many patterns the imports query has.
#[doc(hidden)]
pub const IMPORT_PATTERNS: usize = 11;

struct Ids {
    tsx: bool,
    error: u16,
    comment: u16,
    identifier: u16,
    property_identifier: u16,
    type_identifier: u16,
    function_signature: u16,
    method_signature: u16,
    abstract_method_signature: u16,
    abstract_class_declaration: u16,
    module: u16,
    interface_declaration: u16,
    type_annotation: u16,
    new_expression: u16,
    method_definition: u16,
    class: u16,
    class_declaration: u16,
    function_expression: u16,
    function_declaration: u16,
    generator_function: u16,
    generator_function_declaration: u16,
    lexical_declaration: u16,
    variable_declaration: u16,
    variable_declarator: u16,
    arrow_function: u16,
    assignment_expression: u16,
    member_expression: u16,
    pair: u16,
    call_expression: u16,
    export_statement: u16,
    program: u16,
    number: u16,
    string: u16,
    undefined: u16,
    null: u16,
    binary_expression: u16,
    type_alias_declaration: u16,
    enum_declaration: u16,
    this: u16,
    class_heritage: u16,
    extends_clause: u16,
    implements_clause: u16,
    generic_type: u16,
    extends_type_clause: u16,
    jsx_opening_element: u16,
    jsx_self_closing_element: u16,
    import_statement: u16,
    import_clause: u16,
    named_imports: u16,
    import_specifier: u16,
    namespace_import: u16,
    string_fragment: u16,
    export_clause: u16,
    export_specifier: u16,
    arguments: u16,
    object_pattern: u16,
    shorthand_property_identifier_pattern: u16,
    pair_pattern: u16,
    expression_statement: u16,
    f_name: u16,
    f_constructor: u16,
    f_function: u16,
    f_arguments: u16,
    f_value: u16,
    f_right: u16,
    f_left: u16,
    f_key: u16,
    f_object: u16,
    f_property: u16,
    f_declaration: u16,
    f_source: u16,
    f_alias: u16,
}

fn ids(tsx: bool) -> &'static Ids {
    static IDS: [OnceLock<Ids>; 2] = [OnceLock::new(), OnceLock::new()];
    IDS[usize::from(tsx)].get_or_init(|| {
        let lang: tree_sitter::Language =
            if tsx { tree_sitter_typescript::LANGUAGE_TSX.into() } else { tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into() };
        // a kind the grammar does not have (jsx_* in typescript) gets an id no node has
        let k = |n: &str| match lang.id_for_node_kind(n, true) {
            0 => u16::MAX - 1,
            id => id,
        };
        let f = |n: &str| lang.field_id_for_name(n).map_or(u16::MAX, |f| f.get());
        Ids {
            tsx,
            error: u16::MAX,
            comment: k("comment"),
            identifier: k("identifier"),
            property_identifier: k("property_identifier"),
            type_identifier: k("type_identifier"),
            function_signature: k("function_signature"),
            method_signature: k("method_signature"),
            abstract_method_signature: k("abstract_method_signature"),
            abstract_class_declaration: k("abstract_class_declaration"),
            module: k("module"),
            interface_declaration: k("interface_declaration"),
            type_annotation: k("type_annotation"),
            new_expression: k("new_expression"),
            method_definition: k("method_definition"),
            class: k("class"),
            class_declaration: k("class_declaration"),
            function_expression: k("function_expression"),
            function_declaration: k("function_declaration"),
            generator_function: k("generator_function"),
            generator_function_declaration: k("generator_function_declaration"),
            lexical_declaration: k("lexical_declaration"),
            variable_declaration: k("variable_declaration"),
            variable_declarator: k("variable_declarator"),
            arrow_function: k("arrow_function"),
            assignment_expression: k("assignment_expression"),
            member_expression: k("member_expression"),
            pair: k("pair"),
            call_expression: k("call_expression"),
            export_statement: k("export_statement"),
            program: k("program"),
            number: k("number"),
            string: k("string"),
            undefined: k("undefined"),
            null: k("null"),
            binary_expression: k("binary_expression"),
            type_alias_declaration: k("type_alias_declaration"),
            enum_declaration: k("enum_declaration"),
            this: k("this"),
            class_heritage: k("class_heritage"),
            extends_clause: k("extends_clause"),
            implements_clause: k("implements_clause"),
            generic_type: k("generic_type"),
            extends_type_clause: k("extends_type_clause"),
            jsx_opening_element: k("jsx_opening_element"),
            jsx_self_closing_element: k("jsx_self_closing_element"),
            import_statement: k("import_statement"),
            import_clause: k("import_clause"),
            named_imports: k("named_imports"),
            import_specifier: k("import_specifier"),
            namespace_import: k("namespace_import"),
            string_fragment: k("string_fragment"),
            export_clause: k("export_clause"),
            export_specifier: k("export_specifier"),
            arguments: k("arguments"),
            object_pattern: k("object_pattern"),
            shorthand_property_identifier_pattern: k("shorthand_property_identifier_pattern"),
            pair_pattern: k("pair_pattern"),
            expression_statement: k("expression_statement"),
            f_name: f("name"),
            f_constructor: f("constructor"),
            f_function: f("function"),
            f_arguments: f("arguments"),
            f_value: f("value"),
            f_right: f("right"),
            f_left: f("left"),
            f_key: f("key"),
            f_object: f("object"),
            f_property: f("property"),
            f_declaration: f("declaration"),
            f_source: f("source"),
            f_alias: f("alias"),
        }
    })
}

struct At<'a, 't> {
    a: &'a Arena<'t>,
    src: &'a [u8],
    ids: &'static Ids,
}

impl<'t> At<'_, 't> {
    fn id(&self, i: usize) -> u16 {
        if i == NONE { 0 } else { self.a.id[i] }
    }
    fn parent(&self, i: usize) -> usize {
        if i == NONE { NONE } else { self.a.p[i] }
    }
    fn node(&self, i: usize) -> Node<'t> {
        self.a.n[i]
    }
    fn text(&self, i: usize) -> &[u8] {
        let n = self.a.n[i];
        &self.src[n.start_byte()..n.end_byte()]
    }
    /// The first child of `i` in field `field` (a query step `field: (kind)` takes the first one; no field here
    /// has two children of the kinds asked for).
    fn field(&self, i: usize, field: u16) -> usize {
        if i == NONE {
            return NONE;
        }
        let mut c = i + 1;
        while c < self.a.z[i] {
            if self.a.f[c] == field {
                return c;
            }
            c = self.a.z[c];
        }
        NONE
    }
    /// `field(i, field)` when it is a `kind`.
    fn field_is(&self, i: usize, field: u16, kind: u16) -> usize {
        let c = self.field(i, field);
        if self.id(c) == kind { c } else { NONE }
    }
    fn children(&self, i: usize) -> impl Iterator<Item = usize> + '_ {
        let end = if i == NONE { 0 } else { self.a.z[i] };
        std::iter::successors(Some(i.wrapping_add(1)).filter(|&c| c < end), move |&c| Some(self.a.z[c]).filter(|&n| n < end))
    }
    /// The named sibling before `i` (NONE: `i` is its parent's first named child).
    fn prev_named(&self, i: usize) -> usize {
        let p = self.a.p[i];
        if p == NONE || p + 1 == i {
            return NONE;
        }
        // i - 1 is the last node of the previous sibling's subtree
        let mut y = i - 1;
        while self.a.p[y] != p {
            y = self.a.p[y];
        }
        y
    }
    /// The comments an upstream `( (comment)* @doc . (X) )` pattern captures for `x` (see the module doc).
    fn docs(&self, x: usize) -> Vec<Node<'t>> {
        let mut docs = Vec::new();
        if self.id(self.a.p[x]) == self.ids.error {
            return docs;
        }
        let mut c = self.prev_named(x);
        while c != NONE && self.a.id[c] == self.ids.comment {
            docs.push(self.node(c));
            // the run goes on only through a comment directly before this one (no anonymous node between)
            if !self.node(c).prev_sibling().is_some_and(|s| s.kind_id() == self.ids.comment) {
                break;
            }
            c = self.prev_named(c);
        }
        docs.reverse();
        docs
    }
    fn is_fn_value(&self, i: usize) -> bool {
        let k = self.id(i);
        k == self.ids.arrow_function || k == self.ids.function_expression
    }
}

/// The tags and imports queries' matches, each in the cursor's order.
pub fn tags_and_imports<'t>(a: &Arena<'t>, src: &[u8], tsx: bool) -> (Vec<TagCaps<'static, 't>>, Vec<ImportCaps<'static, 't>>) {
    let t = At { a, src, ids: ids(tsx) };
    let mut tags: Vec<TagCaps<'static, 't>> = Vec::new();
    let mut imports: Vec<ImportCaps<'static, 't>> = Vec::new();
    // one node's matches: (root, pattern, match)
    let mut here: Vec<(usize, u8, TagCaps<'static, 't>)> = Vec::new();
    for x in 0..a.n.len() {
        let p = a.p[x];
        if p == NONE {
            continue;
        }
        tags_at(&t, x, p, &mut here);
        if here.len() > 1 {
            here.sort_by_key(|m| (m.0, m.1));
        }
        tags.extend(here.drain(..).map(|m| m.2));
        if a.id[x] == t.ids.string_fragment {
            imports_at(&t, x, p, &mut imports);
        }
    }
    (tags, imports)
}

fn def<'t>(kind: &'static str, node: Node<'t>, name: Node<'t>) -> TagCaps<'static, 't> {
    TagCaps { def: Some((kind, node)), name: Some(name), ..Default::default() }
}
fn rf<'t>(kind: &'static str, node: Node<'t>, name: Option<Node<'t>>) -> TagCaps<'static, 't> {
    TagCaps { rf: Some((kind, node)), name, ..Default::default() }
}

/// The tags matches that end on `x` (parent `p`), unordered.
fn tags_at<'t>(t: &At<'_, 't>, x: usize, p: usize, out: &mut Vec<(usize, u8, TagCaps<'static, 't>)>) {
    let (a, ids) = (t.a, t.ids);
    let (k, f, pk) = (a.id[x], a.f[x], a.id[p]);
    let n = t.node(x);
    if f == ids.f_name {
        if k == ids.identifier {
            if pk == ids.function_signature {
                out.push((p, p::FUNCTION_SIGNATURE, def("function", t.node(p), n)));
            } else if pk == ids.module {
                out.push((p, p::MODULE, def("module", t.node(p), n)));
            } else if pk == ids.function_declaration
                || pk == ids.function_expression
                || pk == ids.generator_function
                || pk == ids.generator_function_declaration
            {
                out.push((p, p::DOC_FUNCTION, TagCaps { docs: t.docs(p), ..def("function", t.node(p), n) }));
                if pk == ids.function_declaration {
                    out.push((p, p::FUNCTION, def("function", t.node(p), n)));
                }
            } else if pk == ids.enum_declaration {
                out.push((p, p::ENUM, def("enum", t.node(p), n)));
            } else if pk == ids.variable_declarator {
                // (program (lexical_declaration|variable_declaration (variable_declarator name: (identifier) @name)
                // @definition.constant)), also inside an export_statement's `declaration:`
                let decl = t.parent(p);
                let dk = t.id(decl);
                let lexical = dk == ids.lexical_declaration;
                if lexical || dk == ids.variable_declaration {
                    let up = t.parent(decl);
                    if t.id(up) == ids.program {
                        out.push((up, if lexical { p::TOP_LEXICAL } else { p::TOP_VARIABLE }, def("constant", t.node(p), n)));
                    } else if t.id(up) == ids.export_statement && a.f[decl] == ids.f_declaration && t.id(t.parent(up)) == ids.program {
                        let pat = if lexical { p::TOP_EXPORT_LEXICAL } else { p::TOP_EXPORT_VARIABLE };
                        out.push((t.parent(up), pat, def("constant", t.node(p), n)));
                    }
                }
            } else if ids.tsx && (pk == ids.jsx_opening_element || pk == ids.jsx_self_closing_element) {
                if t.text(x).first().is_some_and(|c| c.is_ascii_uppercase()) {
                    let pat = if pk == ids.jsx_opening_element { p::JSX_OPENING } else { p::JSX_SELF_CLOSING };
                    out.push((p, pat, rf("call", t.node(p), Some(n))));
                }
            }
        } else if k == ids.property_identifier {
            if pk == ids.method_signature {
                out.push((p, p::METHOD_SIGNATURE, def("method", t.node(p), n)));
            } else if pk == ids.abstract_method_signature {
                out.push((p, p::ABSTRACT_METHOD_SIGNATURE, def("method", t.node(p), n)));
            } else if pk == ids.method_definition {
                if t.text(x) != b"constructor" {
                    out.push((p, p::DOC_METHOD, TagCaps { docs: t.docs(p), ..def("method", t.node(p), n) }));
                }
                out.push((p, p::METHOD, def("method", t.node(p), n)));
            }
        } else if k == ids.type_identifier {
            if pk == ids.abstract_class_declaration {
                out.push((p, p::ABSTRACT_CLASS, def("class", t.node(p), n)));
            } else if pk == ids.interface_declaration {
                out.push((p, p::INTERFACE, def("interface", t.node(p), n)));
            } else if pk == ids.type_alias_declaration {
                out.push((p, p::TYPE_ALIAS, def("type", t.node(p), n)));
            } else if pk == ids.generic_type {
                // `implements I<T>` / `interface I extends J<T>`
                heritage_type(t, x, p, out);
            }
        }
        // `[(class name: (_) @name) (class_declaration name: (_) @name)] @definition.class` (any named node but an
        // ERROR; in these grammars always a type_identifier)
        if (pk == ids.class || pk == ids.class_declaration) && k != ids.error {
            out.push((p, p::DOC_CLASS, TagCaps { docs: t.docs(p), ..def("class", t.node(p), n) }));
            if pk == ids.class_declaration && k == ids.type_identifier {
                out.push((p, p::CLASS, def("class", t.node(p), n)));
            }
        }
        return;
    }
    if pk == ids.new_expression && f == ids.f_constructor {
        if k == ids.identifier {
            binds(t, x, p, out);
            out.push((p, p::NEW_IDENTIFIER, rf("class", t.node(p), Some(n))));
        }
        if k != ids.error {
            out.push((p, p::NEW_ANY, rf("class", t.node(p), Some(n))));
        }
        return;
    }
    if pk == ids.call_expression {
        if f == ids.f_function && k == ids.identifier {
            binds(t, x, p, out);
            if t.text(x) != b"require" {
                out.push((p, p::CALL, rf("call", t.node(p), Some(n))));
            }
        } else if f == ids.f_arguments && k != ids.error {
            // (call_expression function: (member_expression [object: [(identifier) (this)] @recv]
            //   property: (property_identifier) @name) arguments: (_) @reference.call)
            let m = t.field_is(p, ids.f_function, ids.member_expression);
            if m == NONE {
                return;
            }
            let prop = t.field_is(m, ids.f_property, ids.property_identifier);
            if prop == NONE {
                return;
            }
            out.push((p, p::MEMBER_CALL, rf("call", n, Some(t.node(prop)))));
            let obj = t.field(m, ids.f_object);
            if t.id(obj) == ids.identifier || t.id(obj) == ids.this {
                out.push((p, p::MEMBER_CALL_RECV, TagCaps { recv: Some(t.node(obj)), ..rf("call", n, Some(t.node(prop))) }));
            }
        }
        return;
    }
    if f == ids.f_value && pk == ids.variable_declarator {
        if t.is_fn_value(x) {
            let name = t.field_is(p, ids.f_name, ids.identifier);
            if name == NONE {
                return;
            }
            let decl = t.parent(p);
            let dk = t.id(decl);
            if dk == ids.lexical_declaration || dk == ids.variable_declaration {
                let pat = if dk == ids.lexical_declaration { p::DOC_LEXICAL } else { p::DOC_VARIABLE };
                out.push((decl, pat, TagCaps { docs: t.docs(decl), ..def("function", t.node(p), t.node(name)) }));
            }
            out.push((p, p::DECLARATOR_FUNCTION, def("function", t.node(p), t.node(name))));
        }
        return;
    }
    if f == ids.f_right && pk == ids.assignment_expression {
        let left = t.field(p, ids.f_left);
        if t.is_fn_value(x) {
            // left: [(identifier) @name (member_expression property: (property_identifier) @name)]
            let name = if t.id(left) == ids.identifier {
                left
            } else if t.id(left) == ids.member_expression {
                t.field_is(left, ids.f_property, ids.property_identifier)
            } else {
                NONE
            };
            if name != NONE {
                out.push((p, p::ASSIGN_FUNCTION, def("function", t.node(p), t.node(name))));
            }
        } else if [ids.number, ids.string, ids.identifier, ids.undefined, ids.null, ids.new_expression, ids.binary_expression, ids.call_expression]
            .contains(&k)
        {
            // (export_statement value: (assignment_expression left: (identifier) @name right: (…))) @definition.constant
            let e = t.parent(p);
            if t.id(left) == ids.identifier && a.f[p] == ids.f_value && t.id(e) == ids.export_statement {
                out.push((e, p::EXPORT_CONSTANT, def("constant", t.node(e), t.node(left))));
            }
        }
        return;
    }
    if f == ids.f_value && pk == ids.pair {
        let key = t.field_is(p, ids.f_key, ids.property_identifier);
        if key != NONE && t.is_fn_value(x) {
            out.push((p, p::PAIR_FUNCTION, def("function", t.node(p), t.node(key))));
        }
        return;
    }
    if k == ids.type_identifier && pk == ids.type_annotation {
        out.push((p, p::TYPE_ANNOTATION, rf("type", t.node(p), Some(n))));
        return;
    }
    if k == ids.identifier && f == ids.f_value && pk == ids.extends_clause {
        // (class_declaration|abstract_class_declaration name: (type_identifier) @of
        //   (class_heritage (extends_clause value: (identifier) @reference.extends)))
        let class = t.parent(t.parent(p));
        if t.id(t.parent(p)) == ids.class_heritage {
            let ck = t.id(class);
            if ck == ids.class_declaration || ck == ids.abstract_class_declaration {
                let of = t.field_is(class, ids.f_name, ids.type_identifier);
                if of != NONE {
                    let pat = if ck == ids.class_declaration { p::CLASS_EXTENDS } else { p::ABSTRACT_EXTENDS };
                    out.push((class, pat, TagCaps { of: Some(t.node(of)), ..rf("extends", n, None) }));
                }
            }
        }
        return;
    }
    if k == ids.type_identifier && (pk == ids.implements_clause || pk == ids.extends_type_clause) {
        heritage_type(t, x, x, out);
    }
}

/// `x` (a type_identifier) as a supertype: `clause_child` is x itself or the generic_type whose name x is, a child
/// of an implements_clause (class_heritage of a class_declaration / abstract_class_declaration) or of an
/// interface's extends_type_clause.
fn heritage_type<'t>(t: &At<'_, 't>, x: usize, clause_child: usize, out: &mut Vec<(usize, u8, TagCaps<'static, 't>)>) {
    let ids = t.ids;
    let clause = t.parent(clause_child);
    let (owner, pat) = if t.id(clause) == ids.implements_clause && t.id(t.parent(clause)) == ids.class_heritage {
        let class = t.parent(t.parent(clause));
        match t.id(class) {
            k if k == ids.class_declaration => (class, p::CLASS_IMPLEMENTS),
            k if k == ids.abstract_class_declaration => (class, p::ABSTRACT_IMPLEMENTS),
            _ => return,
        }
    } else if t.id(clause) == ids.extends_type_clause && t.id(t.parent(clause)) == ids.interface_declaration {
        (t.parent(clause), p::INTERFACE_EXTENDS)
    } else {
        return;
    };
    let of = t.field_is(owner, ids.f_name, ids.type_identifier);
    if of != NONE {
        out.push((owner, pat, TagCaps { of: Some(t.node(of)), ..rf("extends", t.node(x), None) }));
    }
}

/// `x = new Foo()` / `x = Foo()` (with or without a declaration) where `x_of` is Foo, `call` the new/call
/// expression: the `bind` patterns, rooted above the call.
fn binds<'t>(t: &At<'_, 't>, x_of: usize, call: usize, out: &mut Vec<(usize, u8, TagCaps<'static, 't>)>) {
    let ids = t.ids;
    let (cf, up) = (t.a.f[call], t.parent(call));
    let (name, pat) = if cf == ids.f_value && t.id(up) == ids.variable_declarator {
        (t.field_is(up, ids.f_name, ids.identifier), p::DECLARATOR_BIND)
    } else if cf == ids.f_right && t.id(up) == ids.assignment_expression {
        (t.field_is(up, ids.f_left, ids.identifier), p::ASSIGN_BIND)
    } else {
        return;
    };
    if name != NONE {
        out.push((up, pat, TagCaps { of: Some(t.node(x_of)), ..rf("bind", t.node(up), Some(t.node(name))) }));
    }
}

/// The imports matches that end on `x`, a string_fragment (parent `s`), in order: every pattern below ends on the
/// fragment of a string and is rooted at the statement, so the order is the pattern's, then the varying nodes'.
fn imports_at<'t>(t: &At<'_, 't>, x: usize, s: usize, out: &mut Vec<ImportCaps<'static, 't>>) {
    let (a, ids) = (t.a, t.ids);
    if a.id[s] != ids.string {
        return;
    }
    let fx = Some(t.node(x));
    let up = t.parent(s);
    let caps = |stmt: usize, fam: &'static str, local: usize, imported: usize| ImportCaps {
        stmt: (t.node(stmt), fam),
        source: fx,
        local: (local != NONE).then(|| t.node(local)),
        imported: (imported != NONE).then(|| t.node(imported)),
    };
    if a.f[s] == ids.f_source && t.id(up) == ids.import_statement {
        let st = up;
        // (import_statement source: (string (string_fragment) @import.source)) @import.stmt
        out.push(caps(st, "import", NONE, NONE));
        let clauses = || t.children(st).filter(|&c| a.id[c] == ids.import_clause);
        // (import_statement (import_clause (identifier) @import.name) source: …)
        for c in clauses() {
            for i in t.children(c).filter(|&i| a.id[i] == ids.identifier) {
                out.push(caps(st, "import", i, NONE));
            }
        }
        // (import_statement (import_clause (named_imports (import_specifier name: (identifier) @import.importedName
        //   alias: (identifier)? @import.name))) source: …)
        for c in clauses() {
            for ni in t.children(c).filter(|&i| a.id[i] == ids.named_imports) {
                for sp in t.children(ni).filter(|&i| a.id[i] == ids.import_specifier) {
                    let name = t.field_is(sp, ids.f_name, ids.identifier);
                    if name != NONE {
                        out.push(caps(st, "import", t.field_is(sp, ids.f_alias, ids.identifier), name));
                    }
                }
            }
        }
        // (import_statement (import_clause (namespace_import (identifier) @import.name)) source: …)
        for c in clauses() {
            for ns in t.children(c).filter(|&i| a.id[i] == ids.namespace_import) {
                for i in t.children(ns).filter(|&i| a.id[i] == ids.identifier) {
                    out.push(caps(st, "import", i, NONE));
                }
            }
        }
        return;
    }
    if a.f[s] == ids.f_source && t.id(up) == ids.export_statement {
        let st = up;
        // (export_statement source: (string (string_fragment) @reexport.source)) @reexport.stmt
        out.push(caps(st, "reexport", NONE, NONE));
        // (export_statement (export_clause (export_specifier name: (identifier) @reexport.name)) source: …)
        for ec in t.children(st).filter(|&c| a.id[c] == ids.export_clause) {
            for sp in t.children(ec).filter(|&i| a.id[i] == ids.export_specifier) {
                let name = t.field_is(sp, ids.f_name, ids.identifier);
                if name != NONE {
                    out.push(caps(st, "reexport", name, NONE));
                }
            }
        }
        return;
    }
    // require('…'): (call_expression function: (identifier) @_require arguments: (arguments (string
    // (string_fragment) @import.source))) with (#eq? @_require "require")
    if t.id(up) != ids.arguments || a.f[up] != ids.f_arguments {
        return;
    }
    let call = t.parent(up);
    if t.id(call) != ids.call_expression {
        return;
    }
    let func = t.field_is(call, ids.f_function, ids.identifier);
    if func == NONE || t.text(func) != b"require" {
        return;
    }
    let holder = t.parent(call);
    if a.f[call] == ids.f_value && t.id(holder) == ids.variable_declarator {
        // (lexical_declaration|variable_declaration (variable_declarator name: … value: (call_expression …))) @import.stmt
        let st = t.parent(holder);
        let lexical = t.id(st) == ids.lexical_declaration;
        if !lexical && t.id(st) != ids.variable_declaration {
            return;
        }
        let name = t.field(holder, ids.f_name);
        if t.id(name) == ids.identifier {
            out.push(caps(st, "import", name, NONE));
        } else if lexical && t.id(name) == ids.object_pattern {
            // name: (object_pattern (shorthand_property_identifier_pattern) @import.name)
            for sh in t.children(name).filter(|&i| a.id[i] == ids.shorthand_property_identifier_pattern) {
                out.push(caps(st, "import", sh, NONE));
            }
            // name: (object_pattern (pair_pattern key: (property_identifier) @import.importedName value: (identifier) @import.name))
            for pp in t.children(name).filter(|&i| a.id[i] == ids.pair_pattern) {
                let key = t.field_is(pp, ids.f_key, ids.property_identifier);
                let value = t.field_is(pp, ids.f_value, ids.identifier);
                if key != NONE && value != NONE {
                    out.push(caps(st, "import", value, key));
                }
            }
        }
    } else if t.id(holder) == ids.expression_statement {
        // (expression_statement (call_expression …)) @import.stmt
        out.push(caps(holder, "import", NONE, NONE));
    }
}
