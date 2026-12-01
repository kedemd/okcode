//! `okcode`: the one CLI, on okcode-core (no Node; npm's bin/okcode.js only starts this binary).
//!
//! Shape: parse args → open the store (okdb logging off stdout; stdout is the
//! answer, --json must stay parseable) → Okcode::open → the --root workspace through the native
//! LocalFs → one command → ws.flush (writes happen after the answer). Workspace verbs go through
//! `Workspace::call(method, args)` in the JS argument shapes, so each command is "build args,
//! call, render".
//! Files: open.rs (boot), mgmt.rs (management) · look.rs (look-up commands) · edit.rs (edits).

mod args;
mod edit;
mod fastgrep;
mod help;
mod look;
mod mgmt;
mod open;
mod render;

use args::Args;
use open::{open_ws, Boot};
use render::{err, out};
use std::process::ExitCode;

/// The JS `Exit` (a code and an optional stderr message) — and every other failure, already
/// formatted as main's catch prints it (`${code}: ${message}` or the message).
#[derive(Debug)]
pub struct Exit {
    pub code: u8,
    pub message: String,
}

impl Exit {
    pub fn fail(message: String) -> Exit {
        Exit { code: 1, message }
    }
    pub fn from_core(e: okcode_core::Error) -> Exit {
        Exit::fail(e.to_string())
    }
}

/// need(v, usage): undefined, null, '' and a bare boolean flag all fail with the usage line.
pub fn need(v: Option<String>, usage: &str) -> Result<String, Exit> {
    match v {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(Exit::fail(usage.into())),
    }
}

/// The package's version (package.json at build time; the crates have none of their own).
fn version() -> String {
    serde_json::from_str::<serde_json::Value>(include_str!("../../../package.json")).ok().and_then(|v| v["version"].as_str().map(String::from)).unwrap_or_default()
}

type MgmtFn = fn(&Boot, &Args) -> Result<(), Exit>;
type WsFn = fn(&look::Ws, &okcode_core::okcode::Opened) -> Result<(), Exit>;

/// How a command runs: on the store alone, or on the --root workspace.
pub enum Run {
    Mgmt(MgmtFn),
    Ws(WsFn),
}

/// Every command, once: this table IS the dispatch, and help.rs's test holds the help to it.
pub const COMMANDS: &[(&str, Run)] = &[
    ("structure", Run::Ws(|w, _| look::structure(w))),
    ("find", Run::Ws(|w, _| look::find(w))),
    ("refs", Run::Ws(|w, _| look::refs(w))),
    ("callers", Run::Ws(|w, _| look::callers(w))),
    ("callees", Run::Ws(|w, _| look::callees(w))),
    ("supertypes", Run::Ws(|w, _| look::types(w, "supertypes"))),
    ("subtypes", Run::Ws(|w, _| look::types(w, "subtypes"))),
    ("impact", Run::Ws(|w, _| look::impact(w))),
    ("docs", Run::Ws(|w, _| look::docs(w))),
    ("importers", Run::Ws(|w, _| look::importers(w))),
    ("coverage", Run::Ws(|w, _| look::coverage(w))),
    ("grep", Run::Ws(|w, _| look::grep(w))),
    ("glob", Run::Ws(|w, _| look::glob(w))),
    ("outline", Run::Ws(|w, _| look::outline(w))),
    ("read", Run::Ws(|w, _| look::read(w))),
    ("read-at", Run::Ws(|w, _| look::read_at(w))),
    ("packages", Run::Ws(|w, _| look::packages(w))),
    ("ask", Run::Ws(|w, _| look::ask(w))),
    ("edit", Run::Ws(|w, _| edit::edit(w))),
    ("edit-batch", Run::Ws(|w, _| edit::edit_batch(w))),
    ("write", Run::Ws(|w, _| edit::write(w))),
    ("check", Run::Ws(|w, _| edit::check(w))),
    ("status", Run::Mgmt(mgmt::status)),
    ("sync", Run::Mgmt(mgmt::sync)),
    ("reset", Run::Mgmt(mgmt::reset)),
    ("embedders", Run::Mgmt(mgmt::embedders)),
    ("workspaces", Run::Mgmt(mgmt::workspaces)),
    ("remove-workspace", Run::Mgmt(mgmt::remove_workspace)),
    ("stats", Run::Ws(|w, o| mgmt::stats(o, w.a))),
];

