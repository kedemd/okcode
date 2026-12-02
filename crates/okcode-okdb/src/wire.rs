//! MessagePack ↔ okcode's JSON value model, with the conventions okcode-core has always used for
//! okdb values (db.rs j2v/v2j): Buffer ⇄ `{"$buf": base64}`, Date ⇄ `{"$date": ms}`, a JS Map ⇄
//! `{"$map": [[k, v]…]}`, `{"$set": […]}` → array, `{"$okdb_undef": …}` → msgpackr's undefined
//! (fixext1 type 0). Replies: nil and undefined → null, undefined members are dropped from maps.
use serde_json::{Map, Value};

pub const UNDEF_ARG: &str = "$okdb_undef";

// ── encode ─────────────────────────────────────────────────────────────────

pub fn encode(v: &Value) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    enc(v, &mut out);
    out
}

/// An array of values, encoded in place (the same bytes as `encode(&Value::Array(items.to_vec()))`, without the copy).
pub fn encode_array(items: &[Value]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 * items.len().max(1));
    enc_len(items.len(), 0x90, 0xdc, 0xdd, &mut out);
    for x in items {
        enc(x, &mut out);
    }
    out
}

/// Writers for MessagePack built in place (typed rows written without a `Value`): each writes exactly the bytes
/// `encode` writes for the equivalent `Value`.
pub mod put {
    use serde_json::Value;
    /// a `Value`
    pub fn value(v: &Value, o: &mut Vec<u8>) {
        super::enc(v, o)
    }
    /// `Value::String`
    pub fn str(s: &str, o: &mut Vec<u8>) {
        super::enc_str(s, o)
    }
    /// a `Value::Number` holding an integer
    pub fn int(i: i64, o: &mut Vec<u8>) {
        super::enc_int(i, o)
    }
    /// a `Value::Number` made from an f64 (`json!(f)`)
    pub fn f64(f: f64, o: &mut Vec<u8>) {
        match serde_json::Number::from_f64(f) {
            Some(n) => super::enc(&Value::Number(n), o),
            None => o.push(0xc0), // json!(NaN) is null
        }
    }
    pub fn nil(o: &mut Vec<u8>) {
        o.push(0xc0)
    }
    pub fn bool(b: bool, o: &mut Vec<u8>) {
        o.push(if b { 0xc3 } else { 0xc2 })
    }
    /// the head of an array of `n` items (they follow)
    pub fn arr(n: usize, o: &mut Vec<u8>) {
        super::enc_len(n, 0x90, 0xdc, 0xdd, o)
    }
    /// the head of a map of `n` entries (key, value pairs follow)
    pub fn map(n: usize, o: &mut Vec<u8>) {
        super::enc_len(n, 0x80, 0xde, 0xdf, o)
    }
}

fn enc(v: &Value, o: &mut Vec<u8>) {
    match v {
        Value::Null => o.push(0xc0),
        Value::Bool(b) => o.push(if *b { 0xc3 } else { 0xc2 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                enc_int(i, o)
            } else if let Some(u) = n.as_u64() {
                o.push(0xcf);
                o.extend_from_slice(&u.to_be_bytes());
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                if f.fract() == 0.0 && f.abs() <= 9007199254740991.0 {
                    enc_int(f as i64, o)
                } else {
                    o.push(0xcb);
                    o.extend_from_slice(&f.to_be_bytes());
                }
            }
        }
        Value::String(s) => enc_str(s, o),
        Value::Array(a) => {
            enc_len(a.len(), 0x90, 0xdc, 0xdd, o);
            for x in a {
                enc(x, o);
            }
        }
        Value::Object(m) => {
            if m.len() == 1 {
                if let Some(Value::String(s)) = m.get("$buf") {
                    return enc_bin(&b64_decode(s), o);
                }
                if m.contains_key(UNDEF_ARG) {
                    return o.extend_from_slice(&[0xd4, 0x00, 0x00]);
                }
                if let Some(Value::Array(items)) = m.get("$set") {
                    return enc(&Value::Array(items.clone()), o);
                }
                if let Some(d) = m.get("$date") {
                    return enc_date(d.as_f64().unwrap_or(f64::NAN), o);
                }
                if let Some(Value::Array(pairs)) = m.get("$map") {
                    if pairs.iter().all(|p| matches!(p, Value::Array(kv) if kv.len() == 2)) {
                        enc_len(pairs.len(), 0x80, 0xde, 0xdf, o);
                        for p in pairs {
                            enc(&p[0], o);
                            enc(&p[1], o);
                        }
                        return;
                    }
                }
            }
            enc_len(m.len(), 0x80, 0xde, 0xdf, o);
            for (k, x) in m {
                enc_str(k, o);
                enc(x, o);
            }
        }
    }
}

