//! The text answers of the look-up commands, shared by the CLI (`okcode callers …`) and the model-facing
//! tools (`code_callers` …): one renderer per answer, over the workspace call's result.
//!
//! Two forms: the compact default, and the full form (`--full` / `full: true` / `createTools({ verbosity:
//! 'full' })`), which is okcode 1.x's text, kept line for line per surface (`full_cli`, `full_tool`). What
//! differs by surface in the compact form is only how the next call is spelled (`--offset 8` vs `offset=8`).
pub mod js;
mod calls;
mod defs;
mod full_cli;
mod full_tool;
mod refs;
mod sig;
mod sites;

pub use defs::paged;
pub use sites::rows_note;
pub use sig::clean as clean_signature;

pub use calls::{ambiguous_limit, INLINE_MAX_DEFS, INLINE_MAX_SITES};
pub(crate) use full_tool::push_capped;

use serde_json::Value;

/// Rows a listing shows at most (the rest is counted, with the offset that continues it).
pub const LIST_LINES: usize = 100;
/// The most rows an explicit page size (CLI `--limit` of callers / impact) asks for.
pub const PAGE_MAX: usize = 500;
/// Characters a listing's rows take at most.
pub const LIST_CHARS: usize = 24_000;

/// Who reads the answer: how a follow-up call is spelled in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Surface {
    Cli,
    #[default]
    Tool,
}

/// How to render one answer.
#[derive(Clone, Debug)]
pub struct View {
    pub surface: Surface,
    /// okcode 1.x's full text
    pub full: bool,
    /// list name-only call sites even where they would be summarised
    pub names: bool,
    /// where a paged listing resumes
    pub offset: usize,
    /// rows of a compact callers / impact page (LIST_LINES; the CLI's explicit --limit, at most PAGE_MAX)
    pub page: usize,
    /// the size budget of an answer (a tool's grepMaxChars)
    pub max_chars: usize,
}

impl View {
    pub fn new(surface: Surface) -> View {
        View { surface, full: false, names: false, offset: 0, page: LIST_LINES, max_chars: 12_000 }
    }
}

/// callers (direction callers): an ok result.
pub fn callers(r: &Value, v: &View) -> String {
    if !v.full {
        return calls::callers(r, v);
    }
    match v.surface {
        Surface::Cli => full_cli::callers(r),
        Surface::Tool => full_tool::callers(r),
    }
}

/// impact of one symbol: an ok result.
pub fn impact_symbol(r: &Value, v: &View) -> String {
    if !v.full {
        return calls::impact_symbol(r, v);
    }
    match v.surface {
        Surface::Cli => full_cli::impact_symbol(r),
        Surface::Tool => full_tool::impact_symbol(r, v.max_chars),
    }
}

/// impact of the current changes (no symbol), compact: an ok result with changed files (None: the full form
/// is the surface's own, unchanged code).
pub fn impact_changes(r: &Value, v: &View) -> Option<String> {
    (!v.full).then(|| calls::impact_changes(r, v))
}

/// find (definitions), CLI: a non-empty result.
pub fn find_cli(hits: &Value, q: &str, v: &View) -> String {
    if !v.full {
        return defs::find_cli(hits, q, v);
    }
    full_cli::find(hits)
}

/// refs, CLI: a non-empty result.
pub fn refs_cli(hits: &Value, q: &str, v: &View) -> String {
    if !v.full {
        return refs::refs_cli(hits, q, v);
    }
    full_cli::refs(hits, q)
}

/// code_find { uses: true }, compact: the header line (with `scope`) and the rows.
pub fn uses_tool(hits: &Value, q: &str, scope: &str, v: &View) -> String {
    refs::answer(hits, q, scope, v, v.offset).join("\n")
}

/// importers, CLI: an ok result with importers.
pub fn importers_cli(r: &Value, v: &View) -> String {
    if !v.full {
        return defs::importers_cli(r, v);
    }
    full_cli::importers(r)
}

/// code_find's rows: definitions, or uses with `uses` (the heading and footers are the tool's).
pub fn find_rows_tool(hits: &[Value], uses: bool, v: &View) -> String {
    if !v.full && !uses {
        return defs::find_rows(hits).join("\n");
    }
    debug_assert!(v.full || !uses, "compact uses render through uses_tool");
    full_tool::find_rows(hits, uses)
}

/// outline of one file in pieces (an ok result, not a library folder); `importers` is importers({ limit: 8 }).
pub fn outline(o: &Value, importers: Option<&Value>, what: &str, v: &View) -> String {
    if !v.full {
        return defs::outline(o, importers, what, v);
    }
    full_tool::outline(o, importers, what)
}
