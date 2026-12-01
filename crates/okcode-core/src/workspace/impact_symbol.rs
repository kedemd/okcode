//! impact('symbol'): what changing ONE definition touches — its callers by level, the test files among
//! them and the docs naming it, over the stored call graph. A name several definitions carry is never
//! merged: the candidates come back and the caller picks one. Call sites bound only by name are in
//! `nameOnly`, PHP callers bound because the workspace has one definition of the name in `uniqueName`, and
//! the places it is passed as a value in `valueReferences`, all apart from the callers.
//!
//! What the answer does NOT hold is part of it: `reasons` ({ code, text }) are what may be missing for
//! THIS symbol, `scope` the edge kinds walked and not walked for any; `complete` is true only with no
//! reason and nothing left out of the scope, so it is false as long as a kind is not covered.
//! A new edge kind (value references, say) joins by moving from `SCOPE_MISSING` to `SCOPE_WALKED`.
use super::calls::{expand_calls, is_kind, is_test_file, mentions_of, php_mismatch, walk_callers, ImpactOpts, Walk};
use super::php_calls::UNIQUE;
use super::coverage::{state_of, State};
use super::Workspace;
use crate::error::{Error, Result};
use crate::store::Store;
use serde_json::{json, Value};
use std::collections::HashSet;

/// Edge kinds walked, and (kind, what it is) not walked.
const SCOPE_WALKED: &[&str] = &["call"];
const SCOPE_MISSING: &[(&str, &str)] = &[
    ("value-reference", "a function passed, stored or aliased as a value"),
    ("dynamic", "computed and reflective calls (obj[name]())"),
    ("other-reference", "uses that are not calls (types, strings, generated code)"),
];

/// Candidates and name-only sites listed (both are counted further).
const CANDIDATES_SHOWN: usize = 50;
/// Test files of name-only sites listed (`testsTotal` counts them all).
const TESTS_SHOWN: usize = 20;
/// The look at the walked callers' names: names, rows of one, rows in all (more: "at least").
const DEEP_NAMES: usize = 200;
const DEEP_ROWS_OF_A_NAME: usize = 500;
const DEEP_ROWS: usize = 5000;
/// Walked callers whose supertypes are read (more: "at least").
const MEMBERS_CHECKED: usize = 200;
const NAME_ONLY_SHOWN: usize = 100;
/// Stored rows of one name read (more: reported as "at least").
const ROWS_OF_A_NAME: usize = 5000;


/// The refusal of a depth that is not a whole number >= 1 (more than 5 is 5, as for callers); None = fine.
pub(crate) fn bad_depth(symbol: &str, opts: &Value) -> Option<Value> {
    let d = opts.get("depth").filter(|d| !d.is_null())?;
    if d.as_f64().is_some_and(|f| f >= 1.0 && f.fract() == 0.0) {
        return None;
    }
    Some(json!({ "ok": false, "symbol": symbol, "reason": format!("depth must be a whole number from 1 to 5, not {d}") }))
}

/// One definition: every row of one `rel#path` (overload signatures share it).
struct Def {
    file: String,
    path: String,
    name: String,
    kind: String,
    /// (first, last) line of each row
    lines: Vec<(i64, i64)>,
}
impl Def {
    fn key(&self) -> String {
        format!("{}#{}", self.file, self.path)
    }
}

