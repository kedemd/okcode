//! The okdb database a store lives in, through okdb's stable C bridge.
//!
//! okcode never compiles okdb in: `okcode_okdb` dlopens the .node of okcode's `@kedem/okdb` dependency (the CLI,
//! `DbHost::new`) or takes the bridge table of the HOST's instance (Node library mode, `DbHost::attach`). Requests are
//! okdb's JS call shapes (`[scope, env, method, args]`) in okcode's JSON conventions ($buf, $date, $map, …).
//!
//! ONE INSTANCE PER PATH PER PROCESS: a process-wide registry keyed by the canonical path (refcounted; the last `close`
//! closes an instance okcode opened, and only detaches from a host's).
//!
//! Threading. An okdb instance is single-threaded; the bridge says where calls may run:
//! - opened (`new`): okdb runs its own owner thread (`OKDB_OPEN_OWNER_THREAD`); `call` from any thread is forwarded.
//! - attached (`attach`): the owner is the host's JS thread. On it, `call` runs inline; from any other thread the request
//!   is `submit`ted and the caller waits for its completion (which the JS loop runs).
//!
//! Callbacks okdb makes into okcode (the headedChunks chunk strategy, the content field resolvers) are `{"$fn": id}` markers
//! served by okcode's bridge host from a process-wide registry ([`register_callback`]). They run on the instance's owner
//! thread; a resolver must never wait on the JS thread (store.rs `Stash` / PENDING).
use crate::error::{Error, Result};
use okcode_okdb::{Bridge, BridgeError, Handle, Host};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// `new OKDB(path, options)` options (auth, role/processors, license, …) as JSON.
#[derive(Clone, Debug, Default)]
pub struct DbOptions {
    pub raw: Value,
}

/// okdb's error → okcode's (code, message, details).
pub fn berr(e: BridgeError) -> Error {
    let mut x = Error::code(e.code, e.message);
    if !e.details.is_null() {
        x.extra.insert("details".into(), e.details);
    }
    x
}

// ───────────────────────── callbacks okdb makes into okcode ─────────────────────────

/// A callback okdb calls with the arguments after the fn id (`host.call("call", [id, ...args])`).
pub type Callback = Arc<dyn Fn(&[Value]) -> std::result::Result<Value, (String, String)> + Send + Sync>;

fn callbacks() -> &'static RwLock<HashMap<u64, Callback>> {
    static C: OnceLock<RwLock<HashMap<u64, Callback>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

static NEXT_FN: AtomicU64 = AtomicU64::new(1);

/// Register a callback; its `{"$fn": id}` marker goes into a request where okdb's JS API takes a function.
pub fn register_callback(f: Callback) -> u64 {
    let id = NEXT_FN.fetch_add(1, Ordering::SeqCst);
    callbacks().write().unwrap_or_else(|e| e.into_inner()).insert(id, f);
    id
}

pub fn unregister_callback(id: u64) {
    callbacks().write().unwrap_or_else(|e| e.into_inner()).remove(&id);
}

/// `{"$fn": id}`
pub fn fn_marker(id: u64) -> Value {
    json!({ "$fn": id })
}

struct OkcodeHost;

impl Host for OkcodeHost {
    fn call(&self, op: &str, args: Value) -> std::result::Result<Value, (String, String)> {
        let a = match args {
            Value::Array(a) => a,
            _ => return Err(("BAD_REQUEST".into(), format!("host op {op}: args must be an array"))),
        };
        match op {
            "call" | "callAsync" => {
                let id = a.first().and_then(Value::as_u64).ok_or_else(|| ("BAD_REQUEST".to_string(), "call: no fn id".to_string()))?;
                let f = callbacks().read().unwrap_or_else(|e| e.into_inner()).get(&id).cloned();
                let f = f.ok_or_else(|| ("NOT_FOUND".to_string(), format!("okcode callback {id} is not registered")))?;
                let r = f(&a[1..])?;
                Ok(if op == "callAsync" { json!({ "$value": r }) } else { r })
            }
            other => Err(("UNSUPPORTED".into(), format!("okcode serves no host op {other}"))),
        }
    }
}

// ───────────────────────── the bridge (the CLI's dlopen) ─────────────────────────

