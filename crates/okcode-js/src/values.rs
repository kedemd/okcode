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
    with: bool,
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
                    for (k, f) in &props {
                        if let (Some((n, sp)), 1) = (f, props.iter().filter(|x| x.0 == *k).count()) {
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
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.args(&it.arguments);
        walk::walk_call_expression(self, it);
    }
    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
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
    let mut v = Vals { sc, facts: HashMap::new(), out: Vec::new(), with: false };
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
    v.out.iter().map(|(sp, n, of)| json!({ "name": n, "kind": "bind", "line": g.line(sp.start as usize), "of": of })).collect()
}

/// The facts of a TypeScript file (its symbols come from tree-sitter); none when oxc cannot parse it.
pub fn typescript_facts(path: &str, src: &str) -> Vec<Value> {
    let p = path.to_ascii_lowercase();
    if p.ends_with(".d.ts") || p.ends_with(".d.mts") || p.ends_with(".d.cts") {
        return Vec::new();
    }
    let st = if p.ends_with(".tsx") { SourceType::tsx() } else { SourceType::ts() };
    let alloc = Allocator::default();
    let r = Parser::new(&alloc, src, st).parse();
    if r.fatal_error || r.diagnostics.has_errors() {
        return Vec::new();
    }
    facts(&Geo::new(src), &r.program)
}