fn enc_int(i: i64, o: &mut Vec<u8>) {
    match i {
        0..=127 => o.push(i as u8),
        -32..=-1 => o.push(i as i8 as u8),
        128..=255 => o.extend_from_slice(&[0xcc, i as u8]),
        256..=65535 => {
            o.push(0xcd);
            o.extend_from_slice(&(i as u16).to_be_bytes())
        }
        65536..=4294967295 => {
            o.push(0xce);
            o.extend_from_slice(&(i as u32).to_be_bytes())
        }
        -128..=-33 => o.extend_from_slice(&[0xd0, i as i8 as u8]),
        -32768..=-129 => {
            o.push(0xd1);
            o.extend_from_slice(&(i as i16).to_be_bytes())
        }
        -2147483648..=-32769 => {
            o.push(0xd2);
            o.extend_from_slice(&(i as i32).to_be_bytes())
        }
        _ => {
            o.push(0xd3);
            o.extend_from_slice(&i.to_be_bytes())
        }
    }
}

fn enc_len(n: usize, fix: u8, m16: u8, m32: u8, o: &mut Vec<u8>) {
    if n < 16 {
        o.push(fix | n as u8)
    } else if n <= 0xffff {
        o.push(m16);
        o.extend_from_slice(&(n as u16).to_be_bytes())
    } else {
        o.push(m32);
        o.extend_from_slice(&(n as u32).to_be_bytes())
    }
}

fn enc_str(s: &str, o: &mut Vec<u8>) {
    let n = s.len();
    if n < 32 {
        o.push(0xa0 | n as u8)
    } else if n <= 0xff {
        o.extend_from_slice(&[0xd9, n as u8])
    } else if n <= 0xffff {
        o.push(0xda);
        o.extend_from_slice(&(n as u16).to_be_bytes())
    } else {
        o.push(0xdb);
        o.extend_from_slice(&(n as u32).to_be_bytes())
    }
    o.extend_from_slice(s.as_bytes());
}

fn enc_bin(b: &[u8], o: &mut Vec<u8>) {
    let n = b.len();
    if n <= 0xff {
        o.extend_from_slice(&[0xc4, n as u8])
    } else if n <= 0xffff {
        o.push(0xc5);
        o.extend_from_slice(&(n as u16).to_be_bytes())
    } else {
        o.push(0xc6);
        o.extend_from_slice(&(n as u32).to_be_bytes())
    }
    o.extend_from_slice(b);
}

/// timestamp ext (-1), 96-bit form: nsec u32, sec i64
fn enc_date(ms: f64, o: &mut Vec<u8>) {
    if !ms.is_finite() {
        return o.push(0xc0);
    }
    let sec = (ms / 1000.0).floor();
    let nsec = ((ms - sec * 1000.0) * 1_000_000.0).round().clamp(0.0, 999_999_999.0) as u32;
    o.extend_from_slice(&[0xc7, 12, 0xff]);
    o.extend_from_slice(&nsec.to_be_bytes());
    o.extend_from_slice(&(sec as i64).to_be_bytes());
}

// ── decode ─────────────────────────────────────────────────────────────────

/// One MessagePack value → JSON (the whole buffer must be one value).
pub fn decode(b: &[u8]) -> Result<Value, String> {
    let mut r = Rd { b, i: 0 };
    let v = r.val()?.unwrap_or(Value::Null);
    if r.i != b.len() {
        return Err(format!("msgpack: {} trailing bytes", b.len() - r.i));
    }
    Ok(v)
}

struct Rd<'a> {
    b: &'a [u8],
    i: usize,
}