/// okcode's own @kedem/okdb dependency's .node, loaded once (`okcode_okdb::locate`).
fn own_bridge() -> Result<Arc<Bridge>> {
    static B: OnceLock<std::result::Result<Arc<Bridge>, Error>> = OnceLock::new();
    B.get_or_init(|| {
        let path = okcode_okdb::locate::find_okdb_node().map_err(|tried| {
            Error::code(
                "OKCODE_OKDB_NOT_FOUND",
                format!(
                    "okcode needs @kedem/okdb ^3 (its native package for {}); set OKDB_NATIVE_BINARY or install it. Tried: {}",
                    okcode_okdb::locate::platform_key(),
                    tried.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
                ),
            )
        })?;
        Bridge::load(&path).map_err(berr)
    })
    .clone()
}

// ───────────────────────── the host ─────────────────────────

/// One call of a [`DbHost::call_batch`]: what [`DbHost::call`] takes.
#[derive(Clone, Debug)]
pub struct BatchCall {
    pub scope: String,
    pub env: Option<String>,
    pub method: String,
    pub args: Vec<Value>,
}

enum Mode {
    /// okcode opened it, okdb runs its owner thread: calls from any thread
    Owned,
    /// a host's instance: owner = this JS thread; `native` = its bridgeHandle (a reopened path is a NEW instance)
    Attached { js_thread: ThreadId, native: u64 },
}

pub struct DbHost {
    path: PathBuf,
    handle: Handle,
    mode: Mode,
    /// guarded by the registry lock
    refs: AtomicUsize,
    opened: Mutex<bool>,
    closed: AtomicBool,
}

#[derive(Default)]
struct Reg {
    map: HashMap<PathBuf, Arc<DbHost>>,
}

fn registry() -> &'static Mutex<Reg> {
    static R: OnceLock<Mutex<Reg>> = OnceLock::new();
    R.get_or_init(Default::default)
}

fn canonical(path: &Path) -> PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    let abs = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().map(|d| d.join(path)).unwrap_or_else(|_| path.to_path_buf()) };
    match (abs.parent().and_then(|p| std::fs::canonicalize(p).ok()), abs.file_name()) {
        (Some(p), Some(n)) => p.join(n),
        _ => abs,
    }
}

fn closed_error() -> Error {
    Error::code("INVALID_STATE", "the okdb instance is closed")
}

/// A request ABI 1.2's `read` serves: scope env, a read method.
fn readable(req: &Value) -> bool {
    const READS: &[&str] = &["get", "getEntry", "has", "count", "getMany", "getRange", "getKeys", "getValues", "getCount", "getByPrefix", "getIndex", "byIndex", "countByIndex"];
    req.get(0).and_then(Value::as_str) == Some("env") && req.get(2).and_then(Value::as_str).is_some_and(|m| READS.contains(&m))
}

/// A sub-DB another process created since this one opened the env: only the owner can open it (it then serves reads
/// from any thread again).
fn owner_must_open<T>(r: &std::result::Result<T, BridgeError>) -> bool {
    matches!(r, Err(e) if e.code == "READ_HANDLE_SUBDB_NOT_OPEN")
}

/// `[scope, env, method, args]`
/// (built by hand: `json!` would serialize a deep copy of `args`, which can be a whole commit)
fn request(scope: &str, env: Option<&str>, method: &str, args: Vec<Value>) -> Value {
    let env = env.map_or(Value::Null, |e| Value::String(e.into()));
    Value::Array(vec![Value::String(scope.into()), env, Value::String(method.into()), Value::Array(args)])
}

impl DbHost {
    /// Get-or-create okcode's OWN instance at `path` (the CLI). Constructed deferred: callbacks can be registered before
    /// `open()` finishes it.
    pub fn new(path: &Path, opts: DbOptions) -> Result<Arc<DbHost>> {
        let key = canonical(path);
        let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = reg.map.get(&key) {
            h.refs.fetch_add(1, Ordering::SeqCst);
            return Ok(h.clone());
        }
        let bridge = own_bridge()?;
        let handle = bridge.open(&key, &opts.raw, true, true).map_err(berr)?;
        handle.set_host(Arc::new(OkcodeHost)).map_err(berr)?;
        let host = Arc::new(DbHost { path: key.clone(), handle, mode: Mode::Owned, refs: AtomicUsize::new(1), opened: Mutex::new(false), closed: AtomicBool::new(false) });
        reg.map.insert(key, host.clone());
        Ok(host)
    }

