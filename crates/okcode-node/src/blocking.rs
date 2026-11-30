//! The addon's own worker threads, for every call that may block on JS.
//!
//! A workspace/store/okcode call can wait on the JS thread mid-flight (a JS access facade, a facade's
//! host functions, an analysis host, the tools host bridge, the okdb bridge). If such a call held a
//! libuv pool thread, the JS it waits on could need the pool itself (a host facade wrapping localFs,
//! fs.promises, dns, zlib…): with UV_THREADPOOL_SIZE calls in flight every pool thread waits on JS that
//! waits on the pool, forever. So these calls never run on the libuv pool; they run here, and the pool
//! stays free for the leaf work JS awaits (the native localFs facade's calls, which never wait on JS,
//! keep using it).
//!
//! The pool:
//! - a warm floor of min(cores, 4) workers (like libuv's 4) that never retire: per-thread caches
//!   (QuickJS runtimes, tree-sitter parsers) stay warm for spaced calls;
//! - above the floor a worker starts only when a queued job has waited GROW_DELAY with no free worker
//!   (one start per GROW_DELAY) and fewer than `cores` workers are running (not parked in a JS round
//!   trip): CPU-bound bursts queue instead of growing threads (and per-thread caches); workers above
//!   the floor retire after OKCODE_THREAD_IDLE_MS (default 5000) idle;
//! - OKCODE_MAX_THREADS (default 256) is a soft cap: past it jobs queue, but when the queue makes no
//!   progress for STALL (calls blocked on each other: a facade or tools host calling back into
//!   okcode), one more worker starts (warned once), so nesting can never deadlock the pool;
//! - 16 MiB stacks, like the parse pool: QuickJS and the extractors recurse.
//!
//! Settling: every promise settles through `Settle`, which registers an env cleanup hook so a call
//! still in flight when its env goes away (a worker_threads Worker terminated, the env torn down)
//! never touches the freed deferred: the worker settles only while the env is alive.
use napi::bindgen_prelude::ToNapiValue;
use napi::{sys, Env, JsDeferred, JsObject, Task};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A job: called with None to run, or Some(reason) when it can never run (no worker could start).
pub(crate) type Job = Box<dyn FnOnce(Option<String>) + Send>;

const STACK: usize = 16 << 20;
const GROW_DELAY: Duration = Duration::from_micros(1500);
const STALL: Duration = Duration::from_millis(50);
thread_local! {
    static IS_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Workers parked in a JS round trip (round_trip).
static BLOCKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Queued {
    id: u64,
    at: Instant,
    job: Job,
}

struct State {
    queue: VecDeque<Queued>,
    idle: usize,
    live: usize,
    last_start: Instant,
    last_progress: Instant,
}

struct Pool {
    st: Mutex<State>,
    work: Condvar,
    grow: Condvar,
    floor: usize,
    cores: usize,
    max: usize,
    idle_for: Duration,
    warned: AtomicBool,
}

fn env_num(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|n| *n > 0).unwrap_or(d)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn pool() -> &'static Pool {
    static P: OnceLock<Pool> = OnceLock::new();
    P.get_or_init(|| {
        let max = env_num("OKCODE_MAX_THREADS", 256) as usize;
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        Pool {
            st: Mutex::new(State { queue: VecDeque::new(), idle: 0, live: 0, last_start: Instant::now(), last_progress: Instant::now() }),
            work: Condvar::new(),
            grow: Condvar::new(),
            floor: cores.min(4).min(max).max(1),
            cores,
            max,
            idle_for: Duration::from_millis(env_num("OKCODE_THREAD_IDLE_MS", 5000)),
            warned: AtomicBool::new(false),
        }
    })
}

fn start_worker(p: &'static Pool) -> std::io::Result<()> {
    // test hook: simulate a host out of threads (every call must still settle)
    static FAIL: OnceLock<bool> = OnceLock::new();
    if *FAIL.get_or_init(|| std::env::var_os("OKCODE_TEST_NO_THREADS").is_some()) {
        return Err(std::io::Error::other("OKCODE_TEST_NO_THREADS"));
    }
    std::thread::Builder::new().name("okcode-worker".into()).stack_size(STACK).spawn(move || worker(p)).map(|_| ())
}

fn worker(p: &'static Pool) {
    okcode_core::db::count_parked_here();
    IS_WORKER.with(|c| c.set(true));
    let mut st = lock(&p.st);
    loop {
        if let Some(q) = st.queue.pop_front() {
            st.last_progress = Instant::now();
            drop(st);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (q.job)(None)));
            st = lock(&p.st);
            continue;
        }
        st.idle += 1;
        let (g, to) = p.work.wait_timeout(st, p.idle_for).unwrap_or_else(|e| e.into_inner());
        st = g;
        st.idle -= 1;
        // only workers above the warm floor retire
        if to.timed_out() && st.queue.is_empty() && st.live > p.floor {
            st.live -= 1;
            return;
        }
    }
}

