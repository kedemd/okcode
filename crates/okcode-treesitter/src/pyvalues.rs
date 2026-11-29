//! Python functions passed as call arguments, decided by scope: a name counts only when no enclosing scope
//! binds it and the module binds it exactly once, unconditionally, to a `def` or an import.
//! Facts are `bind` references whose `of` starts with `=` (see php.rs):
//!   `=fn`                  `name`, a function of this module
//!   `=use:IMPORTED:FROM`   `name` was bound by `from FROM import IMPORTED`
//!   `=mod:FROM`            `name` is an attribute of the module imported by `import FROM`
//!   `=export:NAME`         (on the definition) importing NAME from this module gives this function
use crate::arena::{txt, Arena, NONE};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

#[derive(Clone, PartialEq)]
enum Kind {
    Def,
    From(String, String),
    Mod(String),
    Other,
}

struct Bind<'s> {
    name: &'s str,
    node: usize,
    kind: Kind,
}

fn is_scope(k: &str) -> bool {
    matches!(k, "function_definition" | "lambda" | "class_definition" | "list_comprehension" | "set_comprehension" | "dictionary_comprehension" | "generator_expression")
}
fn is_comp(k: &str) -> bool {
    k.ends_with("comprehension") || k == "generator_expression"
}

struct Py<'t, 's> {
    a: Arena<'t>,
    s: &'s [u8],
}

impl<'t, 's> Py<'t, 's> {
    fn t(&self, i: usize) -> &'s str {
        txt(self.a.n[i], self.s)
    }
    /// The names a target pattern binds (attributes and subscripts bind none).
    fn pattern(&self, i: usize, out: &mut Vec<Bind<'s>>) {
        let mut x = i;
        while x < self.a.z[i] {
            match self.a.kind(x) {
                "identifier" => out.push(Bind { name: self.t(x), node: x, kind: Kind::Other }),
                "attribute" | "subscript" | "call" => {
                    x = self.a.z[x];
                    continue;
                }
                _ => {}
            }
            x += 1;
        }
    }
    /// Every binding the scope `scope` makes itself, nested scopes excluded.
    fn bindings(&self, scope: usize) -> Vec<Bind<'s>> {
        let a = &self.a;
        let mut out = Vec::new();
        if let Some(ps) = a.field(scope, "parameters") {
            for c in a.children(ps) {
                match a.field(c, "name") {
                    Some(n) => self.pattern(n, &mut out),
                    None if a.kind(c) == "typed_parameter" => {
                        if let Some(&n) = a.children(c).first() {
                            self.pattern(n, &mut out);
                        }
                    }
                    None => self.pattern(c, &mut out),
                }
            }
        }
        let mut i = scope + 1;
        while i < a.z[scope] {
            let k = a.kind(i);
            match k {
                "function_definition" | "class_definition" => {
                    if let Some(n) = a.field(i, "name") {
                        let outer = if a.parent_kind(i) == "decorated_definition" { a.p[a.p[i]] } else { a.p[i] };
                        let def = k == "function_definition" && a.kind(outer) == "module";
                        out.push(Bind { name: self.t(n), node: i, kind: if def { Kind::Def } else { Kind::Other } });
                    }
                }
                "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
                    if let Some(l) = a.field(i, "left") {
                        self.pattern(l, &mut out);
                    }
                }
                "named_expression" => {
                    if let Some(l) = a.field(i, "name") {
                        self.pattern(l, &mut out);
                    }
                }
                "as_pattern_target" | "global_statement" | "nonlocal_statement" | "delete_statement" | "case_pattern" | "type_alias_statement" | "type_parameter" => self.pattern(i, &mut out),
                // `except E as e` in grammars without an as_pattern there
                "except_clause" | "except_group_clause" => {
                    if let Some(l) = a.field(i, "alias") {
                        self.pattern(l, &mut out);
                    }
                }
                "import_statement" | "import_from_statement" | "future_import_statement" => {
                    let flat = a.parent_kind(i) == "module";
                    let from = a.field(i, "module_name");
                    for c in a.children(i) {
                        if Some(c) == from {
                            continue;
                        }
                        let (name, alias) = match a.kind(c) {
                            "aliased_import" => (a.field(c, "name"), a.field(c, "alias")),
                            "dotted_name" => (Some(c), None),
                            _ => continue,
                        };
                        let Some(n) = name else { continue };
                        let full = self.t(n);
                        let local = alias.map_or(full.split('.').next().unwrap_or(full), |x| self.t(x));
                        let kind = match from {
                            _ if !flat || k == "future_import_statement" => Kind::Other,
                            Some(m) => Kind::From(self.t(m).to_string(), full.to_string()),
                            None if alias.is_some() || !full.contains('.') => Kind::Mod(full.to_string()),
                            None => Kind::Other,
                        };
                        out.push(Bind { name: local, node: i, kind });
                    }
                    i = a.z[i];
                    continue;
                }
                _ => {}
            }
            if is_scope(k) {
                // a walrus inside a comprehension binds in the scope around it
                if is_comp(k) {
                    for x in i..a.z[i] {
                        if a.kind(x) == "named_expression" {
                            if let Some(l) = a.field(x, "name") {
                                self.pattern(l, &mut out);
                            }
                        }
                    }
                }
                i = a.z[i];
                continue;
            }
            i += 1;
        }
        out
    }
}

