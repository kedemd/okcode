//! The JS-facing dispatch: method name + JSON args → the `Workspace` method.
//!
//! The binding calls `Workspace::call(method, args)` for every API method (args exactly as the JS
//! caller passed them, JSON-converted). Option structs are deserialised here with serde defaults,
//! so a verb's opts struct (in the verb's own file) changes without touching this file. A panic in
//! a method is caught by the binding and becomes a JS error.
use super::edit::{EditBatchArgs, EditOpts, WriteAtOpts, WriteWholeOpts};
use super::graph::{AskOpts, ImportersOpts, MentionsOpts, PackagesOpts, RefsOpts};
use super::lookup::{FilesOpts, FindOpts, OutlineOpts, ReadFileOpts, ReadOpts, StructureOpts, SymbolsOpts};
use super::scan::{RefreshOpts, SyncOpts};
use super::Workspace;
use crate::error::{Error, Result};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

/// Every method name the JS api object exposes as a function (lib/workspace.js METHODS), in order.
/// `isLibraryPath` and `scanWarnings` are sync in JS; the binding calls them on the JS thread.
pub const METHODS: &[&str] = &[
    "refresh", "scanWarnings", "sync", "flush", "structure", "packages", "package", "find", "ask", "files", "symbols",
    "outline", "mentions", "grep", "isLibraryPath", "glob", "refs", "importers", "read", "readFile", "readAt", "editBatch",
    "edit", "writeAt", "writeWholeFile", "syntaxCheck", "stats", "close", "callers", "callees", "impact", "coverage", "docs", "subtypes", "supertypes",
];
pub const SYNC_METHODS: &[&str] = &["isLibraryPath", "scanWarnings"];
/// The methods that never read a symbol: they run without loading them.
const SYMBOL_FREE: &[&str] = &["refresh", "scanWarnings", "sync", "flush", "grep", "isLibraryPath", "glob", "close", "callers", "callees", "coverage", "docs", "subtypes", "supertypes", "symbols", "outline", "readFile", "readAt", "impact", "importers", "refs", "find", "mentions", "read"];

fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or(Value::Null)
}

/// JS `String(x)` for a path-ish argument (undefined/null → "").
fn s(args: &[Value], i: usize) -> String {
    match args.get(i) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

/// An options object; missing/null → defaults.
fn o<T: DeserializeOwned + Default>(args: &[Value], i: usize) -> Result<T> {
    match args.get(i) {
        None | Some(Value::Null) => Ok(T::default()),
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| Error::msg(format!("bad options: {e}"))),
    }
}

/// impact of a symbol: depth null is depth not given.
fn no_null_depth(mut v: Value) -> Value {
    if let Some(m) = v.as_object_mut().filter(|m| m.get("depth").is_some_and(Value::is_null)) {
        m.remove("depth");
    }
    v
}

impl Workspace {
    pub fn call(&self, method: &str, args: &[Value]) -> Result<Value> {
        if method == "close" {
            return self.close();
        }
        // close() is final: a call after it is refused; one in flight holds close() until it is done
        let Some(_in) = self.gate.enter() else {
            return Err(Error::code("OKCODE_CLOSED", format!("workspace \"{}\" is closed", self.id)));
        };
        self.call_open(method, args)
    }

    fn call_open(&self, method: &str, args: &[Value]) -> Result<Value> {
        // Symbols are loaded on first need (see `ensure_symbols`). Every verb gets them except the few
        // that only ever look at files, so a verb that reads symbols can never see an unloaded record.
        if !SYMBOL_FREE.contains(&method) && !self.unindexed {
            if std::env::var("OKCODE_TRACE_SYMBOLS").is_ok() { eprintln!("TRACE gate {method}"); }
            self.ensure_symbols()?;
            crate::trace_mark("ensure_symbols");
        }
        let _checked = self.freshen(method, args);
        crate::trace_mark("freshen");
        let out = self.call_checked(method, args);
        crate::trace_mark(method);
        // A file (or a name in one) that is not there: perhaps it is by now.
        if matches!(method, "read" | "readFile" | "readAt" | "outline" | "symbols") && super::fresh::missed(&out) && self.freshen_miss() {
            return self.call_checked(method, args);
        }
        out
    }