/// The grower: starts a worker when a queued job waited GROW_DELAY with no free worker, and past the
/// cap when the queue stalls. One thread, parked while the queue is empty.
fn grower(p: &'static Pool) {
    let mut st = lock(&p.st);
    loop {
        let Some(oldest) = st.queue.front().map(|q| (q.id, q.at)) else {
            st = p.grow.wait(st).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        let now = Instant::now();
        let due = (oldest.1 + GROW_DELAY).max(st.last_start + GROW_DELAY);
        if st.idle >= st.queue.len() || now < due {
            let wait = if now < due { due - now } else { GROW_DELAY };
            st = p.grow.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
            continue;
        }
        // parked = waiting on the JS thread: our round trips, and okcode-core's okdb submits and retry sleeps
        let parked = BLOCKED.load(Ordering::Relaxed) + okcode_core::db::PARKED.load(Ordering::Relaxed);
        let running = (st.live - st.idle).saturating_sub(parked);
        if st.live >= p.max || running >= p.cores {
            // CPU-bound (enough workers running) or at the soft cap: grow only when nothing has been
            // dequeued for STALL (calls blocked on each other: a facade or host calling back into okcode)
            let stalled = now.duration_since(st.last_progress);
            if stalled < STALL {
                st = p.grow.wait_timeout(st, STALL - stalled).unwrap_or_else(|e| e.into_inner()).0;
                continue;
            }
            if st.live >= p.max && !p.warned.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "okcode: {} worker threads (OKCODE_MAX_THREADS) are all waiting on calls queued behind them; starting more past the cap",
                    p.max
                );
            }
            st.last_progress = now;
        }
        st.live += 1;
        st.last_start = now;
        drop(st);
        let r = start_worker(p);
        st = lock(&p.st);
        if r.is_err() {
            st.live -= 1;
            if st.live == 0 {
                if let Some(job) = take_by_id(&mut st, oldest.0) {
                    drop(st);
                    job(Some(NO_THREAD.into()));
                    st = lock(&p.st);
                }
            } else {
                // retry later; the live workers keep draining the queue
                st = p.grow.wait_timeout(st, STALL).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
    }
}

/// Remove exactly the job `id` (never another caller's); the caller fails it outside the lock.
fn take_by_id(st: &mut State, id: u64) -> Option<Job> {
    let i = st.queue.iter().position(|q| q.id == id)?;
    st.queue.remove(i).map(|q| q.job)
}

const NO_THREAD: &str = "okcode: cannot start a worker thread";

/// Start the grower once; if the thread cannot start, try again on a later submit (the floor works
/// meanwhile).
fn ensure_grower(p: &'static Pool) {
    static STARTED: AtomicBool = AtomicBool::new(false);
    static STARTING: Mutex<()> = Mutex::new(());
    if STARTED.load(Ordering::Acquire) {
        return;
    }
    let _g = lock(&STARTING);
    if !STARTED.load(Ordering::Acquire) && std::thread::Builder::new().name("okcode-grow".into()).spawn(move || grower(p)).is_ok() {
        STARTED.store(true, Ordering::Release);
    }
}

/// Run `job` on a pool worker (never the libuv pool, never the JS thread). The job is always either run
/// or failed (called with Some(reason)).
pub(crate) fn submit(job: Job) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let p = pool();
    ensure_grower(p);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut st = lock(&p.st);
    st.queue.push_back(Queued { id, at: Instant::now(), job });
    if st.idle >= st.queue.len() {
        p.work.notify_one();
        return;
    }
    if st.live < p.floor {
        st.live += 1;
        drop(st);
        if start_worker(p).is_err() {
            let mut st = lock(&p.st);
            st.live -= 1;
            let job = if st.live == 0 { take_by_id(&mut st, id) } else { None };
            drop(st);
            if let Some(job) = job {
                job(Some(NO_THREAD.into()));
            }
        }
        return;
    }
    p.work.notify_one();
    p.grow.notify_one();
}

/// (live, idle, queued, floor) — for tests (`nativeThreads()`).
pub(crate) fn stats() -> (usize, usize, usize, usize) {
    let p = pool();
    let st = lock(&p.st);
    (st.live, st.idle, st.queue.len(), p.floor)
}

// ── settling across env teardown ───────────────────────────────────────────

/// Liveness of one JS environment as seen from worker threads: set false by an env cleanup hook
/// (a worker_threads Worker terminated, the env torn down). Hold the lock while touching anything
/// owned by the env (a deferred, a threadsafe function) so the hook waits for that to finish.
pub(crate) struct Life {
    dead: Mutex<bool>,
}

unsafe extern "C" fn life_hook(arg: *mut c_void) {
    // borrows the hook's reference, never frees it: a settle racing teardown may still hold the
    // pointer (it leaks only when the env goes with the call in flight)
    let l = unsafe { &*(arg as *const Life) };
    *lock(&l.dead) = true;
}