/// (byte, name, of)
pub fn facts(root: Node, s: &[u8]) -> Vec<(usize, String, String)> {
    if root.has_error() {
        return Vec::new(); // a recovered tree may hide a binding
    }
    let p = Py { a: Arena::new(root), s };
    let a = &p.a;
    let mut dropped: HashSet<&str> = HashSet::new();
    let mut patched: HashSet<&str> = HashSet::new();
    let mut star = 0usize;
    for i in 0..a.n.len() {
        match a.kind(i) {
            "identifier" if matches!(p.t(i), "globals" | "exec") && a.parent_kind(i) == "call" => return Vec::new(),
            // a `global x` elsewhere may rebind the module's x
            "global_statement" => dropped.extend(a.children(i).iter().map(|&c| p.t(c))),
            "wildcard_import" => star = star.max(i),
            "attribute" if matches!(a.parent_kind(i), "assignment" | "augmented_assignment" | "delete_statement") => {
                if a.kind(a.p[i]) == "delete_statement" || a.field(a.p[i], "left") == Some(i) {
                    patched.insert(p.t(i));
                }
            }
            _ => {}
        }
    }
    let mut module: HashMap<&str, (usize, usize, Kind)> = HashMap::new();
    for b in p.bindings(0) {
        module.entry(b.name).and_modify(|e| e.0 += 1).or_insert((1, b.node, b.kind));
    }
    module.retain(|n, (c, node, k)| *c == 1 && *k != Kind::Other && !dropped.contains(n) && star < *node);
    let mut out: Vec<(usize, String, String)> = Vec::new();
    for (n, (_, node, k)) in &module {
        if *k == Kind::Def {
            out.push((a.n[*node].start_byte(), n.to_string(), format!("=export:{n}")));
        }
    }
    let mut scopes: HashMap<usize, HashSet<&str>> = HashMap::new();
    let mut shadowed = |at: usize, name: &str| -> bool {
        let mut in_fn = false;
        let mut x = a.p[at];
        while x != NONE {
            let k = a.kind(x);
            if is_scope(k) && !(k == "class_definition" && in_fn) {
                let set = scopes.entry(x).or_insert_with(|| p.bindings(x).into_iter().map(|b| b.name).collect());
                if set.contains(name) {
                    return true;
                }
            }
            in_fn |= matches!(k, "function_definition" | "lambda");
            x = a.p[x];
        }
        false
    };
    for i in 0..a.n.len() {
        if a.kind(i) != "argument_list" || a.parent_kind(i) != "call" {
            continue;
        }
        for c in a.children(i) {
            let v = if a.kind(c) == "keyword_argument" { a.field(c, "value") } else { Some(c) };
            let Some(v) = v else { continue };
            let byte = a.n[v].start_byte();
            match a.kind(v) {
                "identifier" => {
                    let n = p.t(v);
                    match module.get(n) {
                        Some((_, _, Kind::Def)) if !shadowed(v, n) => out.push((byte, n.to_string(), "=fn".into())),
                        Some((_, _, Kind::From(m, imp))) if !shadowed(v, n) => out.push((byte, n.to_string(), format!("=use:{imp}:{m}"))),
                        _ => {}
                    }
                }
                "attribute" => {
                    let (Some(o), Some(at)) = (a.field(v, "object"), a.field(v, "attribute")) else { continue };
                    if a.kind(o) != "identifier" || patched.contains(p.t(v)) {
                        continue;
                    }
                    let n = p.t(o);
                    if let Some((_, _, Kind::Mod(m))) = module.get(n) {
                        if !shadowed(o, n) {
                            out.push((byte, p.t(at).to_string(), format!("=mod:{m}")));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out.sort();
    out
}