    /// The HOST's instance (Node library mode), ON ITS JS THREAD: `table` = `db._native.bridgeTable()`, `native` =
    /// `db._native.bridgeHandle()`, `path` = `db.path`. okcode never opens, pumps or closes it (close detaches).
    ///
    /// # Safety
    /// `table` must be the address the host's okdb returned (its addon stays loaded).
    pub unsafe fn attach(table: u64, native: u64, path: &Path) -> Result<Arc<DbHost>> {
        let key = canonical(path);
        let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = reg.map.get(&key) {
            // the same live host instance: share it; a closed or different one (the host closed and reopened the
            // path) is replaced by a fresh attachment
            if matches!(h.mode, Mode::Attached { native: n, .. } if n == native) && !h.closed.load(Ordering::SeqCst) {
                h.refs.fetch_add(1, Ordering::SeqCst);
                return Ok(h.clone());
            }
            if matches!(h.mode, Mode::Owned) && !h.closed.load(Ordering::SeqCst) {
                return Err(Error::code("DB_ALREADY_OPEN", format!("{} is already open by okcode itself", key.display())));
            }
        }
        let bridge = Bridge::from_table(table, None).map_err(berr)?;
        let handle = bridge.attach(native).map_err(berr)?;
        handle.set_host(Arc::new(OkcodeHost)).map_err(berr)?;
        let host = Arc::new(DbHost {
            path: key.clone(),
            handle,
            mode: Mode::Attached { js_thread: std::thread::current().id(), native },
            refs: AtomicUsize::new(1),
            opened: Mutex::new(true),
            closed: AtomicBool::new(false),
        });
        reg.map.insert(key, host.clone());
        Ok(host)
    }

    /// `db.open()` — finishes a deferred open (idempotent; a host's instance is already open).
    pub fn open(&self) -> Result<()> {
        let mut opened = self.opened.lock().unwrap_or_else(|e| e.into_inner());
        if *opened {
            return Ok(());
        }
        self.handle.finish_open().map_err(berr)?;
        *opened = true;
        Ok(())
    }

