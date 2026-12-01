//! okcode-core — the stateful core: the okdb-backed `Store` (lib/store.js), the `Workspace`
//! (lib/workspace.js), the public API `Okcode` (lib/okcode.js) and the model-facing `Tools`
//! (lib/tools.js).
//!
//! Threading model: every public API is SYNC and `Send + Sync`. The Node binding runs each call on
//! the libuv threadpool (napi AsyncTask), so JS stays async. Interior state lives behind locks
//! (`workspace::state`); a lock is NEVER held across an access-facade call or a store call (a JS
//! facade is served by the JS thread, which may itself be waiting for that lock → deadlock).
//!
//! An okdb instance is single-threaded: it lives on one owner thread per database
//! (`db::DbHost`); the store talks to it through okdb's C bridge (`DbHost::call`).
pub mod db;
pub mod fts_build;
pub mod error;
pub mod host;
pub mod host_analysis;
pub mod okcode;
pub mod pure;
pub mod record;
pub mod render;
pub mod store;
pub mod tools;
pub mod workspace;

pub use error::{Error, Result};
pub use record::FileRecord;
pub use okcode::Okcode;
pub use store::Store;
pub use tools::Tools;
pub use workspace::{Options, Workspace};

/// Re-export so the binding and tests see one analysis layer.
pub use okcode_analysis as analysis;
pub use okcode_analysis::access::Access;

/// Return freed heap pages to the OS (glibc keeps them reserved otherwise). Called after the bulk,
/// short-lived allocations of a load, so a long-lived host's resident memory is what it holds.
/// OKCODE_TRACE_OPEN: `TRACE +<ms since the first mark> <what>` on stderr at the steps of an open (where a CLI
/// command's time goes).
pub fn trace_mark(what: &str) {
    static ON: std::sync::OnceLock<Option<std::time::Instant>> = std::sync::OnceLock::new();
    if let Some(t0) = ON.get_or_init(|| std::env::var("OKCODE_TRACE_OPEN").is_ok().then(std::time::Instant::now)) {
        eprintln!("TRACE +{:.1}ms {what}", t0.elapsed().as_secs_f64() * 1e3);
    }
}

pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: malloc_trim only releases free memory held by the allocator; it has no preconditions.
        unsafe {
            malloc_trim(0);
        }
    }
}
