//! The type graph: who extends / implements what, read from the `extends` rows of the caller index
//! (`links`, written by `calls_sync`: caller = the subtype's path, target = the supertype `rel#path`).
//! Nothing is held in memory: each hop reads the rows it needs.
use super::calls::{de_cap, de_depth, expand_all, is_kind};
use super::Workspace;
use crate::error::{Error, Result};
use crate::store::Store;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};

#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TypesOpts {
    /// hops (1 = direct sub/supertypes); at most 5
    #[serde(deserialize_with = "de_depth")]
    pub depth: usize,
    /// most distinct types collected before the walk stops (reported as capped / atLeast)
    #[serde(deserialize_with = "de_cap")]
    pub limit: usize,
}
impl Default for TypesOpts {
    fn default() -> Self {
        TypesOpts { depth: 1, limit: 500 }
    }
}

/// Symbol kinds that are members, not types: a query naming one asks about its class.
const MEMBER_KINDS: &[&str] = &["method", "function", "property", "field", "constructor", "getter", "setter"];

/// How far up a class chain is read for the members one overrides.
const MAX_BASES: usize = 50;

/// One type found by a walk.
struct Found {
    depth: usize,
    /// `rel#path` of the type found
    key: String,
    file: String,
    line: i64,
    via: String,
    /// the `rel#path` it was reached from
    from: String,
    /// reached through a supertype known only by its unique name (PHP): listed apart
    unique: bool,
}

/// The extends rows of `rel` declared by the subtype `path` (its supertypes).
fn supers_of(store: &Store, rel: &str, path: &str) -> Result<Vec<Value>> {
    let (rows, _) = store.calls_where("file", rel, None)?;
    Ok(expand_all(rows.into_iter().filter(|r| is_kind(r, "extends")).collect()).into_iter().filter(|r| r.get("caller").and_then(Value::as_str) == Some(path)).collect())
}

/// Breadth first from `seeds` (`rel#path`), at most `limit` distinct types: down (subtypes, rows
/// targeting the type) or up (supertypes, the type's own rows; only resolved ones can be followed).
fn walk(store: &Store, seeds: &[String], up: bool, max_depth: usize, limit: usize) -> Result<(Vec<Found>, Vec<Value>, bool)> {
    let mut found: Vec<Found> = Vec::new();
    // supertypes that did not resolve (a builtin, a library, a name nothing defines): reported apart
    let mut loose: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = seeds.iter().cloned().collect();
    let mut queue: VecDeque<(String, usize, bool)> = seeds.iter().map(|k| (k.clone(), 1, false)).collect();
    let mut capped = false;
    while let Some((key, depth, unique)) = queue.pop_front() {
        if depth > max_depth {
            continue;
        }
        let rows = if up {
            let (rel, path) = key.split_once('#').unwrap_or((&key, ""));
            supers_of(store, rel, path)?
        } else {
            expand_all(store.calls_where("target", &key, None)?.0.into_iter().filter(|r| is_kind(r, "extends")).collect())
        };
        for r in rows {
            let file = r.get("file").and_then(Value::as_str).unwrap_or("").to_string();
            let next = if up {
                match r.get("target").and_then(Value::as_str) {
                    Some(t) => t.to_string(),
                    None => {
                        loose.push(json!({ "name": r["name"], "file": file, "line": r["line"], "status": r["status"], "from": key }));
                        continue;
                    }
                }
            } else {
                format!("{file}#{}", r.get("caller").and_then(Value::as_str).unwrap_or(""))
            };
            if !seen.insert(next.clone()) {
                continue;
            }
            if found.len() >= limit {
                capped = true;
                continue;
            }
            found.push(Found {
                depth,
                key: next.clone(),
                file,
                line: r.get("line").and_then(Value::as_i64).unwrap_or(0),
                via: r.get("via").and_then(Value::as_str).unwrap_or("").to_string(),
                from: key.clone(),
                unique: unique || r["status"] == super::php_calls::UNIQUE,
            });
            queue.push_back((next, depth + 1, unique || r["status"] == super::php_calls::UNIQUE));
        }
    }
    Ok((found, loose, capped))
}

