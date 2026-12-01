//! JS text semantics over serde_json for the renderers: `String(v)`, truthiness, `${o.k}`, padEnd by UTF-16
//! units, and the `{ $arr, $props }` form a paged array result travels in.
use serde_json::Value;

pub(crate) static NULL: Value = Value::Null;

/// `v[k]` with a missing key as null.
pub fn get<'a>(v: &'a Value, k: &str) -> &'a Value {
    v.get(k).unwrap_or(&NULL)
}

/// JS truthiness.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map_or(true, |f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// JS Number → string (String(1.0) is "1", 1e21 is "1e+21", 1e-7 is "1e-7").
pub fn js_num(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if f == 0.0 {
        return "0".into();
    }
    let a = f.abs();
    if (1e-7..1e21).contains(&a) {
        // Rust's shortest round-trip repr matches JS's in this range, minus a trailing ".0"
        let s = format!("{f}");
        return s.strip_suffix(".0").map(String::from).unwrap_or(s);
    }
    // exponent form: Rust `{:e}` gives "1e21" / "1.5e-8"; JS "1e+21" / "1.5e-8"
    let s = format!("{f:e}");
    match s.split_once('e') {
        Some((m, e)) if !e.starts_with('-') => format!("{m}e+{e}"),
        _ => s,
    }
}

fn num(n: &serde_json::Number) -> String {
    if n.is_i64() || n.is_u64() {
        return n.to_string();
    }
    js_num(n.as_f64().unwrap_or(f64::NAN))
}

/// `${v}` / String(v) (undefined is the caller's business).
pub fn js_str(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => num(n),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(join_item).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// Array.join element: null/undefined join as ''.
pub fn join_item(v: &Value) -> String {
    if v.is_null() { String::new() } else { js_str(v) }
}

/// `${o.k}` — a missing key prints 'undefined'.
pub fn sg(o: &Value, k: &str) -> String {
    o.get(k).map(js_str).unwrap_or_else(|| "undefined".into())
}

/// `a || b` for display
pub fn or<'v>(a: &'v Value, b: &'v Value) -> &'v Value {
    if truthy(a) { a } else { b }
}

/// pad(s, n): String(s ?? '').padEnd(n), lengths in UTF-16 units
pub fn pad(v: &Value, n: usize) -> String {
    let s = if v.is_null() { String::new() } else { js_str(v) };
    pad_str(&s, n)
}

pub fn pad_str(s: &str, n: usize) -> String {
    let len = len16(s);
    if len >= n { s.to_string() } else { format!("{s}{}", " ".repeat(n - len)) }
}

pub fn pad_start(s: String, w: usize) -> String {
    let l = len16(&s);
    if l >= w { s } else { format!("{}{}", " ".repeat(w - l), s) }
}

pub fn len16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(0, n)` by UTF-16 units (never splits a surrogate pair).
pub fn slice16(s: &str, n: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for c in s.chars() {
        let l = c.len_utf16();
        if used + l > n {
            break;
        }
        used += l;
        out.push(c);
    }
    out
}

/// A paged result's items: `{"$arr": [...], "$props": {...}}` or a plain array.
pub fn items(v: &Value) -> &[Value] {
    match v {
        Value::Array(a) => a,
        Value::Object(o) => o.get("$arr").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]),
        _ => &[],
    }
}

/// `x.k` as an array (tolerating the marker form).
pub fn list<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    items(get(v, k))
}

/// A paged result's extra property (`hits.total`, `hits.next`, …), else the object's own key.
pub fn prop<'v>(v: &'v Value, k: &str) -> &'v Value {
    match v {
        Value::Object(o) if o.contains_key("$arr") => o.get("$props").and_then(|p| p.get(k)).unwrap_or(&NULL),
        Value::Object(o) => o.get(k).unwrap_or(&NULL),
        _ => &NULL,
    }
}

/// A count field as a number (missing / not a number: `d`).
pub fn n_or(v: &Value, k: &str, d: u64) -> u64 {
    get(v, k).as_u64().unwrap_or(d)
}
