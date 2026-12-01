//! Python functions passed as call arguments, decided by scope: a name counts only when no enclosing scope
//! binds it and the module binds it exactly once, unconditionally, to a `def` or an import.
//! Facts are `bind` references whose `of` starts with `=` (see php.rs):
//!   `=fn`                  `name`, a function of this module
//!   `=use:IMPORTED:FROM`   `name` was bound by `from FROM import IMPORTED`
//!   `=mod:FROM`            `name` is an attribute of the module imported by `import FROM`
//!   `=export:NAME`         (on the definition) importing NAME from this module gives this function
use crate::arena::{txt, Arena};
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
    /// Every binding each scope (0 = the module) makes itself, in one pass.
    fn bindings(&self) -> HashMap<usize, Vec<Bind<'s>>> {
        let a = &self.a;
        let len = a.n.len();
        let mut out: HashMap<usize, Vec<Bind<'s>>> = HashMap::new();
        // nearest scope; the nearest that is no comprehension (where a walrus binds); inside a case pattern
        let mut home = vec![0usize; len];
        let mut base = vec![0usize; len];
        let mut in_case = vec![false; len];
        for i in 0..len {
            let k = a.kind(i);
            if i > 0 {
                let p = a.p[i];
                home[i] = if is_scope(a.kind(p)) { p } else { home[p] };
                base[i] = if is_comp(a.kind(home[i])) { base[home[i]] } else { home[i] };
                in_case[i] = in_case[p] || a.kind(p) == "case_pattern";
            }
            if is_scope(k) {
                if let Some(ps) = a.field(i, "parameters") {
                    let o = out.entry(i).or_default();
                    for c in a.children(ps) {
                        match a.field(c, "name") {
                            Some(n) => self.pattern(n, o),
                            None if a.kind(c) == "typed_parameter" => {
                                if let Some(&n) = a.children(c).first() {
                                    self.pattern(n, o);
                                }
                            }
                            None => self.pattern(c, o),
                        }
                    }
                }
            }
            let h = home[i];
            match k {
                "function_definition" | "class_definition" => {
                    if let Some(n) = a.field(i, "name") {
                        let outer = if a.parent_kind(i) == "decorated_definition" { a.p[a.p[i]] } else { a.p[i] };
                        let def = k == "function_definition" && a.kind(outer) == "module";
                        out.entry(h).or_default().push(Bind { name: self.t(n), node: i, kind: if def { Kind::Def } else { Kind::Other } });
                    }
                }
                "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
                    if let Some(l) = a.field(i, "left") {
                        self.pattern(l, out.entry(h).or_default());
                    }
                }
                "named_expression" => {
                    if let Some(l) = a.field(i, "name") {
                        self.pattern(l, out.entry(h).or_default());
                        if base[i] != h {
                            self.pattern(l, out.entry(base[i]).or_default());
                        }
                    }
                }
                "case_pattern" if in_case[i] => {}
                "as_pattern_target" | "global_statement" | "nonlocal_statement" | "delete_statement" | "case_pattern" | "type_alias_statement" | "type_parameter" => self.pattern(i, out.entry(h).or_default()),
                // `except E as e` in grammars without an as_pattern there
                "except_clause" | "except_group_clause" => {
                    if let Some(l) = a.field(i, "alias") {
                        self.pattern(l, out.entry(h).or_default());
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
                        out.entry(h).or_default().push(Bind { name: local, node: i, kind });
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// A call that hands out the module's names, or runs code this file does not show (`vars(x)` is x's own).
fn rebinds(p: &Py, i: usize) -> bool {
    match p.t(i) {
        "globals" | "locals" | "exec" | "eval" => true,
        "vars" => p.a.field(p.a.p[i], "arguments").is_some_and(|l| p.a.children(l).iter().all(|&c| p.a.kind(c) == "comment")),
        _ => false,
    }
}

/// (byte, name, of)
pub fn facts<'t>(root: Node<'t>, a: Arena<'t>, s: &[u8]) -> Vec<(usize, String, String)> {
    if root.has_error() {
        return Vec::new(); // a recovered tree may hide a binding
    }
    let p = Py { a, s };
    let a = &p.a;
    let mut dropped: HashSet<&str> = HashSet::new();
    let mut patched: HashSet<&str> = HashSet::new();
    let mut set_on: HashSet<&str> = HashSet::new();
    let mut star = 0usize;
    for i in 0..a.n.len() {
        match a.kind(i) {
            // the module's names as data, or code this file does not show
            "identifier" if a.parent_kind(i) == "call" && rebinds(&p, i) => return Vec::new(),
            // setattr(mod, "x", …), setattr(sys.modules[__name__], …)
            "call" => {
                let is_set = a.field(i, "function").is_some_and(|f| a.kind(f) == "identifier" && matches!(p.t(f), "setattr" | "delattr"));
                let Some(args) = a.field(i, "arguments").filter(|_| is_set) else { continue };
                let v = a.children(args);
                match v.first() {
                    Some(&o) if a.kind(o) == "identifier" => {
                        set_on.insert(p.t(o));
                    }
                    Some(&o) if (o..a.z[o].min(o + 64)).any(|x| a.kind(x) == "identifier" && matches!(p.t(x), "modules" | "import_module" | "__import__")) => return Vec::new(),
                    _ => {}
                }
            }
            // a `global x` elsewhere may rebind the module's x
            "global_statement" => dropped.extend(a.children(i).iter().map(|&c| p.t(c))),
            "wildcard_import" => star = star.max(i),
            "attribute" if matches!(a.parent_kind(i), "assignment" | "augmented_assignment" | "delete_statement") => {
                if a.kind(a.p[i]) == "delete_statement" || a.field(a.p[i], "left") == Some(i) {
                    patched.insert(p.t(i));
                    // sys.modules[__name__].x = …
                    if (i..a.z[i].min(i + 64)).any(|x| a.kind(x) == "identifier" && p.t(x) == "modules") {
                        return Vec::new();
                    }
                }
            }
            _ => {}
        }
    }
    let mut module: HashMap<&str, (usize, usize, Kind)> = HashMap::new();
    let mut binds = p.bindings();
    for b in binds.remove(&0).unwrap_or_default() {
        module.entry(b.name).and_modify(|e| e.0 += 1).or_insert((1, b.node, b.kind));
    }
    module.retain(|n, (c, node, k)| *c == 1 && *k != Kind::Other && !dropped.contains(n) && star < *node);
    let mut out: Vec<(usize, String, String)> = Vec::new();
    for (n, (_, node, k)) in &module {
        if *k == Kind::Def {
            out.push((a.n[*node].start_byte(), n.to_string(), format!("=export:{n}")));
        }
    }
    // One walk with the names bound by the scopes open at each point. A class's names are seen by its own
    // body, not by the functions in it: entering a function sets the enclosing classes' names aside.
    #[derive(Default)]
    struct Open<'s> {
        fns: HashMap<&'s str, u32>,
        classes: Vec<HashMap<&'s str, u32>>,
        stack: Vec<usize>,
    }
    let mut open = Open { classes: vec![HashMap::new()], ..Default::default() };
    for i in 0..a.n.len() {
        while open.stack.last().is_some_and(|&s| i >= a.z[s]) {
            let s = open.stack.pop().unwrap_or(0);
            let k = a.kind(s);
            if matches!(k, "function_definition" | "lambda") {
                open.classes.pop();
            }
            let Open { fns, classes, .. } = &mut open;
            let map = if k == "class_definition" { classes.last_mut().unwrap_or(fns) } else { fns };
            for b in binds.get(&s).into_iter().flatten() {
                if let Some(c) = map.get_mut(b.name) {
                    *c -= 1;
                }
            }
        }
        let k = a.kind(i);
        if is_scope(k) {
            let Open { fns, classes, stack } = &mut open;
            let map = if k == "class_definition" { classes.last_mut().unwrap_or(fns) } else { fns };
            for b in binds.get(&i).into_iter().flatten() {
                *map.entry(b.name).or_insert(0) += 1;
            }
            if matches!(k, "function_definition" | "lambda") {
                classes.push(HashMap::new());
            }
            stack.push(i);
        }
        let shadowed = |_: usize, name: &str| {
            let on = |m: &HashMap<&str, u32>| m.get(name).is_some_and(|&c| c > 0);
            on(&open.fns) || open.classes.last().is_some_and(on)
        };
        if k != "argument_list" || a.parent_kind(i) != "call" {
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
                        if !shadowed(o, n) && !set_on.contains(n) {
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

#[cfg(test)]
mod tests {
    #[test]
    fn python_pass_scales() {
        let each = |n: usize, f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<String>();
        let t = "def target(): pass\n";
        let cases: Vec<(&str, Box<dyn Fn(usize) -> String>)> = vec![
            ("many values", Box::new(move |n| format!("{}def t():\n{}", each(n, &|i| format!("def f{i}(): pass\n")), each(n, &|i| format!("    apply(f{i})\n"))))),
            ("long sum of calls", Box::new(move |n| format!("{t}x = {}1\n", "apply(target) + ".repeat(n)))),
            ("nested lambdas", Box::new(move |n| format!("{t}x = {}1{}\n", each(n, &|i| format!("f(target, lambda a{i}: ")), ")".repeat(n)))),
            ("lambdas then values", Box::new(move |n| format!("{}x = {}g({})\n", each(n, &|i| format!("def f{i}(): pass\n")), each(n, &|i| format!("lambda a{i}: ")), each(n, &|i| format!("f{i}, "))))),
            ("nested comprehensions", Box::new(move |n| format!("{t}x = {}(y := f(target)){}\n", "[".repeat(n), " for a in b]".repeat(n)))),
            ("nested calls", Box::new(move |n| format!("{t}x = {}1{}\n", "f(target, ".repeat(n), ")".repeat(n)))),
            ("one long call", Box::new(move |n| format!("{t}f({})\n", "target, ".repeat(n)))),
            ("global statements", Box::new(move |n| each(n, &|i| format!("def f{i}():\n    global g{i}\n    g{i} = 1\n")))),
            ("class bodies", Box::new(move |n| format!("{t}{}", each(n, &|i| format!("class C{i}:\n    a = f(target)\n    def m(self):\n        f(target)\n"))))),
            ("imports", Box::new(move |n| format!("{}{}", each(n, &|i| format!("from m{i} import f{i}\n")), each(n, &|i| format!("g(f{i})\n"))))),
            ("nested case patterns", Box::new(move |n| format!("match x:\n    case {}a{}:\n        pass\n", "[".repeat(n), "]".repeat(n)))),
        ];
        for (what, text) in cases {
            crate::php::tests::scales_on(what, tree_sitter_python::LANGUAGE.into(), 2500, &*text, |r, s| {
                super::facts(r, crate::arena::Arena::new(r), s);
            });
        }
    }
}
