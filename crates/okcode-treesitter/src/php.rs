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
fn is_call(k: &str) -> bool {
    matches!(k, "function_call_expression" | "member_call_expression" | "nullsafe_member_call_expression" | "scoped_call_expression" | "object_creation_expression")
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
    fn global_fn(&self, call: usize) -> Option<String> {
        let f = self.a.field(call, "function")?;
        let t = self.t(f).to_ascii_lowercase();
        match self.a.kind(f) {
            "name" => (!self.shadow.contains(&t)).then_some(t),
            "qualified_name" => t.strip_prefix('\\').filter(|x| !x.contains('\\')).map(String::from),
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
                (bare == "DIRECTORY_SEPARATOR" && (t != bare || !self.shadow.contains("directory_separator"))).then(|| Val::Lit("/".into()))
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
                let f = self.global_fn(i)?;
                let args = self.args(i)?;
                let Val::At(u, rest) = self.eval(*args.first()?, depth + 1)? else { return None };
                match (f.as_str(), args.len()) {
                    ("dirname", 1) => Some(dirname_at(u, &rest)),
                    ("dirname", 2) => {
                        let n: u32 = (self.a.kind(args[1]) == "integer").then(|| self.t(args[1]).parse().ok())??;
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
        let t = self.t(i);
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
        let f = self.a.up(i, is_scope)?;
        if self.a.kind(f) != "method_declaration" {
            return None;
        }
        if need_this && self.a.children(f).iter().any(|&c| self.a.kind(c) == "static_modifier") {
            return None;
        }
        let c = self.a.up(f, is_class_like)?;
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
                if txt(self.a.n[i].child_by_field_name("operator")?, self.s) != "." || self.t(l) != "__NAMESPACE__" {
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

    /// The variables of one scope certainly holding `new C()` at a `$v->m()` call: (call, variable, class key).
    fn receivers(&self, scope: usize, out: &mut Vec<(usize, String, String)>) {
        let a = &self.a;
        let mut occ: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut captured: HashSet<&str> = HashSet::new();
        let mut poison: Vec<usize> = Vec::new();
        let mut calls: Vec<usize> = Vec::new();
        let mut i = scope + 1;
        while i < a.z[scope] {
            let k = a.kind(i);
            if is_scope(k) || is_class_like(k) {
                // an arrow function reads everything, a closure what its `use` names
                if matches!(k, "arrow_function" | "anonymous_function") {
                    let within = if k == "arrow_function" { i..a.z[i] } else { a.children(i).into_iter().find(|&c| a.kind(c) == "anonymous_function_use_clause").map_or(0..0, |c| c..a.z[c]) };
                    captured.extend(within.filter(|&x| a.kind(x) == "variable_name").map(|x| self.t(x)));
                }
                // `new class($g)`: the constructor may take it by reference
                if k == "anonymous_class" {
                    for c in a.children(i).into_iter().filter(|&c| a.kind(c) == "arguments") {
                        captured.extend((c..a.z[c]).filter(|&x| a.kind(x) == "variable_name").map(|x| self.t(x)));
                    }
                }
                i = a.z[i];
                continue;
            }
            match k {
                "goto_statement" | "named_label_statement" => return,
                // both can create any variable in this scope, at any time
                "dynamic_variable_name" => return,
                "variable_name" => occ.entry(self.t(i)).or_default().push(i),
                _ if is_include(k) => {
                    poison.push(i);
                    calls.push(i);
                }
                _ if is_call(k) => {
                    calls.push(i);
                    if let Some(f) = a.field(i, "function").filter(|_| k == "function_call_expression") {
                        let n = self.t(f).to_ascii_lowercase();
                        if matches!(n.rsplit('\\').next().unwrap_or(""), "eval" | "extract" | "parse_str" | "mb_parse_str") {
                            poison.push(i);
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        // by-reference parameters and captures alias the variable to something outside
        let mut by_ref: HashSet<&str> = HashSet::new();
        for c in a.children(scope) {
            match a.kind(c) {
                "formal_parameters" => {
                    for p in a.children(c) {
                        let name = (p..a.z[p]).find(|&x| a.kind(x) == "variable_name");
                        let refd = a.children(p).iter().any(|&x| matches!(a.kind(x), "reference_modifier" | "by_ref"));
                        if let (Some(n), true) = (name, refd) {
                            by_ref.insert(self.t(n));
                        }
                    }
                }
                "anonymous_function_use_clause" => {
                    by_ref.extend((c..a.z[c]).filter(|&x| a.kind(x) == "variable_name" && a.parent_kind(x) == "by_ref").map(|x| self.t(x)));
                }
                _ => {}
            }
        }
        for (var, at) in occ {
            if var == "$this" || captured.contains(var) || by_ref.contains(var) {
                continue;
            }
            let mut write: Option<usize> = None;
            let mut ok = true;
            for &v in &at {
                // parameters and `use` names are handled above
                if a.up(v, |k| matches!(k, "formal_parameters" | "anonymous_function_use_clause")).is_some_and(|x| a.p[x] == scope) {
                    continue;
                }
                let p = a.p[v];
                let is = |f: &str| a.field(p, f) == Some(v);
                match a.kind(p) {
                    "assignment_expression" if is("left") && write.is_none() => write = Some(p),
                    "assignment_expression" if is("right") => {}
                    "member_call_expression" | "nullsafe_member_call_expression" | "member_access_expression" | "nullsafe_member_access_expression" if is("object") => {}
                    "binary_expression" | "return_statement" | "encapsed_string" => {}
                    _ => ok = false,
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
            let is_top = a.kind(scope) == "program";
            for &v in &at {
                let call = a.p[v];
                if a.kind(call) != "member_call_expression" || a.field(call, "object") != Some(v) || a.field(call, "name").map_or(true, |n| a.kind(n) != "name") {
                    continue;
                }
                if !a.within(call, block) || call < a.z[stmt] {
                    continue;
                }
                // something that may run between the assignment and this call
                let between = |e: usize| {
                    if e == call || a.within(e, stmt) || (is_call(a.kind(e)) && a.within(call, e) && !poison.contains(&e)) {
                        return false;
                    }
                    if e >= a.z[stmt] && e < call {
                        return true;
                    }
                    let mut x = a.p[call];
                    while x != NONE && x != block {
                        if is_loop(a.kind(x)) && a.within(e, x) {
                            return true;
                        }
                        x = a.p[x];
                    }
                    false
                };
                // at file level the variable is a global: any call may rebind it
                if poison.iter().any(|&e| between(e)) || (is_top && calls.iter().any(|&e| between(e))) {
                    continue;
                }
                out.push((call, var.to_string(), class.clone()));
            }
        }
    }
}

pub fn facts(root: Node, s: &[u8]) -> Facts {
    let mut p = P { a: Arena::new(root), s, ns: Some(String::new()), shadow: HashSet::new(), uses: HashSet::new(), classes: HashSet::new(), funcs: HashSet::new() };
    let mut out = Facts::default();
    let len = p.a.n.len();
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
            } else if let Some(n) = p.global_fn(i) {
                if let Some(&(_, pos)) = CALLABLE_ARG.iter().find(|x| x.0 == n) {
                    if let Some((name, of)) = p.args(i).and_then(|v| v.get(pos).copied()).and_then(|x| p.callable(x)) {
                        out.binds.push((range.0, name, of));
                    }
                }
            }
        }
        if is_scope(k) {
            p.receivers(i, &mut sites);
        }
    }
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