/// Under the npm launcher (OKCODE_LAUNCHER_PID): die with it, so a killed
/// launcher leaves nothing running.
#[cfg(target_os = "linux")]
fn die_with_launcher() {
    let Some(pid) = std::env::var("OKCODE_LAUNCHER_PID").ok().and_then(|p| p.parse::<u32>().ok()) else { return };
    extern "C" {
        fn prctl(option: i32, ...) -> i32;
    }
    const PR_SET_PDEATHSIG: i32 = 1;
    const SIGKILL: std::ffi::c_ulong = 9;
    if std::os::unix::process::parent_id() != pid {
        return; // not its child (an inherited variable), or it is gone already
    }
    // SAFETY: prctl(PR_SET_PDEATHSIG, sig) touches no memory of ours.
    unsafe { prctl(PR_SET_PDEATHSIG, SIGKILL) };
    if std::os::unix::process::parent_id() != pid {
        std::process::exit(1);
    }
}
#[cfg(not(target_os = "linux"))]
fn die_with_launcher() {}

// jemalloc for the whole process. `unprefixed_malloc_on_supported_platforms` (Cargo.toml) makes this executable export
// malloc/free, so the okdb addon it loads allocates through jemalloc too. On a fresh django index that is about -15% CPU
// against glibc malloc, with no change to what is stored. jemalloc built into the okdb addon instead was slower here (a
// second allocator in the process) and needs its initial-exec TLS turned off. The Node addon (okcode.node) keeps the
// host's malloc: there Node is the executable.
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> ExitCode {
    die_with_launcher();
    // bytes that are not UTF-8 become U+FFFD (as Node reads argv), never a panic
    let argv: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let a = Args::parse(&argv);
    match run(&a, argv.is_empty()) {
        Ok(()) if render::output_lost() => ExitCode::FAILURE,
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if !e.message.is_empty() {
                err(&e.message);
            }
            ExitCode::from(e.code)
        }
    }
}

fn run(a: &Args, no_args: bool) -> Result<(), Exit> {
    okcode_core::trace_mark("start");
    // One command per process: it arrived now, so the walk of its own open is a freshness check of it. (Every command
    // here runs once and exits; a long-lived mode — server, REPL, watch — must NOT set this: see fresh::ARRIVAL.)
    okcode_core::workspace::fresh::set_call_arrival(std::time::Instant::now());
    let cmd = a.cmd.as_deref();
    if cmd.is_none() || cmd == Some("help") || a.flags.contains_key("help") || a.flags.contains_key("h") {
        let topic = if cmd == Some("help") { a.positional.first().map(String::as_str) } else { cmd };
        match topic.and_then(help::help) {
            Some(h) => out(h),
            None => {
                out(help::USAGE);
                if let Some(t) = topic.filter(|t| *t != "help") {
                    return Err(Exit::fail(format!("unknown command \"{t}\"")));
                }
            }
        }
        return if no_args { Err(Exit { code: 1, message: String::new() }) } else { Ok(()) };
    }
    let cmd = cmd.unwrap_or_default();
    if std::env::var("OKCODE_VERBOSE").is_ok_and(|v| !v.is_empty()) {
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "?".into());
        err(&format!("# okcode {} {exe}", version()));
    }
    let Some((_, how)) = COMMANDS.iter().find(|(n, _)| *n == cmd) else {
        return Err(Exit::fail(format!("unknown command \"{cmd}\" — okcode --help")));
    };
    let b = Boot::new(a);
    if cmd == "grep" {
        if let Some(r) = fastgrep::try_run(&b, a) {
            return r;
        }
    }
    let verb = match how {
        Run::Mgmt(f) => return f(&b, a),
        Run::Ws(f) => f,
    };
    let (s, opened) = open_ws(&b, a)?;
    let root = b.root.to_string_lossy().into_owned();
    let w = look::Ws { tw: s.oc.tool_ws(opened.clone(), Some(root.clone())), root, a };
    let r = (|| {
        verb(&w, &opened)?;
        // Writes happen after the answer, never in front of it.
        opened.ws.call("flush", &[]).map_err(Exit::from_core)?;
        Ok(())
    })();
    s.close();
    r
}