    /// `db.close()` — drops one reference; the last one closes okcode's own instance (or detaches from a host's).
    pub fn close(&self) -> Result<()> {
        {
            let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
            let cur = self.refs.load(Ordering::SeqCst);
            if cur == 0 || self.closed.load(Ordering::SeqCst) {
                return Ok(());
            }
            self.refs.store(cur - 1, Ordering::SeqCst);
            if cur > 1 {
                return Ok(());
            }
            if reg.map.get(&self.path).is_some_and(|h| std::ptr::eq(Arc::as_ptr(h), self)) {
                reg.map.remove(&self.path);
            }
        }
        self.closed.store(true, Ordering::SeqCst);
        *self.opened.lock().unwrap_or_else(|e| e.into_inner()) = false;
        match self.mode {
            Mode::Owned => self.handle.close().map_err(berr),
            // detaching is owner-thread only; off it okcode just lets go (the host's instance owns everything)
            Mode::Attached { .. } if !self.on_owner() => Ok(()),
            Mode::Attached { .. } => self.handle.close().or_else(|e| if e.code == "CLOSED" { Ok(()) } else { Err(e) }).map_err(berr),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// true where a synchronous dispatch is allowed (attached: only on the JS thread)
    fn on_owner(&self) -> bool {
        match self.mode {
            Mode::Owned => true, // okdb forwards (an owner-thread handle)
            Mode::Attached { js_thread, .. } => std::thread::current().id() == js_thread,
        }
    }

    /// An attached instance, on the host's JS thread (where nothing may wait on another okcode thread).
    pub fn on_js_thread(&self) -> bool {
        matches!(self.mode, Mode::Attached { .. }) && self.on_owner()
    }

    /// One request as okdb answers it: no waiting loop around `fts.ready` / `fts.reset`.
    pub fn raw_call(&self, scope: &str, env: Option<&str>, method: &str, args: Vec<Value>) -> Result<Value> {
        self.send(&request(scope, env, method, args))
    }

    fn send(&self, req: &Value) -> Result<Value> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_error());
        }
        // ABI 1.2: a committed-data env read runs right here, on any thread (no owner hop, no JS-thread wait)
        if readable(req) && self.handle.bridge().has_read() {
            let r = self.handle.read(req);
            if !owner_must_open(&r) {
                return r.map_err(berr);
            }
        }
        if self.on_owner() {
            self.handle.raw(req).map_err(berr)
        } else {
            parked(|| self.handle.submit_wait(req)).map_err(berr)
        }
    }

    /// A committed-data env read whose reply is handed back as raw MessagePack (the `{ok}`/`{err}`
    /// envelope) for the caller to decode in place. None = this bridge cannot (no ABI 1.2 read, or
    /// not a read): use [`call`](Self::call).
    pub fn read_raw(&self, env: &str, method: &str, args: Vec<Value>) -> Result<Option<Vec<u8>>> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_error());
        }
        let req = request("env", Some(env), method, args);
        if !(readable(&req) && self.handle.bridge().has_read()) {
            return Ok(None);
        }
        let r = self.handle.read_bytes(&req);
        if owner_must_open(&r) {
            return Ok(None);
        }
        r.map(Some).map_err(berr)
    }

    /// One request in okdb's JS shapes (`scope` ∈ db, env, fts, embeddings, engines, pipelines, licenses, …).
    pub fn call(&self, scope: &str, env: Option<&str>, method: &str, args: Vec<Value>) -> Result<Value> {
        if scope == "db" {
            match method {
                "open" => return self.open().map(|_| Value::Null),
                "close" => return self.close().map(|_| Value::Null),
                _ => {}
            }
        }
        if scope == "fts" && method == "ready" {
            return self.fts_ready(&args);
        }
        if scope == "fts" && method == "reset" {
            return self.fts_reset(&args);
        }
        if scope == "fts" && method == "flush" {
            return self.fts_flush(&args);
        }
        if scope == "fts" && method == "catchUp" {
            return self.fts_catch_up(&args);
        }
        let req = request(scope, env, method, args);
        // The callers of these drive their own retries (ensure_fts / drive_build).
        if self.on_owner() || (scope == "fts" && matches!(method, "ensure" | "reset" | "buildStep")) {
            return self.send(&req);
        }
        self.send_retrying(&req)
    }

    /// Off the owner thread: okdb's EMBED_PENDING / FIELD_RESOLVER_PENDING mean "an answer (a query
    /// embedding, a resolved field) is still on its way"; retry with backoff 1 → 20 ms up to 120 s, as
    /// okdb-node's `_retryPending` does for its JS callers. Never on the JS thread: nothing could arrive
    /// while it waited.
    fn send_retrying(&self, req: &Value) -> Result<Value> {
        let end = Instant::now() + PENDING_DEADLINE;
        let mut wait = 1u64;
        loop {
            match self.send(req) {
                Err(e) if matches!(e.code.as_deref(), Some("EMBED_PENDING") | Some("FIELD_RESOLVER_PENDING")) && Instant::now() < end => {
                    parked_sleep(Duration::from_millis(wait));
                    wait = (wait * 2).min(20);
                }
                r => return r,
            }
        }
    }

    /// [`call`](Self::call), kept for the binding's sync methods.
    pub fn call_sync(&self, scope: &str, env: Option<&str>, method: &str, args: Vec<Value>) -> Result<Value> {
        self.call(scope, env, method, args)
    }

    /// Get-or-create env `name`. true = it was there. (Reads that must not create use `openEnv` itself.)
    pub fn open_or_create_env(&self, name: &str) -> Result<bool> {
        open_or_create_env(&|scope, env, method, args| self.call(scope, env, method, args), name)
    }

    /// Many requests as ONE write group (one outer txn per env, a nested one per item: a failing item fails alone).
    /// Off the owner thread of an attached instance the bridge has no batch submit: the items go one by one.
    pub fn call_batch(&self, _sync: bool, calls: Vec<BatchCall>) -> Result<Vec<Result<Value>>> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_error());
        }
        let special = |c: &BatchCall| (c.scope == "db" && (c.method == "open" || c.method == "close")) || (c.scope == "fts" && (c.method == "ready" || c.method == "reset"));
        if calls.iter().any(special) {
            return Ok(calls.into_iter().map(|c| self.call(&c.scope, c.env.as_deref(), &c.method, c.args)).collect());
        }
        let reqs: Vec<Value> = calls.into_iter().map(|c| request(&c.scope, c.env.as_deref(), &c.method, c.args)).collect();
        // all reads: each on this thread (ABI 1.2), no owner involved
        if self.handle.bridge().has_read() && reqs.iter().all(readable) {
            return Ok(reqs.iter().map(|r| self.send(r)).collect());
        }
        let out = if self.on_owner() {
            self.handle.batch(&reqs)
        } else if self.handle.bridge().has_submit_batch() {
            // ABI 1.1: ONE write group from a threadpool thread (completed on the owner)
            parked(|| self.handle.submit_batch_wait(&reqs))
        } else {
            return Ok(reqs.iter().map(|r| self.send(r)).collect());
        };
        Ok(out.map_err(berr)?.into_iter().map(|r| r.map_err(berr)).collect())
    }

    /// `call_batch` of `commit`s on env `env`, each given as its `args` array already encoded (rows written in
    /// place, no `Value` built): the very bytes `call_batch` would send for the same requests.
    pub fn commit_batch(&self, env: &str, args: Vec<Vec<u8>>) -> Result<Vec<Result<Value>>> {
        use okcode_okdb::wire::put;
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_error());
        }
        // nothing to commit (every staged file bad, no removals): the bridge is not asked, as call_batch does not ask
        // it for an empty list
        if args.is_empty() {
            return Ok(Vec::new());
        }
        if !self.on_owner() && !self.handle.bridge().has_submit_batch() {
            // one request at a time (no batch submit here), as call_batch does: decoded back
            let calls = args.iter().map(|a| okcode_okdb::wire::decode(a).map_err(|e| Error::msg(format!("commit_batch: {e}")))).collect::<Result<Vec<Value>>>()?;
            let calls = calls.into_iter().map(|a| BatchCall { scope: "env".into(), env: Some(env.into()), method: "commit".into(), args: match a { Value::Array(a) => a, other => vec![other] } }).collect();
            return self.call_batch(false, calls);
        }
        // `request("env", env, "commit", args)` for each, as one array
        let mut r = Vec::with_capacity(args.iter().map(|a| a.len() + env.len() + 16).sum::<usize>() + 8);
        put::arr(args.len(), &mut r);
        for a in &args {
            put::arr(4, &mut r);
            put::str("env", &mut r);
            put::str(env, &mut r);
            put::str("commit", &mut r);
            r.extend_from_slice(a);
        }
        let out = if self.on_owner() { self.handle.batch_encoded(&r) } else { parked(|| self.handle.submit_batch_wait_encoded(&r)) };
        Ok(out.map_err(berr)?.into_iter().map(|r| r.map_err(berr)).collect())
    }
}

