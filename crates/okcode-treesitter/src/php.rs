//! PHP facts a tree-sitter query cannot decide (scopes, constant path expressions):
//!   - include/require paths: a literal (`require`), or a path anchored at the file itself (`requiredir`,
//!     written `__DIR__/x`, `dirname(__DIR__, 2)/x`, `__FILE__x`); anything dynamic gives no import;
//!   - the receiver of a method call, and the class of `$g` where `$g = new C()` certainly still holds;
//!   - functions passed as values.
//! The facts travel as `bind` references (the kinds the store keeps) whose `of` starts with `=`, which no
//! class name does:
//!   `=new:local:C` / `=new:use:C`  name `$g`, on the line of a `$g->…()` call: C is a class of this file / a `use` alias
//!   `=fn`                          `name`, a function of this file, is passed as a value on `line`
//!   `=fn:local:C` / `=fn:use:C`    the method `name` of C is passed as a value on `line`
use crate::arena::{txt, Arena, NONE};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

#[derive(Default)]
pub struct Facts {
    /// (start byte, kind, from)
    pub includes: Vec<(usize, &'static str, String)>,
    /// receivers of method / static calls, by the call's byte range
    pub recv: HashMap<(usize, usize), String>,
    /// first-class callables `f(...)`, by byte range: not calls
    pub not_calls: HashSet<(usize, usize)>,
    /// (byte, name, of)
    pub binds: Vec<(usize, String, String)>,
}

/// A path: literal text, or `ups` directories above this FILE's own path, then `rest` appended verbatim.
#[derive(Clone)]
enum Val {
    Lit(String),
    At(u32, String),
}

struct P<'t, 's> {
    a: Arena<'t>,
    s: &'s [u8],
    /// nearest enclosing scope / class-like, per node (NONE at the top)
    scope: Vec<usize>,
    class: Vec<usize>,
    /// the file's one namespace ("" = global); None = several, nothing about names is certain
    ns: Option<String>,
    /// functions and constants this file declares or imports under a name (lowercase): they shadow the global ones
    shadow: HashSet<String>,
    /// class `use` aliases
    uses: HashSet<String>,
    /// unconditionally declared, once
    classes: HashSet<String>,
    funcs: HashSet<String>,
}

/// Builtins and WordPress registrars → the position of their callable argument.
const CALLABLE_ARG: &[(&str, usize)] = &[
    ("array_map", 0), ("call_user_func", 0), ("call_user_func_array", 0), ("register_shutdown_function", 0),
    ("spl_autoload_register", 0), ("set_error_handler", 0), ("set_exception_handler", 0), ("usort", 1), ("uasort", 1),
    ("uksort", 1), ("array_filter", 1), ("array_walk", 1), ("array_reduce", 1), ("preg_replace_callback", 1),
    ("add_action", 1), ("add_filter", 1), ("add_shortcode", 1), ("register_activation_hook", 1), ("register_deactivation_hook", 1),
];

fn is_scope(k: &str) -> bool {
    matches!(k, "program" | "function_definition" | "method_declaration" | "anonymous_function" | "arrow_function" | "property_hook")
}
fn is_class_like(k: &str) -> bool {
    matches!(k, "class_declaration" | "anonymous_class" | "trait_declaration" | "interface_declaration" | "enum_declaration")
}
fn is_loop(k: &str) -> bool {
    matches!(k, "while_statement" | "do_statement" | "for_statement" | "foreach_statement")
}
fn is_include(k: &str) -> bool {
    matches!(k, "include_expression" | "include_once_expression" | "require_expression" | "require_once_expression")
}
/// Anything that may run code this file does not show (calls, but also magic property access, string
/// conversion, iteration, a destructor): all but plain reads of variables and literals.
fn is_effect(k: &str) -> bool {
    !matches!(
        k,
        "program" | "php_tag" | "comment" | "name" | "variable_name" | "string" | "string_content" | "escape_sequence" | "integer" | "float" | "boolean" | "null"
            | "parenthesized_expression" | "expression_statement" | "compound_statement" | "colon_block" | "if_statement" | "function_definition" | "namespace_definition"
            | "namespace_name" | "case_statement" | "default_statement" | "switch_block"
    )
}

/// dirname() of a path anchored at the file.
fn dirname_at(ups: u32, rest: &str) -> Val {
    let t = rest.trim_end_matches('/');
    match t.rfind('/') {
        // the whole rest is part of the anchor's own last name, or empty
        None => Val::At(ups + 1, String::new()),
        Some(i) => Val::At(ups, t[..i].trim_end_matches('/').to_string()),
    }
}

impl<'t, 's> P<'t, 's> {
    fn t(&self, i: usize) -> &'s str {
        txt(self.a.n[i], self.s)
    }
    fn namespaced(&self) -> bool {
        self.ns.as_deref() != Some("")
    }
    fn expr_of_parens(&self, mut i: usize) -> usize {
        while self.a.kind(i) == "parenthesized_expression" {
            match self.a.children(i).iter().copied().find(|&c| self.a.kind(c) != "comment") {
                Some(c) => i = c,
                None => break,
            }
        }
        i
    }
    /// A string with nothing to evaluate: no interpolation; escapes only in single quotes.
    fn lit(&self, i: usize) -> Option<String> {
        let t = self.t(i);
        match self.a.kind(i) {
            "string" => {
                let b = t.strip_prefix(['b', 'B']).unwrap_or(t).strip_prefix('\'')?.strip_suffix('\'')?;
                let mut out = String::new();
                let mut cs = b.chars().peekable();
                while let Some(c) = cs.next() {
                    match (c, cs.peek()) {
                        ('\\', Some(&n @ ('\\' | '\''))) => {
                            out.push(n);
                            cs.next();
                        }
                        _ => out.push(c),
                    }
                }
                Some(out)
            }
            "encapsed_string" => {
                let b = t.strip_prefix(['b', 'B']).unwrap_or(t).strip_prefix('"')?.strip_suffix('"')?;
                (!b.contains(['$', '\\'])).then(|| b.to_string())
            }
            _ => None,
        }
    }
    /// The global function a call names (lowercase), unless this file gives that name another meaning.
    /// `certain`: nor may another file: an unqualified name inside a namespace is that namespace's
    /// function when one exists anywhere.
    fn global_fn(&self, call: usize, certain: bool) -> Option<String> {
        let f = self.a.field(call, "function")?;
        let t = || self.t(f).to_ascii_lowercase();
        match self.a.kind(f) {
            "name" => Some(t()).filter(|t| !self.shadow.contains(t) && !(certain && self.namespaced())),
            "qualified_name" => t().strip_prefix('\\').filter(|x| !x.contains('\\')).map(String::from),
            _ => None,
        }
    }
    /// A call's positional arguments; None with named, unpacked or by-reference ones.
    fn args(&self, call: usize) -> Option<Vec<usize>> {
        let l = self.a.field(call, "arguments")?;
        let mut out = Vec::new();
        for c in self.a.children(l) {
            match self.a.kind(c) {
                "comment" => {}
                "argument" if self.a.n[c].child_by_field_name("name").is_none() && self.a.n[c].child_by_field_name("reference_modifier").is_none() => {
                    let kids: Vec<usize> = self.a.children(c).into_iter().filter(|&k| self.a.kind(k) != "comment").collect();
                    if kids.len() != 1 || self.a.kind(kids[0]) == "variadic_unpacking" {
                        return None;
                    }
                    out.push(kids[0]);
                }
                _ => return None,
            }
        }
        Some(out)
    }