impl Workspace {
    /// The definitions `query` can mean, all of them: `file#path` (the file exactly, else as a path
    /// suffix), `Class.member` (also under an outer name), or a bare name wherever it is defined.
    fn definitions(&self, store: &Store, query: &str) -> Result<(Vec<Def>, bool)> {
        let (file, path) = match query.split_once('#') {
            Some((f, p)) => (Some(f.trim_start_matches("./")).filter(|f| !f.is_empty()), p),
            None => (None, query),
        };
        let name = path.rsplit('.').next().unwrap_or(path);
        if name.is_empty() {
            return Ok((Vec::new(), false));
        }
        let (rows, cut) = store.symbols_named(name, ROWS_OF_A_NAME)?;
        let str_of = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
        let int = |r: &Value, k: &str| r.get(k).and_then(Value::as_f64).unwrap_or(0.0) as i64;
        let mut defs: indexmap::IndexMap<String, Def> = indexmap::IndexMap::new();
        for r in &rows {
            let Some(f) = str_of(r, "file") else { continue };
            let p = str_of(r, "path").unwrap_or_else(|| name.to_string());
            let d = defs.entry(format!("{f}#{p}")).or_insert_with(|| Def { file: f, path: p, name: name.to_string(), kind: str_of(r, "kind").unwrap_or_default(), lines: Vec::new() });
            d.lines.push((int(r, "lineStart"), int(r, "lineEnd")));
        }
        let mut hits: Vec<Def> = defs.into_values().collect();
        if let Some(f) = file {
            let exact = hits.iter().any(|d| d.file == f);
            let tail = format!("/{f}");
            hits.retain(|d| if exact { d.file == f } else { d.file.ends_with(&tail) });
        }
        // Inside a named file the exact path is the one meant (`a.js#save`, next to `a.js#Repo.save`);
        // without one a bare name is every definition of it.
        if path.contains('.') || (file.is_some() && hits.iter().any(|d| d.path == path)) {
            let tail = format!(".{path}");
            let exact_only = file.is_some() && hits.iter().any(|d| d.path == path);
            hits.retain(|d| d.path == path || (!exact_only && d.path.ends_with(&tail)));
        }
        for d in &mut hits {
            d.lines.sort_unstable();
        }
        hits.sort_by(|a, b| (&a.file, a.lines.first(), &a.path).cmp(&(&b.file, b.lines.first(), &b.path)));
        Ok((hits, cut))
    }

