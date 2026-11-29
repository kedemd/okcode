//! The addon's own worker threads, for every call that may block on JS.
//!
//! A workspace/store/okcode call can wait on the JS thread mid-flight (a JS access facade, a facade's
//! host functions, an analysis host, the tools host bridge). If such a call held a libuv pool thread,
//! the JS it waits on could need the pool itself (a host facade wrapping localFs, fs.promises,
//! dns, zlib…): with UV_THREADPOOL_SIZE calls in flight every pool thread waits on JS that waits on
//! the pool, forever. So these calls never run on the libuv pool; they run here, and the pool stays
//! free for the leaf work JS awaits (the native localFs facade's calls, which never wait on JS, keep
//! using it).
//!
//! Elastic and bounded: an idle worker takes the next job, a new thread is started only when every
//! worker is busy, at most OKCODE_MAX_THREADS (default 256) live at once (beyond that jobs queue), and a
//! worker idle for OKCODE_THREAD_IDLE_MS (default 5000) exits. Only more than the cap of calls blocked on
//! each other at once (a JS callback awaiting another okcode call, nested past the cap) could still
//! stall; that is far past any real host.
use napi::bindgen_prelude::ToNapiValue;
use napi::{Env, JsObject, Task};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

pub(crate) type Job = Box<dyn FnOnce() + Send>;

struct State {
    queue: VecDeque<Job>,
    idle: usize,
    live: usize,
}

struct Pool {
    st: Mutex<State>,
    cv: Condvar,
    max: usize,
    idle_for: Duration,
}

fn env_num(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|n| *n > 0).unwrap_or(d)
}

fn pool() -> &'static Pool {
    static P: OnceLock<Pool> = OnceLock::new();
    P.get_or_init(|| Pool {
        st: Mutex::new(State { queue: VecDeque::new(), idle: 0, live: 0 }),
        cv: Condvar::new(),
        max: env_num("OKCODE_MAX_THREADS", 256) as usize,
        idle_for: Duration::from_millis(env_num("OKCODE_THREAD_IDLE_MS", 5000)),
    })
}

fn worker(p: &'static Pool) {
    let mut st = p.st.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(job) = st.queue.pop_front() {
            drop(st);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            st = p.st.lock().unwrap_or_else(|e| e.into_inner());
            continue;
        }
        st.idle += 1;
        let (g, to) = p.cv.wait_timeout(st, p.idle_for).unwrap_or_else(|e| e.into_inner());
        st = g;
        st.idle -= 1;
        if to.timed_out() && st.queue.is_empty() {
            st.live -= 1;
            return;
        }
    }
}

/// Run `job` on a pool worker (never the libuv pool, never the JS thread).
pub(crate) fn submit(job: Job) -> Result<(), String> {
    let p = pool();
    let mut st = p.st.lock().unwrap_or_else(|e| e.into_inner());
    st.queue.push_back(job);
    if st.idle >= st.queue.len() {
        p.cv.notify_one();
        return Ok(());
    }
    if st.live >= p.max {
        p.cv.notify_one();
        return Ok(()); // queued: the next worker to finish takes it
    }
    st.live += 1;
    drop(st);
    match std::thread::Builder::new().name("okcode-worker".into()).spawn(move || worker(p)) {
        Ok(_) => Ok(()),
        Err(e) => {
            let mut st = p.st.lock().unwrap_or_else(|e| e.into_inner());
            st.live -= 1;
            // still queued; it runs once any worker is free. With none live, fail it loudly.
            if st.live == 0 {
                st.queue.pop_back();
                return Err(format!("okcode: cannot start a worker thread: {e}"));
            }
            Ok(())
        }
    }
}

/// (live, idle) workers — for tests (`nativeThreads()`).
pub(crate) fn stats() -> (usize, usize) {
    let st = pool().st.lock().unwrap_or_else(|e| e.into_inner());
    (st.live, st.idle)
}

/// A napi Task run on the pool instead of the libuv threadpool → its Promise.
pub(crate) fn spawn<T>(env: &Env, mut task: T) -> napi::Result<JsObject>
where
    T: Task + 'static,
    T::JsValue: ToNapiValue,
{
    let (deferred, promise) = env.create_deferred::<T::JsValue, Box<dyn FnOnce(Env) -> napi::Result<T::JsValue>>>()?;
    submit(Box::new(move || match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.compute())) {
        Ok(Ok(out)) => deferred.resolve(Box::new(move |env| task.resolve(env, out))),
        Ok(Err(e)) => deferred.reject(e),
        Err(_) => deferred.reject(napi::Error::from_reason("okcode: worker panicked")),
    }))
    .map_err(napi::Error::from_reason)?;
    Ok(promise)
}