/// okdb's `openEnv` waits 250 ms for the registry row of a name that has none, which is every first open. The row is
/// asked for first, as a committed read: a definite "no" creates at once (`createEnvironment` is idempotent: it opens what
/// a peer made meanwhile); any other answer goes through `openEnv`. A create that fails (a peer is mid-way, or
/// its env took the last one the license allows) is retried as `openEnv`, whose wait is then what is wanted.
fn open_or_create_env(call: &dyn Fn(&str, Option<&str>, &str, Vec<Value>) -> Result<Value>, name: &str) -> Result<bool> {
    let create = || call("db", None, "createEnvironment", vec![json!(name), json!({})]);
    let open = || call("db", None, "openEnv", vec![json!(name)]);
    if matches!(call("env", Some("~system"), "has", vec![json!("~envs"), json!(name)]), Ok(Value::Bool(false))) {
        return match create() {
            Ok(_) => Ok(false),
            Err(e) => open().map(|_| true).map_err(|o| if o.code.as_deref() == Some("ENV_NOT_FOUND") { e } else { o }),
        };
    }
    match open() {
        Ok(_) => Ok(true),
        Err(e) if e.code.as_deref() == Some("ENV_NOT_FOUND") => create().map(|_| false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod commit_batch_tests {
    use super::*;

    /// An empty `commit_batch` answers nothing and never reaches the bridge; a real one answers per commit.
    #[test]
    fn empty_and_real() {
        let dir = std::env::temp_dir().join(format!("okcode-commitbatch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = match DbHost::new(&dir, DbOptions { raw: json!({ "auth": { "open": true }, "log": { "console": "off" } }) }) {
            Ok(db) => db,
            Err(e) => {
                eprintln!("\n*** SKIPPED commit_batch_tests: no okdb ({e:?}) ***\n");
                return;
            }
        };
        db.open().unwrap();
        assert!(db.commit_batch("default", Vec::new()).unwrap().is_empty());
        db.call("env", Some("default"), "ensureType", vec![json!("t")]).unwrap();
        let one = okcode_okdb::wire::encode(&json!([[{ "action": "put", "args": ["t", "k", { "v": 1 }] }]]));
        let bad = okcode_okdb::wire::encode(&json!([[{ "action": "remove", "args": ["t", "absent"] }]]));
        let got = db.commit_batch("default", vec![one, bad]).unwrap();
        assert_eq!(got.len(), 2);
        assert!(got[0].is_ok());
        assert_eq!(db.call("env", Some("default"), "get", vec![json!("t"), json!("k")]).unwrap(), json!({ "v": 1 }));
        let _ = db.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod open_env_tests {
    use super::*;
    use std::cell::RefCell;

    /// Runs against scripted answers (in call order); returns the outcome and the methods called.
    fn run(script: Vec<Result<Value>>) -> (Result<bool>, Vec<String>) {
        let (script, seen) = (RefCell::new(script.into_iter()), RefCell::new(vec![]));
        let r = open_or_create_env(
            &|_, _, m, a| {
                seen.borrow_mut().push(m.to_string());
                assert_eq!(a[if m == "has" { 1 } else { 0 }], json!("e"));
                script.borrow_mut().next().expect("an unexpected call")
            },
            "e",
        );
        (r, seen.into_inner())
    }
    fn err(c: &str) -> Result<Value> {
        Err(Error::code(c, c))
    }

    #[test]
    fn calls_by_registry_answer() {
        // absent: created without openEnv (its wait)
        let (r, c) = run(vec![Ok(json!(false)), Ok(Value::Null)]);
        assert_eq!((r.unwrap(), c), (false, vec!["has".to_string(), "createEnvironment".into()]));
        // registered: opened, never created
        let (r, c) = run(vec![Ok(json!(true)), Ok(Value::Null)]);
        assert_eq!((r.unwrap(), c), (true, vec!["has".to_string(), "openEnv".into()]));
        // the registry cannot tell: as before
        let (r, c) = run(vec![err("READ_HANDLE_SUBDB_NOT_OPEN"), err("ENV_NOT_FOUND"), Ok(Value::Null)]);
        assert_eq!((r.unwrap(), c), (false, vec!["has".to_string(), "openEnv".into(), "createEnvironment".into()]));
        // lost the race: a peer's env is opened
        let (r, c) = run(vec![Ok(json!(false)), err("LICENSE_LIMIT"), Ok(Value::Null)]);
        assert_eq!((r.unwrap(), c), (true, vec!["has".to_string(), "createEnvironment".into(), "openEnv".into()]));
        // a create that truly fails keeps its own error
        let (r, _) = run(vec![Ok(json!(false)), err("LICENSE_LIMIT"), err("ENV_NOT_FOUND")]);
        assert_eq!(r.unwrap_err().code.as_deref(), Some("LICENSE_LIMIT"));
        // a registered env that fails to open is never created over
        let (r, c) = run(vec![Ok(json!(true)), err("ENV_ENCRYPTION_MISMATCH")]);
        assert_eq!((r.unwrap_err().code.as_deref(), c.len()), (Some("ENV_ENCRYPTION_MISMATCH"), 2));
    }
}

// ───────────────────────── fts waits (on the CALLING thread) ─────────────────────────

/// Threads parked waiting on the owner (the JS thread when attached) or sleeping between retries of
/// such waits: an okdb submit, a PENDING retry, an fts flush/ready slice. A host pool (okcode-node's
/// blocking.rs) counts them as not running, as it does its own JS round trips.
pub static PARKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

thread_local! {
    static COUNTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Mark this thread as one whose parked waits count (the host pool's workers); others never count.
pub fn count_parked_here() {
    COUNTED.with(|c| c.set(true));
}

/// Run `f` counted in [`PARKED`] (on threads marked by [`count_parked_here`]).
pub fn parked<R>(f: impl FnOnce() -> R) -> R {
    if !COUNTED.with(|c| c.get()) {
        return f();
    }
    struct G;
    impl Drop for G {
        fn drop(&mut self) {
            PARKED.fetch_sub(1, Ordering::Relaxed);
        }
    }
    PARKED.fetch_add(1, Ordering::Relaxed);
    let _g = G;
    f()
}

pub(crate) fn parked_sleep(d: Duration) {
    parked(|| std::thread::sleep(d))
}

const FTS_DEADLINE: Duration = Duration::from_millis(120_000);
const PENDING_DEADLINE: Duration = Duration::from_millis(120_000);
/// One fts.flush wait from a worker: short, so the owner (the JS thread when attached) is never held
/// while the flush needs it (a content resolver's facade read runs there).
const FLUSH_SLICE_MS: u64 = 50;

fn is_flush_timeout(e: &Error) -> bool {
    matches!(e.code.as_deref(), Some("FTS_FLUSH_TIMEOUT") | Some("TIMEOUT")) || e.message.contains("timed out")
}

fn env_name(v: Option<&Value>) -> Result<String> {
    match v {
        Some(Value::String(x)) => Ok(x.clone()),
        None | Some(Value::Null) => Ok("default".to_string()),
        _ => Err(Error::code("INVALID_ARGUMENT", "env must be an environment (or its name)")),
    }
}

impl DbHost {
    /// `fts.ready(type, name, env, timeout?)`: okdb's is asynchronous and never blocks other calls, so this waits on the
    /// CALLING thread, one short request at a time, leaving the owner free in between. Total deadline: the 4th argument
    /// (ms) or 120 s, then FTS_READY_TIMEOUT.
    fn fts_ready(&self, a: &[Value]) -> Result<Value> {
        let ty = a.first().and_then(Value::as_str).ok_or_else(|| Error::code("INVALID_ARGUMENT", "fts.ready: type"))?.to_string();
        let name = a.get(1).cloned().unwrap_or(Value::Null);
        let envname = env_name(a.get(2))?;
        let limit = a.get(3).and_then(Value::as_f64).filter(|t| *t > 0.0).map(|t| Duration::from_millis(t as u64)).unwrap_or(FTS_DEADLINE);
        let end = Instant::now() + limit;
        loop {
            match self.send(&request("fts", None, "ready", vec![json!(ty), name.clone(), json!(envname), json!(1)])) {
                Ok(v) => return Ok(v),
                Err(e) if e.code.as_deref() == Some("FTS_READY_TIMEOUT") => {
                    // on the JS thread of an attached instance nothing else could make progress while this spins
                    if Instant::now() >= end || (matches!(self.mode, Mode::Attached { .. }) && self.on_owner()) {
                        return Err(e);
                    }
                    parked_sleep(Duration::from_millis(2))
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// `fts.flush(type, env, timeout?)`: on the owner thread one call as given; from any other thread short
    /// slices (FLUSH_SLICE_MS) retried until done or the deadline (the 3rd argument in ms, or 120 s), so the
    /// owner gets back to its loop between slices.
    fn fts_flush(&self, a: &[Value]) -> Result<Value> {
        if self.on_owner() {
            return self.send(&request("fts", None, "flush", a.to_vec()));
        }
        let ty = a.first().cloned().unwrap_or(Value::Null);
        let env = a.get(1).cloned().unwrap_or(Value::Null);
        let limit = a.get(2).and_then(Value::as_f64).filter(|t| *t > 0.0).map(|t| Duration::from_millis(t as u64)).unwrap_or(FTS_DEADLINE);
        let end = Instant::now() + limit;
        loop {
            match self.send(&request("fts", None, "flush", vec![ty.clone(), env.clone(), json!(FLUSH_SLICE_MS)])) {
                Err(e) if is_flush_timeout(&e) && Instant::now() < end => parked_sleep(Duration::from_millis(2)),
                Err(e) if matches!(e.code.as_deref(), Some("FIELD_RESOLVER_PENDING")) && Instant::now() < end => parked_sleep(Duration::from_millis(2)),
                r => return r,
            }
        }
    }

    /// `fts.catchUp(type, env)`: the waiting half of `flush` (okdb >= 3.4.1: no compaction), in the same slices. An okdb
    /// without it: `flush` (found out on the first call of the process, then remembered).
    fn fts_catch_up(&self, a: &[Value]) -> Result<Value> {
        // 0 unknown, 1 has it, 2 has not
        static HAS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
        if HAS.load(Ordering::Relaxed) == 2 {
            return self.fts_flush(a);
        }
        let ty = a.first().cloned().unwrap_or(Value::Null);
        let env = a.get(1).cloned().unwrap_or(Value::Null);
        let slice = if self.on_owner() { None } else { Some(FLUSH_SLICE_MS) };
        let end = Instant::now() + FTS_DEADLINE;
        loop {
            let mut args = vec![ty.clone(), env.clone()];
            if let Some(ms) = slice {
                args.push(json!(ms));
            }
            match self.send(&request("fts", None, "catchUp", args)) {
                Ok(v) => {
                    HAS.store(1, Ordering::Relaxed);
                    return Ok(v);
                }
                Err(e) if is_flush_timeout(&e) || matches!(e.code.as_deref(), Some("FIELD_RESOLVER_PENDING")) => {
                    HAS.store(1, Ordering::Relaxed);
                    if slice.is_none() || Instant::now() >= end {
                        return Err(e);
                    }
                    parked_sleep(Duration::from_millis(2))
                }
                // the first answer is an error of its own: an okdb without catchUp (an unknown method)
                Err(_) if HAS.load(Ordering::Relaxed) == 0 => {
                    HAS.store(2, Ordering::Relaxed);
                    return self.fts_flush(a);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// `fts.reset(type, name, clear, env)`: resolves once the rebuild has settled, as okdb-node `_build` does.
    fn fts_reset(&self, a: &[Value]) -> Result<Value> {
        let ty = a.first().and_then(Value::as_str).ok_or_else(|| Error::code("INVALID_ARGUMENT", "fts.reset: type"))?.to_string();
        let name = a.get(1).and_then(Value::as_str).unwrap_or("").to_string();
        let clear = a.get(2).cloned().unwrap_or(Value::Null);
        let envname = env_name(a.get(3))?;
        drive_build(self, &ty, &name, &envname, Some(clear)).map(|_| Value::Null)
    }
}

/// A `FIELD_RESOLVER_PENDING` of an okdb that parks the build (`capabilities().buildParks`): resume with `buildStep`.
pub fn build_parked(e: &Error) -> bool {
    e.extra.get("details").and_then(|d| d.get("parked")) == Some(&Value::Bool(true))
}

/// [`drive_build_until`] that is never stopped.
pub fn drive_build(db: &DbHost, ty: &str, name: &str, env: &str, first: Option<Value>) -> Result<()> {
    drive_build_until(db, ty, name, env, first, &|| false)
}

/// Start (`first` = the reset's `clear` argument) or continue (`None`: buildStep) an fts build until it settles:
/// BUILD_CONTINUE and a PARKED resolver wait resume with `buildStep` (after a short sleep when okdb waits for its
/// flush or for the resolver). An okdb that does not park gave the build up on FIELD_RESOLVER_PENDING: it is retried as a
/// clearing `reset` (every read again). Bounded by progress, not by time: 120 s without a step that scanned more, or
/// `stop()`, gives up (the build is then abandoned: okdb rebuilds it later). FTS_BUILD_TAKEN_OVER: another
/// process or a reset owns it now, which is no failure of this caller's.
pub fn drive_build_until(db: &DbHost, ty: &str, name: &str, env: &str, first: Option<Value>, stop: &dyn Fn() -> bool) -> Result<()> {
    let at = || vec![json!(ty), json!(name), json!(env)];
    // OKCODE_FTS_STALL_MS: a shorter limit, for tests
    let stall = std::env::var("OKCODE_FTS_STALL_MS").ok().and_then(|v| v.parse().ok()).map_or(FTS_DEADLINE, Duration::from_millis);
    // OKCODE_FTS_STEP_MS: a pause after each build step, for tests (writes and kills land during a build)
    let step_pause = std::env::var("OKCODE_FTS_STEP_MS").ok().and_then(|v| v.parse().ok()).map(Duration::from_millis);
    let mut worked = Instant::now();
    let (mut stepping, mut scanned) = (first.is_none(), Value::Null);
    let mut clear = first.unwrap_or(Value::Bool(true));
    loop {
        // (before every step, the first included: a build okdb finishes in one step still takes this long)
        if let (Some(p), true) = (step_pause, stepping) {
            parked_sleep(p);
            worked = Instant::now();
        }
        let req = if stepping { request("fts", None, "buildStep", at()) } else { request("fts", None, "reset", vec![json!(ty), json!(name), clear.clone(), json!(env)]) };
        let mut nap = 0;
        match db.send(&req) {
            Ok(Value::Bool(false)) => stepping = true,
            Ok(_) => return Ok(()),
            Err(e) if matches!(e.code.as_deref(), Some("FTS_BUILD_CONTINUE") | Some("BUILD_CONTINUE")) => {
                stepping = true;
                if e.extra.get("details").and_then(|d| d.get("wait")) == Some(&Value::Bool(true)) {
                    nap = 10;
                } else {
                    worked = Instant::now();
                }
            }
            Err(e) if build_parked(&e) => {
                stepping = true;
                let now = e.extra.get("details").and_then(|d| d.get("scanned")).cloned().unwrap_or(Value::Null);
                if now != scanned {
                    (worked, scanned) = (Instant::now(), now);
                }
                nap = 20;
            }
            Err(e) if e.code.as_deref() == Some("FIELD_RESOLVER_PENDING") => {
                (stepping, clear, nap) = (false, Value::Bool(true), 10);
            }
            // another process (or a reset) owns the build now and okdb finishes it: not this caller's error
            Err(e) if e.code.as_deref() == Some("FTS_BUILD_TAKEN_OVER") && !stop() => return Ok(()),
            Err(e) => return Err(e),
        }
        if stop() || worked.elapsed() >= stall {
            // also before the first parked answer: a build parked by `ensure` / `reset` is this caller's (an okdb without
            // parking refuses the call)
            let _ = db.send(&request("fts", None, "buildAbandon", at()));
            return Err(if stop() {
                Error::code("OKCODE_BUILD_STOPPED", "the index build was stopped")
            } else {
                Error::code("FTS_READY_TIMEOUT", format!("fts build of {ty} made no progress for {}s", stall.as_secs()))
            });
        }
        if nap > 0 {
            parked_sleep(Duration::from_millis(nap));
        }
    }
}