impl Rd<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        if self.i + n > self.b.len() {
            return Err("msgpack: truncated".into());
        }
        let s = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn be<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }
    /// None = msgpackr's undefined (dropped from maps, null elsewhere)
    fn val(&mut self) -> Result<Option<Value>, String> {
        let t = self.u8()?;
        Ok(Some(match t {
            0x00..=0x7f => Value::from(t),
            0xe0..=0xff => Value::from(t as i8),
            0x80..=0x8f => return self.map((t & 0x0f) as usize),
            0x90..=0x9f => return self.arr((t & 0x0f) as usize),
            0xa0..=0xbf => return self.str((t & 0x1f) as usize),
            0xc0 => Value::Null,
            0xc2 => Value::Bool(false),
            0xc3 => Value::Bool(true),
            0xc4 => {
                let n = self.u8()? as usize;
                return self.bin(n);
            }
            0xc5 => {
                let n = u16::from_be_bytes(self.be()?) as usize;
                return self.bin(n);
            }
            0xc6 => {
                let n = u32::from_be_bytes(self.be()?) as usize;
                return self.bin(n);
            }
            0xc7 => {
                let n = self.u8()? as usize;
                return self.ext(n);
            }
            0xc8 => {
                let n = u16::from_be_bytes(self.be()?) as usize;
                return self.ext(n);
            }
            0xc9 => {
                let n = u32::from_be_bytes(self.be()?) as usize;
                return self.ext(n);
            }
            0xca => num(f32::from_be_bytes(self.be()?) as f64),
            0xcb => num(f64::from_be_bytes(self.be()?)),
            0xcc => Value::from(self.u8()?),
            0xcd => Value::from(u16::from_be_bytes(self.be()?)),
            0xce => Value::from(u32::from_be_bytes(self.be()?)),
            0xcf => Value::from(u64::from_be_bytes(self.be()?)),
            0xd0 => Value::from(self.u8()? as i8),
            0xd1 => Value::from(i16::from_be_bytes(self.be()?)),
            0xd2 => Value::from(i32::from_be_bytes(self.be()?)),
            0xd3 => Value::from(i64::from_be_bytes(self.be()?)),
            0xd4 => return self.ext(1),
            0xd5 => return self.ext(2),
            0xd6 => return self.ext(4),
            0xd7 => return self.ext(8),
            0xd8 => return self.ext(16),
            0xd9 => {
                let n = self.u8()? as usize;
                return self.str(n);
            }
            0xda => {
                let n = u16::from_be_bytes(self.be()?) as usize;
                return self.str(n);
            }
            0xdb => {
                let n = u32::from_be_bytes(self.be()?) as usize;
                return self.str(n);
            }
            0xdc => {
                let n = u16::from_be_bytes(self.be()?) as usize;
                return self.arr(n);
            }
            0xdd => {
                let n = u32::from_be_bytes(self.be()?) as usize;
                return self.arr(n);
            }
            0xde => {
                let n = u16::from_be_bytes(self.be()?) as usize;
                return self.map(n);
            }
            0xdf => {
                let n = u32::from_be_bytes(self.be()?) as usize;
                return self.map(n);
            }
            0xc1 => return Err("msgpack: reserved byte 0xc1".into()),
        }))
    }
    fn str(&mut self, n: usize) -> Result<Option<Value>, String> {
        let s = self.take(n)?;
        Ok(Some(Value::String(String::from_utf8_lossy(s).into_owned())))
    }
    fn bin(&mut self, n: usize) -> Result<Option<Value>, String> {
        let s = b64_encode(self.take(n)?);
        let mut m = Map::new();
        m.insert("$buf".into(), Value::String(s));
        Ok(Some(Value::Object(m)))
    }
    fn arr(&mut self, n: usize) -> Result<Option<Value>, String> {
        let mut a = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            a.push(self.val()?.unwrap_or(Value::Null));
        }
        Ok(Some(Value::Array(a)))
    }
    fn map(&mut self, n: usize) -> Result<Option<Value>, String> {
        let mut pairs: Vec<(Value, Option<Value>)> = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let k = self.val()?.unwrap_or(Value::Null);
            pairs.push((k, self.val()?));
        }
        if pairs.iter().all(|(k, _)| k.is_string()) {
            let mut m = Map::new();
            for (k, v) in pairs {
                if let (Value::String(k), Some(v)) = (k, v) {
                    m.insert(k, v);
                }
            }
            return Ok(Some(Value::Object(m)));
        }
        // a JS Map with non-string keys
        let mut m = Map::new();
        m.insert("$map".into(), Value::Array(pairs.into_iter().map(|(k, v)| Value::Array(vec![k, v.unwrap_or(Value::Null)])).collect()));
        Ok(Some(Value::Object(m)))
    }
    fn ext(&mut self, n: usize) -> Result<Option<Value>, String> {
        let ty = self.u8()? as i8;
        let d = self.take(n)?;
        if ty == 0 && n == 1 {
            return Ok(None); // msgpackr's undefined
        }
        if ty == -1 {
            let ms = match n {
                4 => u32::from_be_bytes(d.try_into().unwrap()) as f64 * 1000.0,
                8 => {
                    let x = u64::from_be_bytes(d.try_into().unwrap());
                    (x & 0x3_ffff_ffff) as f64 * 1000.0 + (x >> 34) as f64 / 1_000_000.0
                }
                12 => {
                    let ns = u32::from_be_bytes(d[0..4].try_into().unwrap()) as f64;
                    let s = i64::from_be_bytes(d[4..12].try_into().unwrap()) as f64;
                    s * 1000.0 + ns / 1_000_000.0
                }
                _ => return Err(format!("msgpack: timestamp of {n} bytes")),
            };
            let mut m = Map::new();
            m.insert("$date".into(), num(ms));
            return Ok(Some(Value::Object(m)));
        }
        Err(format!("msgpack: unsupported ext type {ty}"))
    }
}