    fn call_checked(&self, method: &str, args: &[Value]) -> Result<Value> {
        match method {
            "refresh" => self.refresh(o::<RefreshOpts>(args, 0)?),
            "scanWarnings" => Ok(self.scan_warnings()),
            "sync" => self.sync(o::<SyncOpts>(args, 0)?),
            "flush" => self.flush_explicit(),
            "structure" => self.structure(o::<StructureOpts>(args, 0)?),
            "packages" => self.packages(o::<PackagesOpts>(args, 0)?),
            "package" => self.package(&s(args, 0)),
            "find" => self.find(&arg(args, 0), o::<FindOpts>(args, 1)?),
            "ask" => self.ask(&arg(args, 0), o::<AskOpts>(args, 1)?),
            "files" => self.files(o::<FilesOpts>(args, 0)?),
            "symbols" => self.symbols(&s(args, 0), o::<SymbolsOpts>(args, 1)?),
            "outline" => self.outline(&s(args, 0), o::<OutlineOpts>(args, 1)?),
            "mentions" => self.mentions(&s(args, 0), o::<MentionsOpts>(args, 1)?),
            "grep" => self.grep(&arg(args, 0), &arg(args, 1)),
            "isLibraryPath" => Ok(json!(self.is_library_path(&s(args, 0)))),
            "glob" => self.glob(&arg(args, 0), &arg(args, 1)),
            "refs" => self.refs(&arg(args, 0), o::<RefsOpts>(args, 1)?),
            "importers" => self.importers(&s(args, 0), o::<ImportersOpts>(args, 1)?),
            "read" => self.read(&arg(args, 0), o::<ReadOpts>(args, 1)?),
            "readFile" => self.read_file(&s(args, 0), o::<ReadFileOpts>(args, 1)?),
            "readAt" => self.read_at(&s(args, 0), arg(args, 1), arg(args, 2), args.get(3).and_then(Value::as_str).map(String::from)),
            "editBatch" => self.edit_batch(o::<EditBatchArgs>(args, 0)?),
            "edit" => self.edit(&arg(args, 0), args.get(1).cloned(), o::<EditOpts>(args, 2)?),
            "writeAt" => self.write_at(&s(args, 0), arg(args, 1), arg(args, 2), args.get(3).cloned(), o::<WriteAtOpts>(args, 4)?),
            "writeWholeFile" => self.write_whole_file(&s(args, 0), &s(args, 1), o::<WriteWholeOpts>(args, 2)?),
            "syntaxCheck" => self.syntax_check(&s(args, 0)),
            "stats" => self.stats(),
            "callers" => self.callers(&s(args, 0), o::<super::calls::CallersOpts>(args, 1)?),
            "callees" => self.callees(&s(args, 0)),
            "docs" => self.docs(&s(args, 0)),
            "subtypes" => self.subtypes(&s(args, 0), o::<super::calls_types::TypesOpts>(args, 1)?),
            "supertypes" => self.supertypes(&s(args, 0), o::<super::calls_types::TypesOpts>(args, 1)?),
            // impact({ since, depth, … }) | impact("symbol", { depth, limit })
            "impact" => match args.first() {
                Some(Value::String(q)) => match super::impact_symbol::bad_depth(q, &arg(args, 1)) {
                    Some(no) => Ok(no),
                    None => self.impact_symbol(q, o::<super::calls::ImpactOpts>(&[no_null_depth(arg(args, 1))], 0)?),
                },
                Some(v) if v["symbol"].as_str().is_some_and(|q| !q.trim().is_empty()) => match super::impact_symbol::bad_depth(v["symbol"].as_str().unwrap_or(""), v) {
                    Some(no) => Ok(no),
                    None => self.impact(o::<super::calls::ImpactOpts>(&[no_null_depth(v.clone())], 0)?),
                },
                _ => self.impact(o::<super::calls::ImpactOpts>(args, 0)?),
            },
            "coverage" => self.coverage(o::<super::coverage::CoverageOpts>(args, 0)?),
            "close" => self.close(),
            other => Err(Error::msg(format!("workspace has no method {other}"))),
        }
    }
}

/// The pure functions workspace.js exports beside openWorkspace (compileGitignore is a closure in
/// JS: the binding's JS layer wraps `gitignoreMatches(text, rel)`).
pub fn call_pure(name: &str, args: &[Value]) -> Result<Value> {
    use super::{edit, lookup, scan};
    match name {
        "gitignoreMatches" => Ok(json!(scan::Gitignore::compile(&s(args, 0)).matches(&s(args, 1)))),
        "carveRegions" => Ok(Value::Array(lookup::carve_regions(arg(args, 0).as_array().map(Vec::as_slice).unwrap_or(&[])))),
        "splitPiece" => {
            let n = |i: usize| arg(args, i).as_f64().unwrap_or(0.0) as usize;
            let out = lookup::split_piece(n(0), n(1), &s(args, 2), n(3));
            Ok(Value::Array(out.into_iter().map(|(a, b)| json!([a, b])).collect()))
        }
        "classifyCommit" => Ok(json!(edit::classify_commit(&arg(args, 0)))),
        "parseRange" => Ok(match lookup::parse_range(&s(args, 0)) {
            Some(r) => json!({"file": r.file, "from": r.from, "to": r.to}),
            None => Value::Null,
        }),
        other => Err(Error::msg(format!("workspace.js exports no {other}"))),
    }
}
