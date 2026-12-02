//! Functions passed as values in JS/TS, decided by oxc's scope analysis: an argument (or JSX attribute
//! value) that resolves to a file-level binding which is a function, or an import, and is never rebound.
//! Facts are `bind` references whose `of` starts with `=` (the kinds the store keeps; no class is named so):
//!   `=fn`                  `name`, a function of this file, is passed on `line`
//!   `=use:IMPORTED:FROM`   `name`, bound by importing IMPORTED from FROM, is passed on `line`
//!   `=export:NAME`         (on the definition) NAME imported from this file is the function `name`
use crate::parse::Geo;
use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_semantic::{ScopeFlags, Scoping, SemanticBuilder, SymbolId};
use oxc_span::{SourceType, Span};
use serde_json::{json, Value};
use std::collections::HashMap;

enum Fact {
    Local(Span),
    Use(String, String),
}

struct Vals<'x> {
    sc: &'x Scoping,
    facts: HashMap<SymbolId, Fact>,
    out: Vec<(Span, String, String)>,
    /// a `with`, or code built from text (`Function(…)`): any name may be rebound
    with: bool,
    /// `const m = require('x')`
    mods: HashMap<SymbolId, String>,
    /// global object properties assigned (None: some unknown one)
    globals: Vec<Option<String>>,
    /// properties of a required module assigned: (from, name or None)
    patched: Vec<(String, Option<String>)>,
}

/// The file-level binding of `id`, when nothing redeclares or assigns it.
fn solid(sc: &Scoping, id: &BindingIdentifier) -> Option<SymbolId> {
    let s = id.symbol_id.get()?;
    (sc.symbol_scope_id(s) == sc.root_scope_id() && sc.symbol_redeclarations(s).is_empty() && !sc.symbol_is_mutated(s)).then_some(s)
}