fn num(f: f64) -> Value {
    if f.fract() == 0.0 && f.abs() <= 9007199254740991.0 {
        Value::from(f as i64)
    } else {
        serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
    }
}

// ── base64 (the $buf convention) ───────────────────────────────────────────

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        s.push(B64[(n >> 18) as usize & 63] as char);
        s.push(B64[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        s.push(if c.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    s
}

pub fn b64_decode(s: &str) -> Vec<u8> {
    let val = |c: u8| B64.iter().position(|&x| x == c).map(|p| p as u32);
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let Some(v) = val(c) else { continue };
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roundtrip() {
        for v in [
            json!(null),
            json!([true, false, 0, 127, 128, -1, -33, 70000, -70000, 1u64 << 40, -(1i64 << 40), 1.5, "x", "a".repeat(40)]),
            json!({ "a": [1, 2, { "b": "c" }], "d": {} }),
            json!({ "$buf": "aGk=" }),
            json!({ "$date": 1760000000123i64 }),
            json!({ "$map": [[1, "one"], [[2], "two"]] }),
            json!((0..20).collect::<Vec<_>>()),
        ] {
            assert_eq!(decode(&encode(&v)).unwrap(), v, "{v}");
        }
    }

    #[test]
    fn undefined_and_set() {
        assert_eq!(encode(&json!({ "$okdb_undef": true })), vec![0xd4, 0, 0]);
        assert_eq!(decode(&[0x82, 0xa1, b'a', 0x01, 0xa1, b'b', 0xd4, 0, 0]).unwrap(), json!({ "a": 1 }));
        assert_eq!(decode(&encode(&json!({ "$set": [1, 2] }))).unwrap(), json!([1, 2]));
    }
}

// ── pull reader (decode straight into the caller's own types) ──────────────

/// A cursor over one MessagePack buffer that the caller drives: read a map or array header, a
/// string (borrowed when it is valid UTF-8), a scalar, a whole subtree as a `Value`, or a subtree
/// transcoded straight to JSON text. Same conventions as [`decode`]; nothing is built that the
/// caller does not ask for.
pub struct Pull<'a> {
    rd: Rd<'a>,
}

impl<'a> Pull<'a> {
    pub fn new(b: &'a [u8]) -> Pull<'a> {
        Pull { rd: Rd { b, i: 0 } }
    }
    /// A cursor at byte `at` of the same buffer.
    pub fn at(&self, at: usize) -> Pull<'a> {
        Pull { rd: Rd { b: self.rd.b, i: at } }
    }
    pub fn pos(&self) -> usize {
        self.rd.i
    }
    pub fn done(&self) -> bool {
        self.rd.i >= self.rd.b.len()
    }
    fn peek(&self) -> Result<u8, String> {
        self.rd.b.get(self.rd.i).copied().ok_or_else(|| "msgpack: truncated".to_string())
    }
    /// The next value is msgpackr's `undefined` (fixext1 type 0).
    pub fn is_undefined(&self) -> bool {
        self.rd.b.get(self.rd.i) == Some(&0xd4) && self.rd.b.get(self.rd.i + 2) == Some(&0)
    }
    /// A map header: its entry count (consumed), or None (nothing consumed) if the next value is not a map.
    pub fn map_len(&mut self) -> Result<Option<usize>, String> {
        let t = self.peek()?;
        let n = match t {
            0x80..=0x8f => {
                self.rd.i += 1;
                (t & 0x0f) as usize
            }
            0xde => {
                self.rd.i += 1;
                u16::from_be_bytes(self.rd.be()?) as usize
            }
            0xdf => {
                self.rd.i += 1;
                u32::from_be_bytes(self.rd.be()?) as usize
            }
            _ => return Ok(None),
        };
        Ok(Some(n))
    }
    /// An array header: its length (consumed), or None (nothing consumed).
    pub fn arr_len(&mut self) -> Result<Option<usize>, String> {
        let t = self.peek()?;
        let n = match t {
            0x90..=0x9f => {
                self.rd.i += 1;
                (t & 0x0f) as usize
            }
            0xdc => {
                self.rd.i += 1;
                u16::from_be_bytes(self.rd.be()?) as usize
            }
            0xdd => {
                self.rd.i += 1;
                u32::from_be_bytes(self.rd.be()?) as usize
            }
            _ => return Ok(None),
        };
        Ok(Some(n))
    }
    /// A string (consumed), or None (nothing consumed) if the next value is not a string.
    pub fn str(&mut self) -> Result<Option<std::borrow::Cow<'a, str>>, String> {
        Ok(self.str_bytes()?.map(|b| match std::str::from_utf8(b) {
            Ok(s) => std::borrow::Cow::Borrowed(s),
            Err(_) => String::from_utf8_lossy(b),
        }))
    }
    /// A string's bytes, not decoded (consumed), or None (nothing consumed) if the next value is not a string.
    pub fn str_bytes(&mut self) -> Result<Option<&'a [u8]>, String> {
        let t = self.peek()?;
        let n = match t {
            0xa0..=0xbf => {
                self.rd.i += 1;
                (t & 0x1f) as usize
            }
            0xd9 => {
                self.rd.i += 1;
                self.rd.u8()? as usize
            }
            0xda => {
                self.rd.i += 1;
                u16::from_be_bytes(self.rd.be()?) as usize
            }
            0xdb => {
                self.rd.i += 1;
                u32::from_be_bytes(self.rd.be()?) as usize
            }
            _ => return Ok(None),
        };
        let b: &'a [u8] = self.rd.b;
        let start = self.rd.i;
        if start + n > b.len() {
            return Err("msgpack: truncated".into());
        }
        self.rd.i += n;
        Ok(Some(&b[start..start + n]))
    }
    /// The next value, decoded (None = undefined).
    pub fn value(&mut self) -> Result<Option<Value>, String> {
        self.rd.val()
    }
    /// Step over the next value without building it.
    pub fn skip(&mut self) -> Result<(), String> {
        // (one look at the type byte: a map, an array, a string — not decoded — or a scalar)
        match self.peek()? {
            0x80..=0x8f | 0xde | 0xdf => {
                let n = self.map_len()?.unwrap_or(0);
                for _ in 0..n * 2 {
                    self.skip()?;
                }
                return Ok(());
            }
            0x90..=0x9f | 0xdc | 0xdd => {
                let n = self.arr_len()?.unwrap_or(0);
                for _ in 0..n {
                    self.skip()?;
                }
                return Ok(());
            }
            0xa0..=0xbf | 0xd9..=0xdb => {
                self.str_bytes()?;
                return Ok(());
            }
            _ => {}
        }
        let t = self.rd.u8()?;
        let n = match t {
            0x00..=0x7f | 0xe0..=0xff | 0xc0 | 0xc2 | 0xc3 => 0,
            0xc4 => self.rd.u8()? as usize,
            0xc5 => u16::from_be_bytes(self.rd.be()?) as usize,
            0xc6 => u32::from_be_bytes(self.rd.be()?) as usize,
            0xc7 => self.rd.u8()? as usize + 1,
            0xc8 => u16::from_be_bytes(self.rd.be()?) as usize + 1,
            0xc9 => u32::from_be_bytes(self.rd.be()?) as usize + 1,
            0xca => 4,
            0xcb => 8,
            0xcc | 0xd0 => 1,
            0xcd | 0xd1 => 2,
            0xce | 0xd2 => 4,
            0xcf | 0xd3 => 8,
            0xd4 => 2,
            0xd5 => 3,
            0xd6 => 5,
            0xd7 => 9,
            0xd8 => 17,
            _ => return Err(format!("msgpack: unexpected byte {t:#x}")),
        };
        self.rd.take(n)?;
        Ok(())
    }
    /// The next value written to `out` as JSON text, exactly as `serde_json::to_string(&decode(..))`
    /// would write it, without building the value. false = it was `undefined` (nothing written).
    pub fn json_text(&mut self, out: &mut String) -> Result<bool, String> {
        let start = self.rd.i;
        if self.is_undefined() {
            self.skip()?;
            return Ok(false);
        }
        if let Some(n) = self.map_len()? {
            let mark = out.len();
            out.push('{');
            let mut first = true;
            for _ in 0..n {
                let Some(k) = self.str()? else {
                    // a JS Map with non-string keys: the generic path renders it
                    out.truncate(mark);
                    return self.json_text_slow(start, out);
                };
                let before = out.len();
                if !first {
                    out.push(',');
                }
                push_json_str(out, &k);
                out.push(':');
                if self.json_text(out)? {
                    first = false;
                } else {
                    out.truncate(before); // an undefined member is dropped
                }
            }
            out.push('}');
            return Ok(true);
        }
        if let Some(n) = self.arr_len()? {
            out.push('[');
            for i in 0..n {
                if i > 0 {
                    out.push(',');
                }
                if !self.json_text(out)? {
                    out.push_str("null");
                }
            }
            out.push(']');
            return Ok(true);
        }
        if let Some(s) = self.str()? {
            push_json_str(out, &s);
            return Ok(true);
        }
        let t = self.peek()?;
        match t {
            0x00..=0x7f => {
                self.rd.i += 1;
                out.push_str(itoa(t as i64).as_str());
            }
            0xe0..=0xff => {
                self.rd.i += 1;
                out.push_str(itoa(t as i8 as i64).as_str());
            }
            0xc0 => {
                self.rd.i += 1;
                out.push_str("null");
            }
            0xc2 => {
                self.rd.i += 1;
                out.push_str("false");
            }
            0xc3 => {
                self.rd.i += 1;
                out.push_str("true");
            }
            _ => return self.json_text_slow(start, out),
        }
        Ok(true)
    }
    fn json_text_slow(&mut self, start: usize, out: &mut String) -> Result<bool, String> {
        self.rd.i = start;
        match self.rd.val()? {
            Some(v) => {
                out.push_str(&serde_json::to_string(&v).map_err(|e| e.to_string())?);
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

fn itoa(i: i64) -> String {
    i.to_string()
}

/// A JSON string literal, as serde_json writes it.
pub fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    let mut last = 0;
    for (i, b) in s.bytes().enumerate() {
        let esc: Option<&str> = match b {
            b'"' => Some("\\\""),
            b'\\' => Some("\\\\"),
            b'\n' => Some("\\n"),
            b'\r' => Some("\\r"),
            b'\t' => Some("\\t"),
            0x08 => Some("\\b"),
            0x0c => Some("\\f"),
            0x00..=0x1f => None,
            _ => continue,
        };
        out.push_str(&s[last..i]);
        match esc {
            Some(e) => out.push_str(e),
            None => out.push_str(&format!("\\u{:04x}", b)),
        }
        last = i + 1;
    }
    out.push_str(&s[last..]);
    out.push('"');
}

#[cfg(test)]
mod pull_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_text_matches_serde() {
        for v in [
            json!({"a": 1, "b": [1, -3, 200, 70000, -70000, 1.5, null, true, "x\"\n\u{1}é"], "c": {"d": {}}, "e": []}),
            json!([{"from": "./b", "line": 3, "names": [{"local": "x", "imported": null}]}]),
            json!(-9007199254740991i64),
            json!(1e300),
        ] {
            let b = encode(&v);
            let mut s = String::new();
            assert!(Pull::new(&b).json_text(&mut s).unwrap());
            assert_eq!(s, serde_json::to_string(&decode(&b).unwrap()).unwrap());
            let mut p = Pull::new(&b);
            p.skip().unwrap();
            assert!(p.done());
        }
        // undefined member dropped, undefined element null
        let b = [0x83, 0xa1, b'a', 0x01, 0xa1, b'u', 0xd4, 0x00, 0x00, 0xa1, b'l', 0x92, 0xd4, 0x00, 0x00, 0x02];
        let mut s = String::new();
        Pull::new(&b).json_text(&mut s).unwrap();
        assert_eq!(s, r#"{"a":1,"l":[null,2]}"#);
        assert_eq!(s, serde_json::to_string(&decode(&b).unwrap()).unwrap());
    }

    /// The skip it replaced: map, array, string (decoded), then the scalar table.
    fn skip_before(p: &mut Pull) -> Result<(), String> {
        if let Some(n) = p.map_len()? {
            for _ in 0..n * 2 {
                skip_before(p)?;
            }
            return Ok(());
        }
        if let Some(n) = p.arr_len()? {
            for _ in 0..n {
                skip_before(p)?;
            }
            return Ok(());
        }
        if p.str()?.is_some() {
            return Ok(());
        }
        // (the scalar table is the same code: the new skip takes it for everything that is not a container or a string)
        p.skip()
    }

    #[test]
    fn skip_lands_where_it_did() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        // well-formed values, then the same bytes cut short and with random bytes spliced in
        let mut bufs: Vec<Vec<u8>> = Vec::new();
        for v in [json!({"a": [1, "xé", {"b": null}], "c": "y".repeat(300), "d": 1.5}), json!(["z".repeat(70000), -1, 70000, true]), json!({})] {
            bufs.push(encode(&v));
        }
        for _ in 0..20000 {
            let base = bufs[(next() % 3) as usize].clone();
            let mut b = base.clone();
            match next() % 3 {
                0 => b.truncate((next() as usize) % (b.len() + 1)),
                1 => {
                    let i = (next() as usize) % b.len();
                    b[i] = next() as u8;
                }
                _ => b = (0..(next() % 24)).map(|_| next() as u8).collect(),
            }
            let (mut p, mut q) = (Pull::new(&b), Pull::new(&b));
            let (r, s) = (p.skip(), skip_before(&mut q));
            assert_eq!(r, s, "{b:?}");
            if r.is_ok() {
                assert_eq!(p.pos(), q.pos(), "{b:?}");
            }
        }
    }

    #[test]
    fn put_writes_what_encode_writes() {
        use serde_json::json;
        for v in [json!(null), json!(true), json!(false), json!(0), json!(-1), json!(127), json!(128), json!(-33), json!(65536), json!(-2147483649i64), json!(i64::MAX), json!(u64::MAX), json!(1.5), json!(3.0), json!(-0.0), json!(1e300), json!(""), json!("x".repeat(40)), json!("y".repeat(300)), json!("z".repeat(70000))] {
            let mut o = Vec::new();
            match &v {
                serde_json::Value::Null => put::nil(&mut o),
                serde_json::Value::Bool(b) => put::bool(*b, &mut o),
                serde_json::Value::String(s) => put::str(s, &mut o),
                serde_json::Value::Number(n) if n.is_i64() => put::int(n.as_i64().unwrap(), &mut o),
                serde_json::Value::Number(n) if n.is_f64() => put::f64(n.as_f64().unwrap(), &mut o),
                other => put::value(other, &mut o),
            }
            assert_eq!(o, encode(&v), "{v}");
        }
        for n in [0usize, 1, 15, 16, 65535, 65536] {
            let a = serde_json::Value::Array(vec![json!(1); n]);
            let mut o = Vec::new();
            put::arr(n, &mut o);
            for _ in 0..n {
                put::int(1, &mut o);
            }
            assert_eq!(o, encode(&a), "{n}");
            let m: serde_json::Map<String, serde_json::Value> = (0..n.min(70000)).map(|i| (format!("k{i}"), json!(i))).collect();
            let mut o = Vec::new();
            put::map(m.len(), &mut o);
            for (k, v) in &m {
                put::str(k, &mut o);
                put::value(v, &mut o);
            }
            assert_eq!(o, encode(&serde_json::Value::Object(m)), "{n}");
        }
        assert_eq!({ let mut o = Vec::new(); put::f64(f64::NAN, &mut o); o }, encode(&json!(f64::NAN)));
    }

    #[test]
    fn encode_array_is_encode_of_the_array() {
        let items: Vec<serde_json::Value> = vec![
            serde_json::json!(["env", "e", "commit", [{ "action": "put", "args": ["links", "1:0", { "kind": "call", "line": 3, "at": [[1, "x", null]] }] }]]),
            serde_json::json!({ "$buf": "AAEC" }),
            serde_json::json!(1.5),
        ];
        for n in [0usize, 1, 3] {
            let a: Vec<serde_json::Value> = items.iter().cycle().take(n * 7).cloned().collect();
            assert_eq!(encode_array(&a), encode(&serde_json::Value::Array(a.clone())));
        }
    }
}
