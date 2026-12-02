# Upgrading from okcode 1.1 to 2.0

Method and CLI command names stay, and an existing store opens without manual steps (the first open re-parses every
file and relinks). Breaking: `close()` is final, `includeAmbiguous`
changes the shape of `callers`, the CLI is the native binary (some error texts differ), and **the text answers are
compact by default** (JSON and the library's return values are unchanged).

- **Compact text answers.** The text of `okcode callers / impact <symbol> / find / refs / importers / outline / grep /
  ask` and of the `code_*` tools changed; anything that parses it must change too, or ask for the old text:
  `--full` on the CLI, `full: true` on a tool call, or `createTools({ verbosity: 'full' })` for every call (a call's own
  `full` wins). `--json` and the workspace methods return exactly what they did. In the compact form:
  - callers and impact answer with **one list** grouped by file (path once, then `line Caller`): bound rows untagged,
    `~` = a PHP call bound only because one definition has the name, `?` = a call site bound by name only. The header
    counts sites per tag and a legend line explains each tag that occurs. Name-only sites are listed when they are few
    (at most 30, and while bound or `~` rows exist only if at most 3 definitions share the name), else one line counts
    them; `--names` / `names=true` lists them anyway. A long list pages with `--offset N` / `offset=N`, 100 rows a
    page, cutting `?` rows before `~` before bound ones; a row is a caller (bound or `~`) or one `?` site, and the
    page's bracketed line says which (`[rows 1-100 of 215 callers and ? sites; …]`). The binding kind (`[import]`, `[this]`, …) and `file#` caller prefixes are
    `--full` only; `×n` is on every row. impact keeps its tests per tier and ends with one `incomplete:` line of
    counts; the `scope:` prose is `--full` only.
  - find: `fn Class.method(params)  file:a-b`, rank order kept, a file's consecutive hits under one path line; docs,
    spans, `[exported]` and `at=` are `--full` only. outline: `a-b signature` rows, members under their class, a
    count of importers instead of the list, no docs, `at=` or read hint. importers: a directory shared by consecutive
    rows printed once, the kind only when it is not `import`. refs: per file its label once and per enclosing symbol
    its lines, text only for textual hits in code. grep and ask drop `at=` (read and the edit receipts keep it).
  - **`--limit` on callers / impact also sets the compact page size** (a behaviour change): it stays the walk's cap
    on distinct callers, at most 500 rows go on a page, and a page never lowers the walk (it reaches at least 500
    callers and the end of the page asked for, so `--offset 5 --limit 5` lists callers 6-10). `--json` and `--full`
    keep `--limit` as the walk's cap only. A capped walk prints its total as `N+` and a line naming the call that lifts
    it: `[capped: the walk stopped at 500 callers; more: --limit 1000]` (`code_callers` / `code_impact` take `limit`,
    `limit=1000`).
  - What a list leaves out is said by one bracketed line directly under that list: `[rows a-b of N …; more: …]` for
    a cut page (`[rows 1-2 of 9; more: --offset 2]`), `[rows a-b of N …; end]` for the last page of a continuation,
    `[not shown: …]` for rows that are not listed (`[not shown: 110 ? sites (name only; 4 definitions share the
    name); list them: --names]`, a workspace that lists fewer sites, lines over grep's `--max-per-file`),
    `[capped: …]` for a stopped walk, and `[offset N is past the end; M rows in all]` (grep: `[page N is past the
    end; …]`). The header of a cut or continued list carries `(rows a-b)`. This covers callers, impact, find, refs,
    importers, outline, glob and grep. Inner lists (tests, docs, value sites, overrides, the changed symbols) end in
    `… N more (all: --json)` where the JSON holds them all, `… N more (all: --names)` for the tests of the `?` sites,
    else `… N more, not listed`. The CLI says `--offset N` / `--names` (and repeats `--names` in `more:` on a page
    that listed `?` sites by it), the tools `offset=N` / `names=true`; CLI `grep` and `glob` name their flags too.
  - **One-line spans print as `a.js:1`**, not `a.js:1-1` (find, outline): a script that matched `:N-N` must match
    `:N` too.
  - **Error lines and exit codes are unchanged**, including the `(code_grep "…")` / `(code_ask "…")` prefix of a
    miss: the CLI's exit 1 keys on it. Only their hint text speaks CLI on the CLI (`okcode ask`, `--glob/--path`).
  - `impact` of the current changes (no symbol) answers with the same one list, its changed symbols on one line.
- **`callers` / `impact(symbol)` take `ambiguousLimit` and `ambiguousOffset`**: how many name-only sites
  `ambiguous.shown` / `nameOnly.shown` list (default 8 / 100, as before) and from where. A bridged workspace (a host's own
  object) may ignore them; the compact text then says how many sites it could not list.

- **The standalone `okcode` binary uses jemalloc** (the Node addon does not). An allocator preloaded with
  `LD_PRELOAD` is therefore ignored by the binary, and valgrind needs `--soname-synonyms=somalloc=NONE` to follow its
  allocations. Like the addon it runs on linux-x64 with glibc 2.28+ only (docs/NATIVE.md): musl (Alpine) cannot run it.
- **`close()` is final.** `ws.close()` and `oc.close()` let calls in flight finish, then refuse every later call with
  `OKCODE_CLOSED` (it used to be a flush, after which the object went on working). A workspace object you kept after
  `oc.reset(id, { scope: 'all' })`, `oc.removeWorkspace(id)` or re-adding the same id is closed: take the new one from
  `oc.workspace(id)` / `addWorkspace`.
- **Close okcode before your okdb.** A host that passes its own okdb (`open({ db })`, `openStore`) awaits `ws.close()` /
  `oc.close()` before `db.close()`.
- **Close and reset wait for calls in flight**, so they may wait up to 120 s behind an `ask` whose embedder is slow.
  A call-graph question that waits for another process's relink of the same store waits at most 10 s, and a close
  ends that wait, and its own relink, at the next chunk.
- **Never await a close from a callback of the same workspace.** `ws.close()`, `oc.removeWorkspace(id)`,
  `oc.reset(id)` or `oc.close()` awaited inside that workspace's own access-facade method rejects with
  `OKCODE_CLOSE_IN_CALLBACK`; inside an embedder callback it hangs. Close after the callback returned.
- **Threads.** Calls that may wait on JavaScript run on okcode's own threads, not libuv's pool: at most
  `OKCODE_MAX_THREADS` (default 256, a soft cap) live, idle ones exit after `OKCODE_THREAD_IDLE_MS` (default 5000);
  `nativeThreads()` reports them. A call waiting on your JS facade or embedder no longer holds a libuv pool thread.
- **A refresh (or the open's walk) counts as a freshness check.** For `freshnessWindowMs` (default 2000) after a
  `refresh()` / `sync()` or the walk of an open, lookups (find, ask, callers, …) do not check the tree again: a file
  created in that window is seen by the first lookup after it ends (grep and glob still check every call). Set
  `freshnessWindowMs: 0` to check before every lookup.
- **New files are seen without a sync.** Lookups check the workspace's directories first (at most one check per
  `freshnessWindowMs`, default 2000; grep and glob every time). A facade without `statTree` / `listDirs` works as
  before. `trackNewFiles: false` turns it off (for example on a network filesystem whose server clock lags by minutes;
  see docs/DESIGN.md).
- **The first open after the upgrade re-reads and re-parses every file** (the analysers changed). An older okcode and this
  one sharing a store re-parse again on each switch; answers stay correct.
- **The first call-graph query after the upgrade relinks everything** (callers, callees, impact, subtypes, …): the
  link table now records whether its last sync finished, and a store written by an older okcode has no such record.
  On vscode under load that took about 143 s; later queries relink only what changed, and a refresh or an edit relinks
  in the background once a call-graph question was asked.
- **The link table is stored packed** (store format 4): per file one pack of its link rows plus reverse postings, instead
  of one row per link with three okdb indexes. okcode 1.1.0 writes format 3: at the first open by 2.0 such a store drops
  only its link table (`links`, `linkfiles`) and relinks it; files, symbols, the full-text indexes and the embeddings
  stay (a failed drop fails the open and leaves the store at format 3). The first open also re-parses every file (the
  analysers changed): on django the first command took ~27 s. Answers then equal a fresh 2.0 index's as sets and
  totals; their order (and which entries a capped list shows) follows the file ids, which the store keeps from 1.1.0.
- **Do not open a 2.0 store with okcode 1.x.** 1.x sees format 4 as unknown, removes the workspace's okdb environment
  (`removeEnvironment`: every row, the full-text indexes and the EMBEDDINGS) and rebuilds it from scratch (django: ~27 s,
  plus re-embedding everything). Keep one okcode version per store; a downgrade costs a full re-index.
- **`OKCODE_BUSY`**: a call-graph question (callers, callees, impact, importers, refs, …) while another process relinks
  the same store waits up to 10 s, then rejects with `OKCODE_BUSY` (naming that process). Retry it.
- **CLI `grep` does not update the index.** It reads the files as they are (as fresh as the indexed grep after its
  freshness check) but no longer re-indexes changed files or creates a missing store on the way; the next indexed
  command (find, callers, sync, …) does, at any workspace size. A shared `--store`, the store flags (`--license`, `--fts`,
  `--trigram`, `--embedder-config`) and `OKCODE_GREP_FAST=0` keep the indexed path; so does a tree of more text than
  min(8 GB, half the RAM) whose store already exists and has been indexed (`OKCODE_GREP_SCAN_MAX_BYTES` sets that size).
- **grep's trigram index** needs an okdb whose builds park (`capabilities().buildParks`). okcode 2.0 requires
  `@kedem/okdb` `^3.4.1`; a host that passes its own older okdb gets grep's previous path. With one it is built in
  the background for remote stores and for local stores of 10,000+ indexed files or
  100 MB+ of indexed text (`trigram: 'auto'`); a smaller local store that has one from an earlier version drops it at
  its next scan (`status()`: `trigram.status: 'off'` with the reason). `trigram: true` keeps it at any size.
- **A new workspace's full-text indexes come after its first scan.** On a fresh store over `localFs` (okdb with
  `buildParks`) the symbol index, the word index and `tri` are built in one go once the initial scan is written, in the
  background: `addWorkspace` returns without them (find matches names by substring meanwhile). Meanwhile grep scans (same answers), `find`/`ask` set `contentEyeSkipped` with
  `contentIndex: 'building'`, and `status()` says `building`. `ws.sync()` and `ws.flush()` wait for the build; so does
  the CLI (`okcode sync`; any other command on a fresh store waits for it before it answers). A missing word index over
  existing rows (an interrupted build, `fts: 'symbols'` → `'full'`) is rebuilt the same way instead of at the open.
  Remote facades (shell, JS) keep building them as the files are written.
- **The call graph is built after the first scan.** A long-lived process builds a never-built call graph in the
  background once its first scan is written (CPU after `addWorkspace` returns; `callGraphAtScan: false` turns it
  off), then keeps it up to date after refreshes and edits. `okcode sync` builds it too, so it takes longer and the
  first call-graph command after it is fast.
- **`includeAmbiguous`** (callers) lists name-only callers as their own group (`nameOnly`) instead of mixing them into
  `callers`; PHP callers bound by a unique name are in `uniqueName`, functions passed as values in `valueReferences`.

# Upgrading from okcode 0.2 to 1.0

okcode 1.0 keeps 0.2's API, CLI and store layout; what changes is what it runs on.

## 1. okdb v3

okcode 1.0 depends on `@kedem/okdb` `^3`. If your host uses okdb itself, move it to v3 first (okdb's own upgrading
notes cover that); npm then shares one okdb between your host and okcode.

- **You pass `db`** (`okcode.open({ db })`): pass your okdb v3 instance, opened as usual. okcode uses it through okdb's
  C bridge — the same instance, the same processors, no second copy of the store in memory. okcode never closes it.
  A v2 instance fails with `OKCODE_OKDB_V3_REQUIRED`.
- **You pass `path`** (`okcode.open({ path })`): okcode opens the store with its own `@kedem/okdb` dependency and closes
  it on `close()`, as before.
- **Stores**: okdb v3 keeps v2's on-disk format, so an existing okcode store opens as is; okcode's own data (files,
  symbols, packages, full-text and embedding pipelines) is unchanged.

If you cannot move to okdb v3 yet, stay on okcode 0.2.

## 2. The native addon

okcode 1.0 is native. The package bundles the addon (and a standalone `okcode` binary) for linux-x64 with glibc 2.28+
(Debian 11+, Ubuntu 20.04+, RHEL 8+); `OKCODE_NATIVE_BINARY` overrides it. On other platforms `require('@kedem/okcode')`
throws `OKCODE_UNSUPPORTED_PLATFORM`. Details: [NATIVE.md](NATIVE.md).

## 3. Things that differ

- **Deep requires**: 1.0.0 keeps the JavaScript under `src/` as 0.2 did; from 1.0.1 it is under `lib/`
  (`@kedem/okcode/lib/tools`, and so on). `require('@kedem/okcode')` itself is unchanged.
- **Validation messages** for JavaScript come from oxc, not acorn: a refused edit's diagnostic reads differently; which
  edits are refused does not change. The diagnostic `source` names (`javascript-acorn`, `javascript-node-check`) and
  `extract()`'s `extractor: 'acorn' | 'treesitter-tsx'` keep their 0.2 values.
- **Grammars** are built in: the `web-tree-sitter` optional dependency and the "runtime unavailable" state are gone.
  In `lib/analysis/treesitter`, `preload()` / `ensureLanguage()` only resolve (`ensureLanguage(id)` gives `{ id }`, or
  null for an unknown id), and `LANGUAGES` entries carry only `id`, `exts`, `tsxExts` and the query versions.
- **`analysis` internals** that took live AST or tree-sitter objects (`chunk.walkInner`,
  `treesitter.buildImports`, `lib/edges`' `createEdgeIndex`) throw; `analysis.parseSource` still throws on a syntax
  error but returns a stub AST (`{ type: 'Program', sourceType, body: [] }`) instead of acorn's.
- **A failed `open({ path })`** (a profile that cannot be translated, an unreadable persisted profile) now closes the
  store okcode opened, so the open can be retried on the same path.
- **CLI**: the same commands and output; a standalone `okcode` binary is available that needs no Node. `OKCODE_VERBOSE`
  still routes okdb's log to stderr. The standalone binary words a JSON syntax error in an `edit-batch` file
  differently (same prefix and exit code), and reads `0b`/`0o` numeric flag values as invalid (the default applies).