impl<'x> Vals<'x> {
    fn function(&mut self, f: &Function) {
        if let (Some(id), true) = (&f.id, f.body.is_some()) {
            if let Some(s) = solid(self.sc, id) {
                self.facts.insert(s, Fact::Local(f.span));
            }
        }
    }
    fn variables(&mut self, v: &VariableDeclaration) {
        for d in v.declarations.iter() {
            match (&d.id, &d.init) {
                (BindingPattern::BindingIdentifier(id), Some(Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_))) => {
                    if let Some(s) = solid(self.sc, id) {
                        self.facts.insert(s, Fact::Local(d.span));
                    }
                }
                (BindingPattern::BindingIdentifier(id), Some(e)) => {
                    if let (Some(m), Some(s)) = (self.required(e), id.symbol_id.get()) {
                        self.mods.insert(s, m);
                    }
                }
                // const { a, b: c } = require('x')
                (BindingPattern::ObjectPattern(o), Some(Expression::CallExpression(c))) => {
                    let Expression::Identifier(callee) = &c.callee else { continue };
                    let global = callee.reference_id.get().is_some_and(|r| !self.sc.has_binding(r));
                    let (true, true, Some(Argument::StringLiteral(from))) = (callee.name == "require", global, c.arguments.first()) else { continue };
                    for p in o.properties.iter() {
                        if let (PropertyKey::StaticIdentifier(k), BindingPattern::BindingIdentifier(id)) = (&p.key, &p.value) {
                            if let Some(s) = solid(self.sc, id).filter(|_| !p.computed) {
                                self.facts.insert(s, Fact::Use(k.name.to_string(), from.value.to_string()));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    fn free(&self, id: &IdentifierReference) -> bool {
        id.reference_id.get().is_some_and(|r| !self.sc.has_binding(r))
    }
    fn is_global(&self, e: &Expression) -> bool {
        matches!(e, Expression::Identifier(i) if matches!(i.name.as_str(), "globalThis" | "window" | "self" | "global") && self.free(i))
    }
    /// The module a `require('x')` call names.
    fn required(&self, e: &Expression) -> Option<String> {
        match e {
            Expression::CallExpression(c) => match (&c.callee, c.arguments.first()) {
                (Expression::Identifier(i), Some(Argument::StringLiteral(s))) if i.name == "require" && self.free(i) => Some(s.value.to_string()),
                _ => None,
            },
            Expression::Identifier(i) => {
                let s = i.reference_id.get().and_then(|r| self.sc.get_reference(r).symbol_id())?;
                self.mods.get(&s).cloned()
            }
            _ => None,
        }
    }
    fn assigned(&mut self, object: &Expression, name: Option<String>) {
        if self.is_global(object) {
            self.globals.push(name);
        } else if let Some(m) = self.required(object) {
            self.patched.push((m, name));
        }
    }
    fn value(&mut self, e: &Expression) {
        let Expression::Identifier(id) = e.get_inner_expression() else { return };
        let Some(s) = id.reference_id.get().and_then(|r| self.sc.get_reference(r).symbol_id()) else { return };
        match self.facts.get(&s) {
            Some(Fact::Local(_)) => self.out.push((id.span, id.name.to_string(), "=fn".into())),
            Some(Fact::Use(i, f)) => self.out.push((id.span, id.name.to_string(), format!("=use:{i}:{f}"))),
            None => {}
        }
    }
    fn args(&mut self, a: &[Argument]) {
        for x in a {
            if let Some(e) = x.as_expression() {
                self.value(e);
            }
        }
    }
    /// The local function an identifier reference names.
    fn local(&self, id: &IdentifierReference) -> Option<(String, Span)> {
        let s = id.reference_id.get().and_then(|r| self.sc.get_reference(r).symbol_id())?;
        match self.facts.get(&s) {
            Some(Fact::Local(sp)) => Some((id.name.to_string(), *sp)),
            _ => None,
        }
    }
    fn exports(&mut self, program: &Program) {
        let mut got: Vec<(Span, String, String)> = Vec::new();
        let mut esm = false;
        let mut add = |span: Span, name: String, exported: &str| got.push((span, name, format!("=export:{exported}")));
        let named = |m: &ModuleExportName| match m {
            ModuleExportName::IdentifierName(i) => Some(i.name.to_string()),
            ModuleExportName::IdentifierReference(i) => Some(i.name.to_string()),
            ModuleExportName::StringLiteral(_) => None,
        };
        let solid_fn = |id: &BindingIdentifier| {
            let s = id.symbol_id.get()?;
            match self.facts.get(&s) {
                Some(Fact::Local(sp)) => Some((id.name.to_string(), *sp)),
                _ => None,
            }
        };
        for st in program.body.iter() {
            esm |= st.is_module_declaration();
            match st {
                Statement::ExportDeclaration(e) => match &e.declaration {
                    Declaration::FunctionDeclaration(f) => {
                        if let Some((n, sp)) = f.id.as_ref().and_then(&solid_fn) {
                            add(sp, n.clone(), &n);
                        }
                    }
                    Declaration::VariableDeclaration(v) => {
                        for d in v.declarations.iter() {
                            if let BindingPattern::BindingIdentifier(id) = &d.id {
                                if let Some((n, sp)) = solid_fn(id) {
                                    add(sp, n.clone(), &n);
                                }
                            }
                        }
                    }
                    _ => {}
                },
                Statement::ExportNamedDeclaration(e) => {
                    for s in e.specifiers.iter().filter(|s| !s.export_kind.is_type()) {
                        if let (ModuleExportName::IdentifierReference(id), Some(x)) = (&s.local, named(&s.exported)) {
                            if let Some((n, sp)) = self.local(id) {
                                add(sp, n, &x);
                            }
                        }
                    }
                }
                Statement::ExportDefaultDeclaration(e) => match &e.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                        if let Some((n, sp)) = f.id.as_ref().and_then(&solid_fn) {
                            add(sp, n, "default");
                        }
                    }
                    ExportDefaultDeclarationKind::Identifier(id) => {
                        if let Some((n, sp)) = self.local(id) {
                            add(sp, n, "default");
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        // CommonJS: exactly one use of `module` (a top-level `module.exports = { f, g: f }`), none of `exports`.
        let free = |n: &str| self.sc.root_unresolved_references().iter().filter(|(k, _)| k.as_str() == n).map(|(_, v)| v.len()).sum::<usize>();
        if !esm && free("module") == 1 && free("exports") == 0 {
            for st in program.body.iter() {
                let Statement::ExpressionStatement(es) = st else { continue };
                let Expression::AssignmentExpression(a) = &es.expression else { continue };
                let AssignmentTarget::StaticMemberExpression(m) = &a.left else { continue };
                let is_exports = matches!(&m.object, Expression::Identifier(i) if i.name == "module") && m.property.name == "exports" && a.operator.is_assign();
                let (true, Expression::ObjectExpression(o)) = (is_exports, &a.right) else { continue };
                let mut props: Vec<(String, Option<(String, Span)>)> = Vec::new();
                let mut plain = true;
                for p in o.properties.iter() {
                    match p {
                        ObjectPropertyKind::ObjectProperty(p) if !p.computed => {
                            let PropertyKey::StaticIdentifier(k) = &p.key else {
                                plain = false;
                                break;
                            };
                            let f = match (&p.kind, &p.value) {
                                (PropertyKind::Init, Expression::Identifier(id)) => self.local(id),
                                _ => None,
                            };
                            props.push((k.name.to_string(), f));
                        }
                        _ => plain = false, // a spread or computed key may replace any property
                    }
                }
                if plain {
                    let mut times: HashMap<&str, usize> = HashMap::new();
                    for (k, _) in &props {
                        *times.entry(k).or_default() += 1;
                    }
                    for (k, f) in &props {
                        if let (Some((n, sp)), Some(1)) = (f, times.get(k.as_str())) {
                            add(*sp, n.clone(), k);
                        }
                    }
                }
            }
        }
        self.out.extend(got);
    }
}

impl<'a, 'x> Visit<'a> for Vals<'x> {
    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        match &it.left {
            AssignmentTarget::StaticMemberExpression(m) => self.assigned(&m.object, Some(m.property.name.to_string())),
            AssignmentTarget::ComputedMemberExpression(m) => {
                let name = match &m.expression {
                    Expression::StringLiteral(s) => Some(s.value.to_string()),
                    _ => None,
                };
                self.assigned(&m.object, name);
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, it);
    }
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.with |= matches!(&it.callee, Expression::Identifier(i) if i.name == "Function" && self.free(i));
        // Object.assign(globalThis, …), Object.defineProperty(window, …)
        let on_object = matches!(&it.callee, Expression::StaticMemberExpression(m) if matches!(&m.object, Expression::Identifier(i) if matches!(i.name.as_str(), "Object" | "Reflect")));
        if let Some(o) = it.arguments.first().and_then(|a| a.as_expression()).filter(|_| on_object) {
            let writes = matches!(&it.callee, Expression::StaticMemberExpression(m) if matches!(m.property.name.as_str(), "assign" | "defineProperty" | "defineProperties" | "set" | "setPrototypeOf"));
            if writes {
                self.assigned(o, None);
            }
        }
        self.args(&it.arguments);
        walk::walk_call_expression(self, it);
    }
    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        self.with |= matches!(&it.callee, Expression::Identifier(i) if i.name == "Function" && self.free(i));
        self.args(&it.arguments);
        walk::walk_new_expression(self, it);
    }
    fn visit_jsx_attribute(&mut self, it: &JSXAttribute<'a>) {
        if let Some(JSXAttributeValue::ExpressionContainer(c)) = &it.value {
            if let Some(e) = c.expression.as_expression() {
                self.value(e);
            }
        }
        walk::walk_jsx_attribute(self, it);
    }
    fn visit_with_statement(&mut self, it: &WithStatement<'a>) {
        self.with = true; // any name inside may be a property
        walk::walk_with_statement(self, it);
    }
}

pub fn facts(g: &Geo, program: &Program) -> Vec<Value> {
    let sem = SemanticBuilder::new().build(program);
    let sc = sem.semantic.scoping();
    // a direct eval can rebind anything
    if sc.root_scope_flags().contains(ScopeFlags::DirectEval) || sc.root_unresolved_references().iter().any(|(k, _)| k.as_str() == "eval") {
        return Vec::new();
    }
    let mut v = Vals { sc, facts: HashMap::new(), out: Vec::new(), with: false, mods: HashMap::new(), globals: Vec::new(), patched: Vec::new() };
    for st in program.body.iter() {
        match st {
            Statement::FunctionDeclaration(f) => v.function(f),
            Statement::VariableDeclaration(d) => v.variables(d),
            Statement::ExportDeclaration(e) => match &e.declaration {
                Declaration::FunctionDeclaration(f) => v.function(f),
                Declaration::VariableDeclaration(d) => v.variables(d),
                _ => {}
            },
            Statement::ExportDefaultDeclaration(e) => {
                if let ExportDefaultDeclarationKind::FunctionDeclaration(f) = &e.declaration {
                    v.function(f);
                }
            }
            Statement::ImportDeclaration(i) if !i.import_kind.is_type() => {
                for s in i.specifiers.iter().flatten() {
                    let (id, imported) = match s {
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => (&d.local, "default".to_string()),
                        ImportDeclarationSpecifier::ImportSpecifier(d) if !d.import_kind.is_type() => match &d.imported {
                            ModuleExportName::IdentifierName(n) => (&d.local, n.name.to_string()),
                            ModuleExportName::IdentifierReference(n) => (&d.local, n.name.to_string()),
                            ModuleExportName::StringLiteral(_) => continue,
                        },
                        _ => continue,
                    };
                    if let Some(s) = solid(sc, id) {
                        v.facts.insert(s, Fact::Use(imported, i.source.value.to_string()));
                    }
                }
            }
            _ => {}
        }
    }
    v.visit_program(program);
    if v.with {
        return Vec::new();
    }
    v.exports(program);
    // what is written through the global object, or through a required module, may be rebound
    let any_global = v.globals.iter().any(Option::is_none);
    let globals: std::collections::HashSet<&str> = v.globals.iter().flatten().map(String::as_str).collect();
    let any_of: std::collections::HashSet<&str> = v.patched.iter().filter(|p| p.1.is_none()).map(|p| p.0.as_str()).collect();
    let one_of: std::collections::HashSet<(&str, &str)> = v.patched.iter().filter_map(|p| Some((p.0.as_str(), p.1.as_deref()?))).collect();
    let sure = |n: &str, of: &str| match of.strip_prefix("=use:").and_then(|x| x.split_once(':')) {
        Some((i, from)) => !any_of.contains(from) && !one_of.contains(&(from, i)),
        None => !any_global && !globals.contains(n),
    };
    v.out
        .iter()
        .filter(|(_, n, of)| sure(n, of))
        .map(|(sp, n, of)| json!({ "name": n, "kind": "bind", "line": g.line(sp.start as usize), "of": of })).collect()
}

/// The facts of a TypeScript file (its symbols come from tree-sitter); none when oxc cannot parse it.
pub fn typescript_facts(path: &str, src: &str) -> Vec<Value> {
    let p = path.to_ascii_lowercase();
    if p.ends_with(".d.ts") || p.ends_with(".d.mts") || p.ends_with(".d.cts") {
        return Vec::new();
    }
    let st = if p.ends_with(".tsx") { SourceType::tsx() } else { SourceType::ts() };
    crate::deep::on_deep_stack(src, || {
        let alloc = Allocator::default();
        let r = Parser::new(&alloc, src, st).parse();
        if r.fatal_error || r.diagnostics.has_errors() {
            return Vec::new();
        }
        facts(&Geo::new(src), &r.program)
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_pass_scales() {
        let each = |n: usize, f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<String>();
        let fns = move |n: usize| each(n, &|i| format!("function f{i}() {{}}\n"));
        let cases: Vec<(&str, Box<dyn Fn(usize) -> String>)> = vec![
            ("many values", Box::new(move |n| format!("{}{}", fns(n), each(n, &|i| format!("apply(f{i});\n"))))),
            ("big module.exports", Box::new(move |n| format!("{}module.exports = {{ {} }};", fns(n), each(n, &|i| format!("f{i}, "))))),
            ("big export list", Box::new(move |n| format!("{}export {{ {} }};", fns(n), each(n, &|i| format!("f{i}, "))))),
            ("patched modules", Box::new(move |n| format!("{}{}", each(n, &|i| format!("const {{ f{i} }} = require('m{i}');\n")), each(n, &|i| format!("require('m{i}').f{i} = 1; apply(f{i}); window.f{i} = 1;\n"))))),
            ("one function, many uses", Box::new(move |n| format!("{}{}", fns(1), "apply(f0);\n".repeat(n)))),
        ];
        for (what, text) in cases {
            let time = |n: usize| {
                let src = text(n);
                let alloc = Allocator::default();
                let r = Parser::new(&alloc, &src, SourceType::ts()).parse();
                let g = Geo::new(&src);
                (0..8)
                    .map(|_| {
                        let t = std::time::Instant::now();
                        facts(&g, &r.program);
                        t.elapsed().as_secs_f64()
                    })
                    .fold(f64::MAX, f64::min)
            };
            // linear is 4, quadratic 16
            let ratio = (0..3).map(|_| time(10_000) / time(2500)).fold(f64::MAX, f64::min);
            assert!(ratio < 8.0, "{what}: x{ratio:.1} for 4x the input");
        }
    }
}