    fn eval(&self, i: usize, depth: usize) -> Option<Val> {
        if depth > 64 {
            return None;
        }
        let i = self.expr_of_parens(i);
        match self.a.kind(i) {
            "string" | "encapsed_string" => self.lit(i).map(Val::Lit),
            "name" | "qualified_name" => {
                let t = self.t(i);
                if self.a.kind(i) == "name" && (t.eq_ignore_ascii_case("__DIR__") || t.eq_ignore_ascii_case("__FILE__")) {
                    return Some(Val::At(if t.len() == 7 { 1 } else { 0 }, String::new()));
                }
                let bare = t.strip_prefix('\\').unwrap_or(t);
                (bare == "DIRECTORY_SEPARATOR" && (t != bare || !(self.namespaced() || self.shadow.contains("directory_separator")))).then(|| Val::Lit("/".into()))
            }
            "binary_expression" => {
                let op = self.a.n[i].child_by_field_name("operator")?;
                if txt(op, self.s) != "." {
                    return None;
                }
                let l = self.eval(self.a.field(i, "left")?, depth + 1)?;
                let Val::Lit(r) = self.eval(self.a.field(i, "right")?, depth + 1)? else { return None };
                Some(match l {
                    Val::Lit(a) => Val::Lit(a + &r),
                    Val::At(u, a) => Val::At(u, a + &r),
                })
            }
            "function_call_expression" => {
                let f = self.global_fn(i, true)?;
                let args = self.args(i)?;
                let Val::At(u, rest) = self.eval(*args.first()?, depth + 1)? else { return None };
                match (f.as_str(), args.len()) {
                    ("dirname", 1) => Some(dirname_at(u, &rest)),
                    ("dirname", 2) => {
                        let n: u32 = (self.a.kind(args[1]) == "integer").then(|| self.t(args[1])).filter(|t| !t.starts_with('0'))?.parse().ok()?; // 010 is octal
                        if !(1..=64).contains(&n) {
                            return None;
                        }
                        let mut v = Val::At(u, rest);
                        for _ in 0..n {
                            if let Val::At(u, r) = &v {
                                v = dirname_at(*u, r);
                            }
                        }
                        Some(v)
                    }
                    // WordPress: trailingslashit(dirname($file))
                    ("plugin_dir_path", 1) => match dirname_at(u, &rest) {
                        Val::At(u, r) => Some(Val::At(u, r + "/")),
                        v => Some(v),
                    },
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// How a class written here is found: `local:C` (declared unconditionally, once, in this file) or `use:C`.
    fn class_key(&self, i: usize) -> Option<String> {
        let ns = self.ns.as_deref()?;
        let t = match self.a.kind(i) {
            "name" | "qualified_name" => self.t(i),
            _ => return None,
        };
        match self.a.kind(i) {
            "name" => {
                if matches!(t.to_ascii_lowercase().as_str(), "self" | "static" | "parent") {
                    return None;
                }
                if self.uses.contains(t) {
                    return Some(format!("use:{t}"));
                }
                self.classes.contains(t).then(|| format!("local:{t}"))
            }
            "qualified_name" => self.class_fqn(t.strip_prefix('\\')?, ns),
            _ => None,
        }
    }
    fn class_fqn(&self, fqn: &str, ns: &str) -> Option<String> {
        let (n, base) = fqn.rsplit_once('\\').unwrap_or(("", fqn));
        (n == ns && self.classes.contains(base)).then(|| format!("local:{base}"))
    }
    /// The class whose method a closure-free position is in, when it is a plain class of this file.
    fn enclosing_class(&self, i: usize, need_this: bool) -> Option<String> {
        let f = Some(self.scope[i]).filter(|&f| f != NONE)?;
        if self.a.kind(f) != "method_declaration" {
            return None;
        }
        if need_this && self.a.children(f).iter().any(|&c| self.a.kind(c) == "static_modifier") {
            return None;
        }
        let c = Some(self.class[f]).filter(|&c| c != NONE)?;
        if self.a.kind(c) != "class_declaration" {
            return None;
        }
        let name = self.t(self.a.field(c, "name")?);
        self.ns.as_ref()?;
        self.classes.contains(name).then(|| format!("local:{name}"))
    }

    /// A callable expression as (name, of).
    fn callable(&self, i: usize) -> Option<(String, String)> {
        let ns = self.ns.as_deref()?;
        let i = self.expr_of_parens(i);
        match self.a.kind(i) {
            "string" | "encapsed_string" => self.callable_text(&self.lit(i)?, ns),
            "binary_expression" => {
                // __NAMESPACE__ . '\f'
                let (l, r) = (self.a.field(i, "left")?, self.a.field(i, "right")?);
                if txt(self.a.n[i].child_by_field_name("operator")?, self.s) != "." || self.a.kind(l) != "name" || self.t(l) != "__NAMESPACE__" {
                    return None;
                }
                self.callable_text(&format!("{ns}{}", self.lit(r)?), ns)
            }
            "array_creation_expression" => {
                let mut els = Vec::new();
                for c in self.a.children(i).into_iter().filter(|&c| self.a.kind(c) != "comment") {
                    let k = self.a.children(c);
                    if self.a.kind(c) != "array_element_initializer" || k.len() != 1 {
                        return None;
                    }
                    els.push(k[0]);
                }
                let [who, method] = els[..] else { return None };
                let m = self.lit(method)?;
                if m.is_empty() || m.contains(':') {
                    return None;
                }
                let class = match self.a.kind(who) {
                    "variable_name" if self.t(who) == "$this" => self.enclosing_class(who, true)?,
                    "string" | "encapsed_string" => {
                        let s = self.lit(who)?;
                        self.class_fqn(s.strip_prefix('\\').unwrap_or(&s), ns)?
                    }
                    "class_constant_access_expression" => {
                        let k = self.a.children(who);
                        let [c, n] = k[..] else { return None };
                        if !matches!(self.a.kind(c), "name" | "qualified_name" | "relative_scope") || self.a.kind(n) != "name" {
                            return None;
                        }
                        if !self.t(n).eq_ignore_ascii_case("class") {
                            return None;
                        }
                        if self.t(c).eq_ignore_ascii_case("self") { self.enclosing_class(who, false)? } else { self.class_key(c)? }
                    }
                    "name" if self.t(who) == "__CLASS__" => self.enclosing_class(who, false)?,
                    _ => return None,
                };
                Some((m, format!("=fn:{class}")))
            }
            _ => None,
        }
    }
    fn callable_text(&self, s: &str, ns: &str) -> Option<(String, String)> {
        let s = s.strip_prefix('\\').unwrap_or(s);
        if let Some((c, m)) = s.split_once("::") {
            return Some((m.to_string(), format!("=fn:{}", self.class_fqn(c, ns)?))).filter(|x| !x.0.contains(':'));
        }
        let (n, base) = s.rsplit_once('\\').unwrap_or(("", s));
        (n == ns && self.funcs.contains(base)).then(|| (base.to_string(), "=fn".to_string()))
    }

    /// Every `$v->m()` call whose variable certainly holds `new C()`: (call, variable, class key).
    /// One pass gathers each scope's variables and what may interfere, in source order; each call is
    /// then answered by position (binary searches), so the cost is n log n.
    fn receivers(&self, out: &mut Vec<(usize, String, String)>) {
        let a = &self.a;
        let len = a.n.len();
        #[derive(Default)]
        struct Scope<'s> {
            occ: HashMap<&'s str, Vec<usize>>,
            captured: HashSet<&'s str>,
            by_ref: HashSet<&'s str>,
            /// includes, eval, extract: may write any variable here
            poison: Vec<usize>,
            /// file level only: whatever may run other code
            effects: Vec<usize>,
            bail: bool,
        }
        let mut scopes: HashMap<usize, Scope<'s>> = HashMap::new();
        // the scope or class-like a node belongs to; the first that is no arrow function (one reads its
        // surroundings' variables); inside its header (1 parameters, 2 `use`); inside `new class(…)` arguments
        let mut home = vec![NONE; len];
        let mut base = vec![NONE; len];
        let mut head = vec![0u8; len];
        let mut forced = vec![false; len];
        // proper ancestors that are effects / loops; loops by how many contain them
        let mut eff_depth = vec![0u32; len];
        let mut loop_depth = vec![0u32; len];
        let mut loops: Vec<Vec<usize>> = Vec::new();
        for i in 0..len {
            let p = a.p[i];
            let k = a.kind(i);
            if p != NONE {
                let pk = a.kind(p);
                let opens = is_scope(pk) || is_class_like(pk);
                let anon_args = pk == "anonymous_class" && k == "arguments";
                home[i] = if opens && !anon_args { p } else { home[p] };
                base[i] = if a.kind(home[i]) == "arrow_function" { base[home[i]] } else { home[i] };
                head[i] = match k {
                    "formal_parameters" if opens => 1,
                    "anonymous_function_use_clause" if opens => 2,
                    _ if opens => 0,
                    _ => head[p],
                };
                forced[i] = anon_args || (forced[p] && !opens);
                eff_depth[i] = eff_depth[p] + u32::from(is_effect(pk));
                loop_depth[i] = loop_depth[p] + u32::from(is_loop(pk));
            }
            if is_loop(k) {
                let d = loop_depth[i] as usize;
                loops.resize(loops.len().max(d + 1), Vec::new());
                loops[d].push(i);
            }
            let h = home[i];
            if h == NONE || is_class_like(a.kind(h)) {
                continue;
            }
            match k {
                "goto_statement" | "named_label_statement" | "dynamic_variable_name" => scopes.entry(h).or_default().bail = true,
                "variable_name" => {
                    let v = self.t(i);
                    match head[i] {
                        // a parameter; its default cannot read variables
                        1 => {
                            let mut x = i;
                            while a.parent_kind(x) != "formal_parameters" && a.p[x] != h {
                                x = a.p[x];
                            }
                            if a.children(x).iter().any(|&c| matches!(a.kind(c), "reference_modifier" | "by_ref")) {
                                scopes.entry(h).or_default().by_ref.insert(v);
                            }
                        }
                        2 => {
                            if a.parent_kind(i) == "by_ref" {
                                scopes.entry(h).or_default().by_ref.insert(v);
                            }
                            let outer = base[h];
                            if outer != NONE {
                                scopes.entry(outer).or_default().captured.insert(v);
                            }
                        }
                        _ if forced[i] || base[i] != h => {
                            scopes.entry(base[i]).or_default().captured.insert(v);
                        }
                        _ => scopes.entry(h).or_default().occ.entry(v).or_default().push(i),
                    }
                }
                _ => {}
            }
            let writes_any = is_include(k)
                || (k == "function_call_expression"
                    && a.field(i, "function").filter(|&f| matches!(a.kind(f), "name" | "qualified_name")).is_some_and(|f| {
                        let n = self.t(f).to_ascii_lowercase();
                        matches!(n.rsplit('\\').next().unwrap_or(""), "eval" | "extract" | "parse_str" | "mb_parse_str")
                    }));
            if writes_any {
                scopes.entry(h).or_default().poison.push(i);
            }
            if a.kind(h) == "program" && is_effect(k) {
                scopes.entry(h).or_default().effects.push(i);
            }
        }
        // how many of `v` (ascending) lie in lo..hi
        let count = |v: &[usize], lo: usize, hi: usize| v.partition_point(|&x| x < hi).saturating_sub(v.partition_point(|&x| x < lo));
        for (scope, sc) in &scopes {
            if sc.bail {
                continue;
            }
            for (var, at) in &sc.occ {
                if *var == "$this" || sc.captured.contains(var) || sc.by_ref.contains(var) {
                    continue;
                }
                let mut write: Option<usize> = None;
                let mut ok = true;
                for &v in at {
                    let p = a.p[v];
                    let is = |f: &str| a.field(p, f) == Some(v);
                    match a.kind(p) {
                        "assignment_expression" if is("left") && write.is_none() => write = Some(p),
                        "assignment_expression" if is("right") => {}
                        "member_call_expression" | "nullsafe_member_call_expression" | "member_access_expression" | "nullsafe_member_access_expression" if is("object") => {}
                        "binary_expression" | "return_statement" | "encapsed_string" => {}
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                let Some(w) = write.filter(|_| ok) else { continue };
                let stmt = a.p[w];
                if a.kind(stmt) != "expression_statement" {
                    continue;
                }
                let block = a.p[stmt];
                if !matches!(a.kind(block), "compound_statement" | "program" | "colon_block" | "case_statement" | "default_statement") {
                    continue;
                }
                let Some(new) = a.field(w, "right").filter(|&r| a.kind(r) == "object_creation_expression") else { continue };
                let Some(class) = a.children(new).into_iter().find(|&c| a.kind(c) != "comment").and_then(|c| self.class_key(c)) else { continue };
                let is_top = a.kind(*scope) == "program";
                let after = a.z[stmt];
                for &v in at {
                    let call = a.p[v];
                    if a.kind(call) != "member_call_expression" || a.field(call, "object") != Some(v) || a.field(call, "name").map_or(true, |n| a.kind(n) != "name") {
                        continue;
                    }
                    if !a.within(call, block) || call < after {
                        continue;
                    }
                    // the outermost loop around the call that does not hold the assignment
                    let d = loop_depth[block] as usize + usize::from(is_loop(a.kind(block)));
                    let around = loops.get(d).and_then(|l| l[..l.partition_point(|&x| x < call)].last().copied()).filter(|&l| a.within(call, l));
                    if count(&sc.poison, after, call) > 0 || around.is_some_and(|l| count(&sc.poison, l, a.z[l]) > 0) {
                        continue;
                    }
                    // At file level the variable is a global: any code that runs in between may rebind it
                    // (a loop runs the call itself again). What encloses the call runs after it.
                    if is_top && (around.is_some() || count(&sc.effects, after, call) > (eff_depth[call] - eff_depth[block]) as usize - usize::from(is_effect(a.kind(block)))) {
                        continue;
                    }
                    out.push((call, var.to_string(), class.clone()));
                }
            }
        }
    }
}

pub fn facts(root: Node, s: &[u8]) -> Facts {
    let mut p = P { a: Arena::new(root), s, scope: vec![], class: vec![], ns: Some(String::new()), shadow: HashSet::new(), uses: HashSet::new(), classes: HashSet::new(), funcs: HashSet::new() };
    let mut out = Facts::default();
    let len = p.a.n.len();
    (p.scope, p.class) = (vec![NONE; len], vec![NONE; len]);
    for i in 1..len {
        let up = p.a.p[i];
        if up != NONE {
            p.scope[i] = if is_scope(p.a.kind(up)) { up } else { p.scope[up] };
            p.class[i] = if is_class_like(p.a.kind(up)) { up } else { p.class[up] };
        }
    }
    // names
    let mut n_ns = 0;
    let mut count: HashMap<(bool, String), (usize, bool)> = HashMap::new();
    for i in 0..len {
        match p.a.kind(i) {
            "namespace_definition" => {
                n_ns += 1;
                let name = p.a.field(i, "name").map(|x| p.t(x).to_string()).unwrap_or_default();
                p.ns = (n_ns == 1).then_some(name);
            }
            k @ ("class_declaration" | "function_definition" | "interface_declaration" | "trait_declaration" | "enum_declaration") => {
                let Some(n) = p.a.field(i, "name") else { continue };
                let name = p.t(n).to_string();
                let parent = p.a.p[i];
                let flat = p.a.kind(parent) == "program" || (p.a.kind(parent) == "compound_statement" && p.a.parent_kind(parent) == "namespace_definition");
                let is_fn = k == "function_definition";
                if is_fn {
                    p.shadow.insert(name.to_ascii_lowercase());
                }
                let e = count.entry((is_fn, name.to_ascii_lowercase())).or_insert((0, true));
                e.0 += 1;
                e.1 &= flat;
                if is_fn {
                    p.funcs.insert(name);
                } else if k == "class_declaration" {
                    p.classes.insert(name);
                }
            }
            "const_element" => {
                if let Some(&n) = p.a.children(i).first() {
                    p.shadow.insert(p.t(n).to_ascii_lowercase());
                }
            }
            "namespace_use_clause" => {
                let name = match p.a.field(i, "alias") {
                    Some(x) => p.t(x),
                    None => p.a.children(i).first().map_or("", |&x| p.t(x)).rsplit('\\').next().unwrap_or(""),
                };
                let decl = p.a.up(i, |k| k == "namespace_use_declaration");
                let typed = p.a.n[i].child_by_field_name("type").is_some() || decl.is_some_and(|d| p.a.n[d].child_by_field_name("type").is_some());
                if typed {
                    p.shadow.insert(name.to_ascii_lowercase());
                } else {
                    p.uses.insert(name.to_string());
                }
            }
            _ => {}
        }
    }
    let solid = |is_fn: bool, n: &String| count.get(&(is_fn, n.to_ascii_lowercase())) == Some(&(1, true));
    p.classes = std::mem::take(&mut p.classes).into_iter().filter(|n| solid(false, n)).collect();
    p.funcs = std::mem::take(&mut p.funcs).into_iter().filter(|n| solid(true, n)).collect();

    let mut sites: Vec<(usize, String, String)> = Vec::new();
    for i in 0..len {
        let k = p.a.kind(i);
        let range = (p.a.n[i].start_byte(), p.a.n[i].end_byte());
        if is_include(k) {
            match p.a.children(i).into_iter().find(|&c| p.a.kind(c) != "comment").and_then(|c| p.eval(c, 0)) {
                Some(Val::Lit(t)) if !t.is_empty() => out.includes.push((range.0, "require", t)),
                Some(Val::At(u, rest)) => {
                    let anchor = match u {
                        0 => "__FILE__".to_string(),
                        1 => "__DIR__".to_string(),
                        n => format!("dirname(__DIR__, {})", n - 1),
                    };
                    out.includes.push((range.0, "requiredir", anchor + &rest));
                }
                _ => {}
            }
        } else if matches!(k, "member_call_expression" | "scoped_call_expression") {
            let obj = p.a.field(i, "object").filter(|&o| p.a.kind(o) == "variable_name");
            out.recv.insert(range, obj.map_or("?".to_string(), |o| p.t(o).to_string()));
        } else if k == "function_call_expression" {
            let f = p.a.field(i, "function");
            let placeholder = p.a.field(i, "arguments").is_some_and(|l| p.a.children(l).iter().any(|&c| p.a.kind(c) == "variadic_placeholder"));
            if placeholder {
                out.not_calls.insert(range);
                if let Some(f) = f.filter(|&f| p.a.kind(f) == "name" && p.ns.is_some() && p.funcs.contains(p.t(f))) {
                    out.binds.push((range.0, p.t(f).to_string(), "=fn".into()));
                }
            } else if let Some(n) = p.global_fn(i, false) {
                if let Some(&(_, pos)) = CALLABLE_ARG.iter().find(|x| x.0 == n) {
                    if let Some((name, of)) = p.args(i).and_then(|v| v.get(pos).copied()).and_then(|x| p.callable(x)) {
                        out.binds.push((range.0, name, of));
                    }
                }
            }
        }
    }
    p.receivers(&mut sites);
    // One bind answers for its variable on its line: only when every such call there agrees.
    let breaks: Vec<usize> = s.iter().enumerate().filter(|x| *x.1 == b'\n').map(|x| x.0).collect();
    let line = |b: usize| breaks.partition_point(|&x| x < b);
    let mut lines: HashMap<(String, usize), (usize, HashSet<String>, usize)> = HashMap::new();
    if !sites.is_empty() {
        for (call, v, class) in sites {
            let at = p.a.n[call].start_byte();
            let e = lines.entry((v, line(at))).or_insert((0, HashSet::new(), at));
            e.0 += 1;
            e.1.insert(class);
        }
        let mut all: HashMap<(String, usize), usize> = HashMap::new();
        for i in 0..len {
            if p.a.kind(i) == "member_call_expression" {
                if let Some(o) = p.a.field(i, "object").filter(|&o| p.a.kind(o) == "variable_name") {
                    *all.entry((p.t(o).to_string(), line(p.a.n[i].start_byte()))).or_default() += 1;
                }
            }
        }
        let mut v: Vec<(usize, String, String)> = lines
            .into_iter()
            .filter(|(k, (n, c, _))| c.len() == 1 && all.get(k) == Some(n))
            .map(|((v, _), (_, c, at))| (at, v, format!("=new:{}", c.into_iter().next().unwrap_or_default())))
            .collect();
        v.sort();
        out.binds.extend(v);
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Time of `f` at n and 4n (the best of several, so a busy machine only ever hides a ratio): linear
    /// is 4, n log n under 5, quadratic 16.
    pub fn scales(what: &str, n: usize, f: &dyn Fn(usize) -> Box<dyn Fn()>) {
        let (one, four) = (f(n), f(4 * n));
        let (mut a, mut b) = (f64::MAX, f64::MAX);
        let time = |g: &dyn Fn()| {
            let t = std::time::Instant::now();
            g();
            t.elapsed().as_secs_f64()
        };
        for _ in 0..8 {
            a = a.min(time(&*one));
            b = b.min(time(&*four));
            if b / a < 7.0 {
                return;
            }
        }
        panic!("{what}: {:.1} ms at {n}, {:.1} ms at {} — x{:.1} for 4x the input", a * 1e3, b * 1e3, 4 * n, b / a);
    }

    pub fn scales_on(what: &str, lang: tree_sitter::Language, n: usize, text: &dyn Fn(usize) -> String, pass: fn(Node, &[u8])) {
        scales(what, n, &|n| {
            let mut p = tree_sitter::Parser::new();
            p.set_language(&lang).unwrap();
            let src = text(n);
            let tree = p.parse(&src, None).unwrap();
            Box::new(move || pass(tree.root_node(), src.as_bytes()))
        });
    }

    #[test]
    fn php_passes_scale() {
        let each = |n: usize, f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<String>();
        let g = "<?php\nclass G { function run() {} }\n";
        let cases: Vec<(&str, Box<dyn Fn(usize) -> String>)> = vec![
            ("top-level new/run", Box::new(move |n| format!("{g}{}", each(n, &|i| format!("$g{i} = new G(); $g{i}->run();\n"))))),
            ("includes", Box::new(move |n| format!("{g}function t() {{ {} }}", each(n, &|i| format!("include 'x{i}.php'; $g{i} = new G(); $g{i}->run();\n"))))),
            ("one variable", Box::new(move |n| format!("{g}function t() {{ $g = new G(); {} }}", "$g->run();\n".repeat(n)))),
            ("one variable, top level", Box::new(move |n| format!("{g}$g = new G(); {}", "$g->run();\n".repeat(n)))),
            ("calls in a loop", Box::new(move |n| format!("{g}function t() {{ $g = new G(); while (c()) {{ {} }} }}", "$g->run(); f(); include $x;\n".repeat(n)))),
            ("many loops", Box::new(move |n| format!("{g}function t() {{ $g = new G(); {} }}", "while ($x) { $g->run(); }\n".repeat(n)))),
            ("nested loops", Box::new(move |n| format!("{g}function t() {{ {} {}{} }}", each(n, &|i| format!("$g{i} = new G();")), each(n, &|i| format!("while ($x) {{ $g{i}->run();")), "}".repeat(n)))),
            ("nested blocks", Box::new(move |n| format!("{g}function t() {{ $g = new G(); {}{} }}", "if ($x) { $g->run();".repeat(n), "}".repeat(n)))),
            ("long concatenation", Box::new(|n| format!("<?php\nfunction t($v) {{ $s = {}'x'; }}", "$v . ".repeat(n)))),
            ("long include path", Box::new(|n| format!("<?php\nrequire __DIR__ {};", ". '/a'".repeat(n)))),
            ("nested includes", Box::new(|n| format!("<?php\n{}1{};", "include (__DIR__ . ".repeat(n), ")".repeat(n)))),
            ("nested dirname", Box::new(|n| format!("<?php\nrequire {}__FILE__{};", "dirname(".repeat(n), ")".repeat(n)))),
            ("nested arrows", Box::new(|n| format!("<?php\n$f = {}1{};", "fn($a) => [$b, ".repeat(n), "]".repeat(n)))),
            ("nested closures", Box::new(move |n| format!("{g}$f = {}1{};", "function () use ($x) { $g = new G(); $g->run(); return ".repeat(n), "; }".repeat(n)))),
            ("callables in a concatenation", Box::new(|n| format!("<?php\nclass C {{ function m() {{ return {}1; }} }}", "add_action('i', [$this, 'm']) . ".repeat(n)))),
            ("nested callables", Box::new(|n| format!("<?php\n$x = {}1{};", "array_map(1 . ".repeat(n), ")".repeat(n)))),
            ("call chain", Box::new(|n| format!("<?php\n$x = f{};", "()".repeat(n)))),
            ("many callables", Box::new(move |n| format!("<?php\n{}{}", each(n, &|i| format!("function f{i}() {{}}\n")), each(n, &|i| format!("add_action('i', 'f{i}');\n"))))),
            ("many parameters", Box::new(move |n| format!("<?php\nfunction t({}) {{}}", each(n, &|i| format!("&$a{i}, "))))),
            ("calls on one line", Box::new(move |n| format!("{g}function t() {{ $g = new G(); {} }}", "$g->run();".repeat(n)))),
        ];
        for (what, text) in cases {
            scales_on(what, tree_sitter_php::LANGUAGE_PHP.into(), 2500, &*text, |r, s| {
                facts(r, s);
            });
        }
    }
}
