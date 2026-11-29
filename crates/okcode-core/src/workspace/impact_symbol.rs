//! impact('symbol'): what changing ONE definition touches — its callers by level, the test files among
//! them and the docs naming it, over the stored call graph. A name several definitions carry is never
//! merged: the candidates come back and the caller picks one. Call sites bound only by name are in
//! `nameOnly`, apart from the callers.
use super::calls::{expand_calls, is_test_file, mentions_of, walk_callers, ImpactOpts};
use super::Workspace;
use crate::error::{Error, Result};
use crate::store::Store;
use serde_json::{json, Value};

/// Candidates and name-only sites listed (both are counted further).
const CANDIDATES_SHOWN: usize = 50;
const NAME_ONLY_SHOWN: usize = 100;
/// Stored rows of one name read (more: reported as "at least").
const ROWS_OF_A_NAME: usize = 5000;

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
        let w = walk_callers(&store, &[(key.clone(), d.name.clone())], o.depth, false, o.limit + 1)?;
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
        let levels: Vec<Value> = levels.iter().enumerate().filter(|(_, n)| **n > 0).map(|(i, n)| json!({ "depth": i + 1, "callers": n })).collect();
        // Sites that call this NAME and bound to no definition: they may call this one.
        let (rows, rows_cut) = store.calls_where("name", &d.name, Some(ROWS_OF_A_NAME))?;
        let loose: Vec<Value> = expand_calls(rows).into_iter().filter(|r| r["status"] == "ambiguous").collect();
        let mut loose_tests: indexmap::IndexSet<String> = indexmap::IndexSet::new();
        for r in &loose {
            if let Some(f) = r["file"].as_str().filter(|f| is_test_file(f) && !tests.contains(*f)) {
                loose_tests.insert(f.to_string());
            }
        }
        let (named, named_cut) = store.symbols_named(&d.name, ROWS_OF_A_NAME)?;
        let shown: Vec<Value> = loose
            .iter()
            .take(NAME_ONLY_SHOWN)
            .map(|r| {
                let f = r["file"].as_str().unwrap_or("");
                json!({ "caller": who(f, r["caller"].as_str()), "file": f, "line": r["line"], "recv": r["recv"], "test": is_test_file(f) })
            })
            .collect();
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
            "capped": capped,
            "atLeast": if capped { json!(callers.len()) } else { Value::Null },
            "tests": tests.into_iter().collect::<Vec<_>>(),
            "nameOnly": {
                "sites": loose.len(),
                "atLeast": rows_cut,
                "shown": shown,
                "definitions": named.len(),
                "definitionsAtLeast": named_cut,
                "tests": loose_tests.into_iter().collect::<Vec<_>>(),
            },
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