    pub(crate) fn impact_symbol(&self, query: &str, o: ImpactOpts) -> Result<Value> {
        let no = |reason: String| Ok(json!({ "ok": false, "symbol": query, "reason": reason }));
        if o.since.as_deref().is_some_and(|s| !s.is_empty()) || o.diff.is_some() {
            return no("impact takes a symbol or a change (since / diff), not both".into());
        }
        if self.unindexed {
            return Err(Error::code("OKCODE_NOT_INDEXED", format!("workspace \"{}\" is not indexed — impact needs an index", self.id)));
        }
        let query = query.trim();
        if query.is_empty() {
            return no("impact needs a symbol name".into());
        }
        self.ensure_open_files()?;
        let store = self.store.clone().ok_or_else(|| Error::msg("impact needs a store"))?;
        let (mut hits, mut cut) = self.definitions(&store, query)?;
        // the named definitions as their files are now
        let mut files: Vec<String> = hits.iter().map(|d| d.file.clone()).collect();
        files.dedup();
        files.truncate(CANDIDATES_SHOWN);
        let v = self.verify(&files, false)?;
        if !v.changed.is_empty() || !v.gone.is_empty() {
            self.flush()?;
            (hits, cut) = self.definitions(&store, query)?;
        }
        self.calls_sync()?;
        if hits.is_empty() {
            return no(format!("no symbol named \"{query}\" in this workspace"));
        }
        if hits.len() > 1 {
            let shown: Vec<Value> =
                hits.iter().take(CANDIDATES_SHOWN).map(|d| json!({ "symbol": d.key(), "kind": d.kind, "file": d.file, "line": d.lines[0].0 })).collect();
            return Ok(json!({
                "ok": false,
                "symbol": query,
                "ambiguous": true,
                "reason": format!("\"{query}\" is {}{} definitions — name one of them as file#symbol", if cut { "at least " } else { "" }, hits.len()),
                "total": hits.len(),
                "atLeast": cut,
                "candidates": shown,
            }));
        }
        let d = hits.remove(0);
        let key = d.key();
        // One more than asked: the definition itself (recursion, a cycle) is not one of its callers.
        let mut reasons: Vec<(&str, String)> = Vec::new();
        let Walk { sure: w, unique, .. } = walk_callers(&store, &[(key.clone(), d.name.clone())], o.depth, false, o.limit + 1)?;
        let recursive = w.nodes.contains_key(&key);
        let mut capped = w.capped;
        let mut callers: Vec<&super::calls::Node> = w.nodes.iter().filter(|(k, _)| **k != key).map(|(_, n)| n).collect();
        if callers.len() > o.limit {
            callers.truncate(o.limit);
            capped = true;
        }
        let who = |file: &str, caller: Option<&str>| format!("{file}#{}", caller.unwrap_or("(top level)"));
        let mut tests: indexmap::IndexSet<String> = indexmap::IndexSet::new();
        if is_test_file(&d.file) {
            tests.insert(d.file.clone());
        }
        let mut levels = vec![0usize; o.depth];
        let mut impacted = Vec::new();
        for n in &callers {
            let test = is_test_file(&n.file);
            if test {
                tests.insert(n.file.clone());
            }
            levels[n.depth - 1] += 1;
            impacted.push(json!({
                "caller": who(&n.file, n.caller.as_deref()), "file": n.file, "line": n.line, "depth": n.depth,
                "sites": n.sites, "via": n.via, "calls": n.calls, "test": test,
            }));
        }
        // Callers past the depth (a walk that stopped at its limit has none to ask): any resolved caller of the last level that the walk has not seen.
        let walked: HashSet<String> = callers.iter().filter_map(|n| n.caller.as_ref().map(|c| format!("{}#{c}", n.file))).collect();
        let mut depth_cut = false;
        for n in callers.iter().filter(|n| !capped && n.depth == o.depth) {
            let Some(c) = &n.caller else { continue };
            let rows = expand_calls(store.calls_where("target", &format!("{}#{c}", n.file), None)?.0);
            let seen = |r: &Value| {
                let k = format!("{}#{}", r["file"].as_str().unwrap_or(""), r["caller"].as_str().unwrap_or(""));
                k == key || w.nodes.contains_key(&k)
            };
            if rows.iter().any(|r| r["status"] == "resolved" && !seen(r)) {
                depth_cut = true;
                break;
            }
        }
        let levels: Vec<Value> = levels.iter().enumerate().filter(|(_, n)| **n > 0).map(|(i, n)| json!({ "depth": i + 1, "callers": n })).collect();
        // Sites that call this NAME and bound to no definition: they may call this one.
        let (rows, rows_cut) = store.calls_where("name", &d.name, Some(ROWS_OF_A_NAME))?;
        let loose: Vec<Value> = expand_calls(rows).into_iter().filter(|r| r["status"] == "ambiguous" && !php_mismatch(r, &d.path)).collect();
        let mut loose_tests: indexmap::IndexSet<String> = indexmap::IndexSet::new();
        for r in &loose {
            if let Some(f) = r["file"].as_str().filter(|f| is_test_file(f) && !tests.contains(*f)) {
                loose_tests.insert(f.to_string());
            }
        }
        let (named, named_cut) = store.symbols_named(&d.name, ROWS_OF_A_NAME)?;
        let shown: Vec<Value> = loose
            .iter()
            .skip(o.ambiguous_offset)
            .take(o.ambiguous_limit.unwrap_or(NAME_ONLY_SHOWN))
            .map(|r| {
                let f = r["file"].as_str().unwrap_or("");
                json!({ "caller": who(f, r["caller"].as_str()), "file": f, "line": r["line"], "recv": r["recv"], "test": is_test_file(f) })
            })
            .collect();
        // The same for every caller walked, each NAME read once: counted, never followed, and bounded (names,
        // rows a name, rows in all). A walk that stopped at its limit is incomplete already: not looked at.
        let mut by_name: indexmap::IndexMap<String, usize> = indexmap::IndexMap::new();
        for k in walked.iter().filter(|_| !capped) {
            let name = k.split_once('#').map_or("", |(_, p)| p).rsplit('.').next().unwrap_or("").to_string();
            if name != d.name {
                *by_name.entry(name).or_default() += 1;
            }
        }
        by_name.sort_keys();
        let (mut deep_sites, mut deep_callers, mut deep_rows) = (0usize, 0usize, 0usize);
        let mut deep_cut = by_name.len() > DEEP_NAMES;
        let mut deep_tests: indexmap::IndexSet<String> = indexmap::IndexSet::new();
        for (name, n) in by_name.iter().take(DEEP_NAMES) {
            let room = DEEP_ROWS.saturating_sub(deep_rows).min(DEEP_ROWS_OF_A_NAME);
            if room == 0 {
                deep_cut = true;
                break;
            }
            let (rows, cut) = store.calls_where("name", name, Some(room))?;
            deep_rows += rows.len();
            deep_cut |= cut;
            let sites: Vec<Value> = expand_calls(rows).into_iter().filter(|r| r["status"] == "ambiguous").collect();
            if !sites.is_empty() {
                deep_sites += sites.len();
                deep_callers += n;
            }
            for f in sites.iter().filter_map(|r| r["file"].as_str()) {
                if is_test_file(f) && !tests.contains(f) && !loose_tests.contains(f) {
                    deep_tests.insert(f.to_string());
                }
            }
        }
        // The members it overrides: a call through the base type may land here.
        let (bases, loose_bases) = self.overridden_by(&store, &d.file, &d.path, &d.kind)?;
        let mut overridden: Vec<Value> = Vec::new();
        for b in &bases {
            let rows = expand_calls(store.calls_where("target", b, None)?.0);
            let by: HashSet<String> = rows.iter().map(|r| who(r["file"].as_str().unwrap_or(""), r["caller"].as_str())).collect();
            let t: std::collections::BTreeSet<&str> = rows.iter().filter_map(|r| r["file"].as_str()).filter(|f| is_test_file(f)).collect();
            overridden.push(json!({ "symbol": b, "callers": by.len(), "sites": rows.len(), "tests": t.iter().take(TESTS_SHOWN).collect::<Vec<_>>(), "testsTotal": t.len() }));
        }
        // The same for the callers walked: how many override a base member (counted, not followed).
        let mut members: Vec<&String> = walked.iter().filter(|k| !capped && k.split_once('#').is_some_and(|(_, p)| p.contains('.'))).collect();
        members.sort();
        let deep_over_cut = members.len() > MEMBERS_CHECKED;
        let mut deep_over = 0usize;
        for k in members.into_iter().take(MEMBERS_CHECKED) {
            let (f, p) = k.split_once('#').unwrap_or((k, ""));
            deep_over += usize::from(!self.overridden_by(&store, f, p, "method")?.0.is_empty());
        }
        // Callers bound because the workspace has one definition of a name (PHP): their own group, not counted.
        let mut unique_nodes: Vec<&super::calls::Node> = unique.nodes.values().collect();
        let unique_capped = unique.capped || unique_nodes.len() > o.limit;
        unique_nodes.truncate(o.limit);
        let mut unique_tests: indexmap::IndexSet<String> = indexmap::IndexSet::new();
        let unique_impacted: Vec<Value> = unique_nodes
            .iter()
            .map(|n| {
                let test = is_test_file(&n.file);
                if test && !tests.contains(&n.file) {
                    unique_tests.insert(n.file.clone());
                }
                json!({
                    "caller": who(&n.file, n.caller.as_deref()), "file": n.file, "line": n.line, "depth": n.depth,
                    "sites": n.sites, "via": n.via, "calls": n.calls, "test": test,
                })
            })
            .collect();
        // Where it is passed as a value: not calls, not followed.
        let (mut values, mut unique_values): (Vec<Value>, Vec<Value>) = Default::default();
        let mut value_sites = [0usize; 2];
        for row in store.calls_where("target", &key, None)?.0.iter().filter(|r| is_kind(r, "value")) {
            let u = row["status"] == UNIQUE;
            let n = row.get("lines").and_then(Value::as_array).map_or(1, Vec::len);
            value_sites[usize::from(u)] += n;
            let file = row["file"].as_str().unwrap_or("");
            (if u { &mut unique_values } else { &mut values }).push(json!({
                "from": who(file, row.get("caller").and_then(Value::as_str)), "file": file, "line": row["line"], "sites": n, "via": row["via"], "test": is_test_file(file),
            }));
        }
        let group = |mut v: Vec<Value>, sites: usize| {
            v.sort_by(|a, b| (a["file"].as_str(), a["line"].as_i64()).cmp(&(b["file"].as_str(), b["line"].as_i64())));
            let total = v.len();
            v.truncate(NAME_ONLY_SHOWN);
            json!({ "total": total, "sites": sites, "capped": v.len() < total, "list": v })
        };
        let mut value_refs = group(values, value_sites[0]);
        value_refs["uniqueName"] = group(unique_values, value_sites[1]);
        if !loose.is_empty() || rows_cut {
            reasons.push(("name-only", format!("{}{} call site(s) name \"{}\" without being bound to a definition", loose.len(), if rows_cut { "+" } else { "" }, d.name)));
        }
        if deep_sites > 0 || deep_cut {
            reasons.push(("name-only-deeper", format!("{deep_sites}{} call site(s) name one of {deep_callers} walked caller(s) without being bound; they are not followed", if deep_cut { "+" } else { "" })));
        }
        if !unique_impacted.is_empty() {
            reasons.push(("unique-name", format!("{}{} caller(s) are bound only because the workspace has one definition of a name (PHP; not proven): listed apart, not counted", unique_impacted.len(), if unique_capped { "+" } else { "" })));
        }
        if value_sites[0] + value_sites[1] > 0 {
            reasons.push(("value-reference", format!("it is passed or stored as a value at {} site(s): calls through those are not followed", value_sites[0] + value_sites[1])));
        }
        if capped {
            reasons.push(("limit", format!("the walk stopped at {} callers; its callers' own name-only sites, overridden members and callers past the depth were not looked at", o.limit)));
        }
        if depth_cut {
            reasons.push(("depth", format!("there are callers beyond depth {}", o.depth)));
        }
        if !overridden.is_empty() {
            reasons.push(("overridden", format!("it overrides {} base member(s): calls through the base type are not followed", overridden.len())));
        }
        if deep_over > 0 || deep_over_cut {
            reasons.push(("overridden-deeper", format!("{deep_over}{} walked caller(s) override a base member: calls through the base type are not followed", if deep_over_cut { "+" } else { "" })));
        }
        if loose_bases {
            reasons.push(("unresolved-base", "its type has a base that is not resolved in this workspace: calls through it are unknown".into()));
        }
        if matches!(d.kind.as_str(), "class" | "interface" | "struct" | "trait" | "enum") {
            reasons.push(("members", format!("only uses of the {} itself: callers of its members are not included", d.kind)));
        }
        let (mut failed, mut partial) = (0usize, 0usize);
        for f in self.read_ix().files.values() {
            match state_of(f) {
                Some(State::Failed) => failed += 1,
                Some(State::Partial) => partial += 1,
                _ => {}
            }
        }
        if failed + partial > 0 {
            reasons.push(("not-parsed", format!("{failed} file(s) did not parse and {partial} parsed partly: calls in them may be missing (coverage)")));
        }
        if v.unverified {
            reasons.push(("unverified", "the workspace could not be reached to check its files".into()));
        }
        let scope_text = format!(
            "resolved {} edges within depth {}; not {}",
            SCOPE_WALKED.join(", "),
            o.depth,
            SCOPE_MISSING.iter().map(|(_, t)| *t).collect::<Vec<_>>().join("; not ")
        );
        let reasons: Vec<Value> = reasons.into_iter().map(|(c, t)| json!({ "code": c, "text": t })).collect();
        let docs = mentions_of(&store, &[key.clone()])?;
        let doc_files: indexmap::IndexSet<String> = docs.iter().filter_map(|r| r["file"].as_str().map(String::from)).collect();
        let overrides = self.overrides_of(&store, &d.file, &d.path, &d.kind)?;
        let mut out = json!({
            "ok": true,
            "symbol": key,
            "kind": d.kind,
            "file": d.file,
            "lines": d.lines.iter().map(|(a, b)| format!("{a}-{b}")).collect::<Vec<_>>(),
            "depth": o.depth,
            "total": impacted.len(),
            "levels": levels,
            "impacted": impacted,
            "recursive": recursive,
            "complete": reasons.is_empty() && SCOPE_MISSING.is_empty(),
            "reasons": reasons,
            "scope": { "walked": SCOPE_WALKED, "notCovered": SCOPE_MISSING.iter().map(|(k, _)| *k).collect::<Vec<_>>(), "text": scope_text },
            "declarations": d.lines.len(),
            "depthCut": if capped { Value::Null } else { json!(depth_cut) },
            "capped": capped,
            "atLeast": if capped { json!(callers.len()) } else { Value::Null },
            "tests": tests.into_iter().collect::<Vec<_>>(),
            "nameOnly": {
                "sites": loose.len(),
                "atLeast": rows_cut,
                "shown": shown,
                "definitions": named.len(),
                "definitionsAtLeast": named_cut,
                "tests": loose_tests.iter().take(TESTS_SHOWN).collect::<Vec<_>>(),
                "testsTotal": loose_tests.len(),
                "testsAtLeast": rows_cut,
                "deeper": {
                    "skipped": capped, "sites": deep_sites, "callers": deep_callers, "atLeast": deep_cut || capped,
                    "tests": deep_tests.iter().take(TESTS_SHOWN).collect::<Vec<_>>(), "testsTotal": deep_tests.len(), "testsAtLeast": deep_cut || capped,
                },
            },
            "uniqueName": { "total": unique_impacted.len(), "capped": unique_capped, "impacted": unique_impacted, "tests": unique_tests.into_iter().collect::<Vec<_>>() },
            "valueReferences": value_refs,
            "overridden": overridden,
            "overrides": overrides,
            "docs": docs,
            "docFiles": doc_files.into_iter().collect::<Vec<_>>(),
        });
        if matches!(d.kind.as_str(), "class" | "interface" | "struct" | "trait") {
            out["note"] = json!(format!("callers of the {} itself (its construction); its members are asked one by one, e.g. {}.<member>", d.kind, out["symbol"].as_str().unwrap_or("")));
        }
        Ok(out)
    }
}