impl Workspace {
    /// The types a query names, and the member it names when it names a method (`Repo.save` → the
    /// type `rel#Repo`, member `save`): [(type key, member)].
    fn type_seeds(&self, store: &Store, query: &str) -> Result<Vec<(String, Option<String>)>> {
        let targets = self.call_targets(store, query)?;
        let mut out: Vec<(String, Option<String>)> = Vec::new();
        for (rel, path, name) in targets {
            let (defs, _) = store.symbols_named(&name, 5000)?;
            let kind = defs
                .iter()
                .find(|d| d.get("file").and_then(Value::as_str) == Some(rel.as_str()) && d.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()).or(d.get("name").and_then(Value::as_str)) == Some(path.as_str()))
                .and_then(|d| d.get("kind").and_then(Value::as_str))
                .unwrap_or("");
            let seed = match path.rsplit_once('.') {
                Some((owner, member)) if MEMBER_KINDS.contains(&kind) => (format!("{rel}#{owner}"), Some(member.to_string())),
                _ => (format!("{rel}#{path}"), None),
            };
            if !out.contains(&seed) {
                out.push(seed);
            }
        }
        Ok(out)
    }

    fn types_ready(&self, verb: &str) -> Result<std::sync::Arc<Store>> {
        if self.unindexed {
            return Err(Error::code("OKCODE_NOT_INDEXED", format!("workspace \"{}\" is not indexed — {verb} needs an index", self.id)));
        }
        self.ensure_open_files()?;
        let store = self.store.clone().ok_or_else(|| Error::msg(format!("{verb} needs a store")))?;
        self.calls_sync()?;
        Ok(store)
    }

    /// The members named `member` that the subtypes in `found` define (overrides / implementations):
    /// `rel#Sub.member` per subtype, or null. One read of the name index.
    fn overrides(store: &Store, found: &[Found], member: &str) -> Result<Vec<Option<String>>> {
        let (defs, _) = store.symbols_named(member, 5000)?;
        let have: HashSet<String> = defs
            .iter()
            .filter_map(|d| Some(format!("{}#{}", d.get("file")?.as_str()?, d.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()).or(d.get("name").and_then(Value::as_str))?)))
            .collect();
        Ok(found.iter().map(|n| Some(format!("{}.{member}", n.key)).filter(|k| have.contains(k))).collect())
    }

    /// subtypes(query, { depth, limit }): who extends / implements the named type(s). A method query
    /// (`Base.save`) walks its class and lists, per subtype, the member of the same name it defines.
    pub fn subtypes(&self, query: &str, o: TypesOpts) -> Result<Value> {
        let store = self.types_ready("subtypes")?;
        let seeds = self.type_seeds(&store, query)?;
        if seeds.is_empty() {
            return Ok(json!({ "ok": false, "reason": format!("no symbol named \"{query}\" in this workspace") }));
        }
        let keys: Vec<String> = seeds.iter().map(|s| s.0.clone()).collect();
        let (found, _, capped) = walk(&store, &keys, false, o.depth, o.limit)?;
        let member = seeds.iter().find_map(|s| s.1.clone());
        let over = match &member {
            Some(m) => Self::overrides(&store, &found, m)?,
            None => vec![None; found.len()],
        };
        let of = |unique: bool| -> Vec<Value> { found
            .iter()
            .zip(&over)
            .filter(|(n, _)| n.unique == unique)
            .map(|(n, ov)| {
                let mut v = json!({ "type": n.key, "file": n.file, "line": n.line, "depth": n.depth, "via": n.via, "extends": n.from });
                if member.is_some() {
                    v["overrides"] = json!(ov);
                }
                v
            })
            .collect() };
        let (list, unique) = (of(false), of(true));
        let mut out = json!({
            "ok": true,
            "targets": keys,
            "depth": o.depth,
            "total": list.len(),
            "direct": found.iter().filter(|n| n.depth == 1 && !n.unique).count(),
            "capped": capped,
            "atLeast": if capped { json!(list.len()) } else { Value::Null },
            "subtypes": list,
        });
        if !unique.is_empty() {
            out["uniqueName"] = json!(unique);
        }
        if let Some(m) = member {
            out["member"] = json!(m);
            out["overrides"] = json!(over.into_iter().flatten().collect::<Vec<_>>());
        }
        Ok(out)
    }

    /// supertypes(query, { depth, limit }): what the named type(s) extend / implement. Supertypes
    /// that did not resolve to a definition here (a builtin, a library) are listed apart, by name.
    pub fn supertypes(&self, query: &str, o: TypesOpts) -> Result<Value> {
        let store = self.types_ready("supertypes")?;
        let seeds = self.type_seeds(&store, query)?;
        if seeds.is_empty() {
            return Ok(json!({ "ok": false, "reason": format!("no symbol named \"{query}\" in this workspace") }));
        }
        let keys: Vec<String> = seeds.iter().map(|s| s.0.clone()).collect();
        let (found, loose, capped) = walk(&store, &keys, true, o.depth, o.limit)?;
        let of = |unique: bool| -> Vec<Value> { found.iter().filter(|n| n.unique == unique).map(|n| json!({ "type": n.key, "file": n.file, "line": n.line, "depth": n.depth, "via": n.via, "of": n.from })).collect() };
        let (list, unique) = (of(false), of(true));
        let mut out = json!({
            "ok": true,
            "targets": keys,
            "depth": o.depth,
            "total": list.len(),
            "capped": capped,
            "atLeast": if capped { json!(list.len()) } else { Value::Null },
            "supertypes": list,
            "unresolved": loose,
        });
        if !unique.is_empty() {
            out["uniqueName"] = json!(unique);
        }
        Ok(out)
    }

    /// For `callers`: when the query names a method, the members of the same name its class's
    /// subtypes define (all depths) — calls through the base may land there.
    pub(crate) fn overrides_for(&self, store: &Store, query: &str) -> Result<Option<Vec<String>>> {
        let seeds = self.type_seeds(store, query)?;
        let Some(member) = seeds.iter().find_map(|s| s.1.clone()) else { return Ok(None) };
        let keys: Vec<String> = seeds.into_iter().filter(|s| s.1.is_some()).map(|s| s.0).collect();
        let (found, _, _) = walk(store, &keys, false, super::calls::MAX_DEPTH, 500)?;
        Ok(Some(Self::overrides(store, &found, &member)?.into_iter().flatten().collect()))
    }

    /// The members that exactly the member `rel#path` overrides in its supertypes (all depths), and
    /// whether a supertype did not resolve (its members are unknown).
    pub(crate) fn overridden_by(&self, store: &Store, rel: &str, path: &str, kind: &str) -> Result<(Vec<String>, bool)> {
        let Some((owner, member)) = path.rsplit_once('.').filter(|_| MEMBER_KINDS.contains(&kind)) else { return Ok((Vec::new(), false)) };
        let (found, loose, capped) = walk(store, &[format!("{rel}#{owner}")], true, MAX_BASES, 500)?;
        // an upward walk's key is the supertype itself
        Ok((Self::overrides(store, &found, member)?.into_iter().flatten().collect(), !loose.is_empty() || capped))
    }

    /// The overrides of exactly the member `rel#path` (none when it is not a member).
    pub(crate) fn overrides_of(&self, store: &Store, rel: &str, path: &str, kind: &str) -> Result<Vec<String>> {
        let Some((owner, member)) = path.rsplit_once('.').filter(|_| MEMBER_KINDS.contains(&kind)) else { return Ok(Vec::new()) };
        let (found, _, _) = walk(store, &[format!("{rel}#{owner}")], false, super::calls::MAX_DEPTH, 500)?;
        Ok(Self::overrides(store, &found, member)?.into_iter().flatten().collect())
    }
}