impl Life {
    /// A Life whose hook stays registered until the env goes (one per facade / host bridge).
    pub(crate) fn watch(env: &Env) -> napi::Result<Arc<Life>> {
        let l = Arc::new(Life { dead: Mutex::new(false) });
        let p = Arc::into_raw(l.clone()) as *mut c_void;
        let st = unsafe { sys::napi_add_env_cleanup_hook(env.raw(), Some(life_hook), p) };
        if st != sys::Status::napi_ok {
            drop(unsafe { Arc::from_raw(p as *const Life) });
            return Err(napi::Error::from_reason("okcode: cannot watch the JS environment"));
        }
        Ok(l)
    }
    /// Run `f` only while the env is alive (holding the liveness lock); false = the env is gone.
    pub(crate) fn alive<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        let g = lock(&self.dead);
        if *g {
            return None;
        }
        let r = f();
        drop(g);
        Some(r)
    }
    pub(crate) fn is_dead(&self) -> bool {
        *lock(&self.dead)
    }
}

struct HookPtr(*mut c_void);
unsafe impl Send for HookPtr {}

/// A promise settled from a worker thread, safely across env teardown.
pub(crate) struct Settle<D: ToNapiValue + 'static> {
    deferred: JsDeferred<D, Box<dyn FnOnce(Env) -> napi::Result<D>>>,
    life: Arc<Life>,
    hook: HookPtr,
}

impl<D: ToNapiValue + 'static> Settle<D> {
    /// On the JS thread. The cleanup hook is registered after the deferred's threadsafe function, so
    /// it runs before that is freed (hooks run in reverse order).
    pub(crate) fn new(env: &Env) -> napi::Result<(Settle<D>, JsObject)> {
        let (deferred, promise) = env.create_deferred::<D, Box<dyn FnOnce(Env) -> napi::Result<D>>>()?;
        let life = Arc::new(Life { dead: Mutex::new(false) });
        let p = Arc::into_raw(life.clone()) as *mut c_void;
        let st = unsafe { sys::napi_add_env_cleanup_hook(env.raw(), Some(life_hook), p) };
        if st != sys::Status::napi_ok {
            drop(unsafe { Arc::from_raw(p as *const Life) });
            return Err(napi::Error::from_reason("okcode: cannot watch the JS environment"));
        }
        Ok((Settle { deferred, life, hook: HookPtr(p) }, promise))
    }

    /// From any thread: settle with what `f` builds on the JS thread (an Err rejects). A no-op once
    /// the env is gone.
    pub(crate) fn settle(self, f: impl FnOnce(Env) -> napi::Result<D> + 'static) {
        let Settle { deferred, life, hook } = self;
        life.clone().alive(move || {
            deferred.resolve(Box::new(move |env: Env| {
                // A teardown drains queued calls with a NULL env: touch nothing then.
                if env.raw().is_null() {
                    return Err(napi::Error::from_reason("okcode: the JS environment is gone"));
                }
                // settled while alive: unregister the hook, then drop the reference it held
                unsafe {
                    if sys::napi_remove_env_cleanup_hook(env.raw(), Some(life_hook), hook.0) == sys::Status::napi_ok {
                        drop(Arc::from_raw(hook.0 as *const Life));
                    }
                }
                f(env)
            }));
        });
    }

    pub(crate) fn reject(self, e: napi::Error) {
        self.settle(move |_| Err(e));
    }
}

/// A napi Task run on the pool instead of the libuv threadpool → its Promise.
pub(crate) fn spawn<T>(env: &Env, task: T) -> napi::Result<JsObject>
where
    T: Task + 'static,
    T::JsValue: ToNapiValue + 'static,
{
    let (settle, promise) = Settle::<T::JsValue>::new(env)?;
    submit(Box::new(move |fail: Option<String>| {
        let mut task = task;
        if let Some(why) = fail {
            return settle.reject(napi::Error::from_reason(why));
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.compute())) {
            Ok(Ok(out)) => settle.settle(move |env| task.resolve(env, out)),
            Ok(Err(e)) => settle.reject(e),
            Err(_) => settle.reject(napi::Error::from_reason("okcode: worker panicked")),
        }
    }));
    Ok(promise)
}

/// A worker's round trip to the JS thread: `post` (a threadsafe-function call) runs only while the env
/// is alive, then the reply is awaited, giving up once the env is gone (a terminated Worker never
/// answers). The caller drops its pending entry on Err.
pub(crate) fn round_trip<R>(life: &Life, post: impl FnOnce() -> napi::Status, rx: &std::sync::mpsc::Receiver<R>) -> Result<R, String> {
    // parked on the JS thread: not counted as running, so the pool may grow past `cores` meanwhile
    struct Parked;
    impl Drop for Parked {
        fn drop(&mut self) {
            BLOCKED.fetch_sub(1, Ordering::Relaxed);
        }
    }
    // only pool workers count (a parse-pool or flusher thread is not ours)
    let _parked = IS_WORKER.with(|c| c.get()).then(|| {
        BLOCKED.fetch_add(1, Ordering::Relaxed);
        Parked
    });
    match life.alive(post) {
        None => return Err("the JS environment is gone".into()),
        Some(napi::Status::Ok) => {}
        Some(st) => return Err(format!("the JS thread is gone ({st:?})")),
    }
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(r) => return Ok(r),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err("no reply".into()),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if life.is_dead() {
                    return Err("the JS environment is gone".into());
                }
            }
        }
    }
}
