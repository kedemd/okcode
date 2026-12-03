# Changelog

## [Unreleased]

## [2.0.0] - 2026-12-03

Read [docs/UPGRADING.md](docs/UPGRADING.md) first: `close()` is now final, okcode runs its calls on its own threads, files
created outside okcode are seen without a sync, and the first call-graph query after the upgrade relinks everything.

**Changes**

- **Compact text answers by default** (breaking for anything that parses the text; `--json` and the library's return
  values are unchanged): `okcode callers / impact <symbol> / find / refs / importers / outline / grep / ask` and the
  `code_*` tools. callers and impact answer with one list of sites grouped by file (`~` = PHP unique name, `?` = name
  only, a legend for each tag that occurs, `×n` on every row, no binding kinds); name-only sites are listed while few,
  else counted in one line (`--names` / `names=true` lists them); long lists page with `--offset N` (`offset=N` in the
  tools), dropping `?` before `~` before bound rows. find prints `fn Class.method(params)  file:a-b` in rank order,
  outline `a-b signature` rows with members indented and an importer count, importers share directories, refs print
  per file its label and per enclosing symbol its lines (text only for textual hits in code); grep and ask drop `at=`.
  `--full`, `full: true` or `createTools({ verbosity: 'full' })` print okcode 1.x's text. The renderers of both
  surfaces live in `okcode-core` `render::`; `callers` / `impact(symbol)` take `ambiguousLimit` / `ambiguousOffset`;
  the tool schemas gain `full` (look-ups), `names` and `offset` (`code_callers`, `code_impact`), and their
  descriptions say what the compact answers hold. See UPGRADING.
  What a list (callers, impact, find, refs, importers, outline, glob, grep) leaves out is one bracketed line under it
  (`[rows 1-8 of 14 ? sites; not shown: 6 ?; more: --offset 8]`, `[not shown: 110 ? sites (name only; 4 definitions
  share the name); list them: --names]`, `[rows 5-9 of 9; end]`, `[capped: the walk stopped at 500 callers; more:
  --limit 1000]`, `[offset N is past the end; …]`), and a cut or continued list says its rows in the header
  (`(rows 101-110)`); inner lists end in `… N more (all: --json)` / `(all: --names)` / `, not listed`. A compact
  callers / impact page holds 100 rows; **`--limit N` on callers / impact now also sets that page size** (up to
  500), without lowering the walk below 500 callers or the page's end (`--json` / `--full` keep `--limit` as the
  walk's cap only); a capped walk prints `N+` and the call that lifts it, and `code_callers` / `code_impact` take
  `limit`. `impact` of the current changes is compact too. CLI `grep` and `glob` word their footers as flags.
  **One-line spans print as `a.js:1`**, not `a.js:1-1`. Error lines and exit codes are unchanged (the CLI's exit 1
  on a miss still keys on the `(code_grep …)` prefix); their hints name `okcode` commands on the CLI. Signature cleanup keeps a member constant's or property's kind
  and qualified name (`prop Author.name  name = …`) and was checked against ~707k signatures of Rust, Python, PHP,
  TS/JS, Go, Java, C#, C and C++ code (an opt-in differential test).
  Measured on an internal set of 44 django and WordPress questions (23 and 21; impact and refs are one question per
  corpus, outline two), CLI text, tokens = chars/4, with ADCode 0.2.4 run on the same questions: median
  per question 328 → 170 tokens on django (ADCode 0.2.4: 311) and 311 → 120 on WordPress (ADCode: 71); totals 13,806
  → 6,875 and 7,567 → 2,655. Per class, django / WordPress medians: callers 142 → 78 / 166 → 110 (ADCode 107 / 71),
  find 484 → 195 / 618 → 190 (345 / 219), outline 676 → 253 / 331 → 72 (188 / 74), refs 516 → 283 / 938 → 256
  (167 / 251), importers 232 → 201 / 25 → 21 (468 / 13), impact 832 → 383 / 458 → 167. `--full` reproduces the old
  text byte for byte on all 44; the JSON, and so the accuracy scores, are unchanged.
  Read as text, the callers / impact answers list every name-only site (up to 30) where the old text showed an 8-site
  sample: mean text precision with the `?` rows went 0.84 → 0.90 on django and stayed 1.00 on WordPress (recall
  0.93 → 1.00), but fell on two django questions (`Signer.signature` callers 0.89 → 0.53, its impact 0.57 → 0.53),
  whose extra rows are tagged `?` and never counted as callers; the bound rows alone are as precise as before
  (0.78 / 1.00). No general percentage is quoted until vscode is re-measured.

- **The standalone `okcode` binary uses jemalloc** (and so does the okdb addon it loads, through the binary's exported
  allocator): django fresh index 10.96 → 9.41 s CPU in the measurement of that change. The Node addon (library mode)
  keeps the system allocator: indexing through the library uses correspondingly more CPU (about 15% on that
  measurement) than the numbers quoted here, which are for the standalone binary.
- **Python and PHP tags and imports come from one direct walk of the parse tree** instead of two query cursors, and
  every other grammar's tags and imports queries run as one query with one cursor (compiled once per process). The
  results are identical: tests compare them with the query-cursor path over thousands of real files (6,435 Python,
  1,699 PHP, 13,473 files for the combined queries).
- **The flush writes a record's rows straight to MessagePack** (no intermediate JSON values); the stored bytes are
  identical (checked for every record of 13 corpora, and by a permanent test).
- **grep reads, decodes and counts its candidates in parallel** and hashes only files that match: a regex without a
  literal takes about half the wall time (django 152 → 65 ms) for roughly 45% more CPU (222 → 329 ms).
- **`find` on a big repository reads only the symbols that contain the query**, when okdb can filter a range read by
  text (the range `match` option; the C bridge lists `rangeMatch` in its `features`; okdb 3.4.2 and later):
  okdb tests each stored symbol's name, path and doc before decoding it and sends only the hits, and okcode still
  ranks exactly as before (same answers, checked over 225 outputs on vscode, django and WordPress). vscode warm
  `find TextModel`: 9.6G → 2.9G instructions, 2.8 → 1.2 s CPU, wall about halved; django `find QuerySet` 1.8G →
  0.8G; WordPress 0.80G → 0.46G. A query that occurs in nearly every symbol (`find e`) gains nothing, and a query with a non-ASCII
  character is still matched by okcode on every symbol (so okdb's and okcode's Unicode lowercasing can never disagree).
  With okdb 3.4.x (no `rangeMatch`) `find` reads every symbol as before; `OKCODE_RANGE_MATCH=0` does the same on a
  newer okdb.
- The CLI's **`find` starts its symbol scan as soon as the store is open** (django warm find 133 → 116 ms at the time
  of that change).
- The strict directory scan reads each directory once instead of twice.
- **TypeScript and TSX tags and imports come from one direct walk of the parse tree** instead of query cursors, with
  identical results: fresh-index instructions −15% on vscode, −29% on zod, −50% on swr. Safety nets: the walk is
  compared with the query cursor match by match over 23,700 real files and by seeded mutation tests, and
  `OKCODE_TS_WALK=cursor` reads TypeScript with the cursor again (`verify` runs both and reports a file where they
  differ, using the cursor's result). TypeScript files written by okcode 1.1 are re-read once on upgrade (their
  analyser version changed).
- **The warm command path on big repositories**: an open's freshness walk, its record load and the call-graph check
  run in parallel and read the stored rows in place, and `.gitignore` is compiled once per walk. vscode (quiet 8-core
  laptop, standalone binary, warm): callers 262 → 139 ms, read 222 → 119, outline 285 → 149, importers 298 → 158;
  django callers 85 → 62 ms. `find` gains less (vscode 523 → 463 ms): it still has to stream every symbol row.
- The open's walk starts from a directory listing taken as early as possible; a file another process creates while an
  open is under way is no longer dropped by that walk (it is checked on disk before anything is removed).
- At release (standalone binary, quiet 8-core laptop, three alternating rounds): django fresh index incl. the call
  graph 8.3–8.7 s CPU, 5.0–5.6 s wall, store 155 MB, the first `callers` after it 0.06 s; warm callers 0.060 s, read
  0.056 s, find 0.090 s. WordPress 7.0–7.1 s CPU, 4.0–4.3 s wall. vscode (21,320 files; full mode: content full-text,
  trigram index and 311k symbols) 59–60 s wall, 102–106 s CPU (light mode, `--fts symbols`: 87–89 s CPU, 53–54 s
  wall); peak memory 2.64 GB. vscode warm on a light store: callers 135 ms, read 117, outline 153, importers 151.
  Slower spots: `find` on a big repository (vscode 397 ms: it streams every symbol row), grep against ripgrep
  (vscode common term 0.10 vs 0.06 s, regex 0.21 vs 0.14 s; the budget, totals and paging are what okcode adds),
  and library mode, which runs without jemalloc and uses more CPU than these numbers. Accuracy on the internal
  question set: precision / recall 0.89 / 0.97 on django, 0.69 / 0.81 on WordPress, 0.86 / 0.95 on vscode (12 scored
  questions).
- Requires `@kedem/okdb` ^3.4.1 (was ^3.3.1): its builds park (`buildParks`), so the trigram index, the deferred
  full-text builds and `containsQuery` are on by default; its faster full-text builds and cross-process wake (no
  multicast needed) brought a fresh django index to ~8.5 s wall at the time of that change (5.0–5.6 s at release, with
the later CPU work). The licence tests skip on the published bundle (it trusts only
  the vendor key); two 3-profile tests skip on its free-tier pipeline limit.
- After each batch of writes okcode waits with `fts.catchUp` (okdb 3.4.1: the waiting half of `flush`, no compaction)
  and compacts the full-text live tiers once per 1000 files written and at the end of every sync / `flush()`. On an
  okdb without `catchUp` it flushes as before (detected on the first call).
- The call graph is stored packed (store format 4): one pack per file (`linkpack` `p:<id36>:<c>`, 16 rows per chunk)
  and reverse postings (`tf:` / `ts:` / `n:` -> `"<id36>:<row>,…"`) diffed on every replace, in one okdb type with no
  okdb index (was `links` + 3 indexes). django, at the time of that change: the call-graph build writes 2.8 s instead
  of 3.2 s, the store is 186 MB instead of 224 MB (155 MB at release); callers / importers of the hottest django and WordPress targets answer within ~10–50 ms of before
  (a postings read, then only the chunks holding the rows). A format-3 store (okcode 1.1.0) relinks, nothing else is rebuilt; okcode 1.x on a format-4
  store removes and rebuilds it, embeddings included (UPGRADING).
- callers: the three tiers read each target's rows once, and a wave of targets at once.
- **CLI `grep` on a local workspace skips the store, at any size**: with the default store (`<root>/.okcode`) it lists
  the tree and scans the text files with the same grep, without opening okdb, loading the file records or re-indexing
  (it used to do so only below 10,000 text files / 100 MB). There is no limit on the number of files (500,000 files
  scanned faster than the indexed path answered, at a fraction of its memory). Past min(8 GB, half the RAM) of text
  (2 GB when the RAM is unknown) a grep reads at disk speed once the tree no longer fits in memory, where the trigram
  index answers a rare term from a few files: there the indexed path answers, but only if the workspace's store
  already exists and has been indexed; otherwise the tree is scanned all the same (a grep never builds the store in
  front of its answer). `OKCODE_GREP_SCAN_MAX_BYTES` sets that size, higher or lower. A 2.3 GB tree scans in
  0.4-0.9 s warm and 1.2-1.5 s cold, as rg. Each file is read, decoded and counted once, in parallel; `at` is
  hashed only for the files the answer lists (`--json` and the library: every matching file, since `counts` carries
  each one's `at`; the text answers, which show no `at`: only the files on the page). vscode (20k files, 8-core laptop, load 3.5-5.5,
  medians of 11 alternating rounds; before = the indexed path with the trigram index): rare term 186 -> 100 ms,
  common term (1,772 files) 467 -> 104 ms, `import` (15,950 files) 909 -> 148 ms, a regex without a literal
  953 -> 211 ms, peak memory 243-575 MB -> 42-97 MB; rg 60 / 61 / 84 / 140 ms. django and WordPress (already
  store-less): 34-80 ms -> 28-44 ms (rg 23-37 ms). Same answers, caps, paging, totals and `at` as the indexed grep
  (differential tests; a file changed, created or deleted just before the grep is seen as it is on disk); the JSON
  says `indexed: false`, `via: 'direct'` and `candidates` = the files read. With `--license`, `--fts`, `--trigram`
  or `--embedder-config`, or a shared `--store`, the store path runs. `OKCODE_GREP_FAST=0` turns it off. The tree
  walk is parallel at every directory level (same row order as before).
- **grep matching**: a regex searches the whole text (never across a newline) and tests only the lines it points at
  (vscode `[a-z]{25,}` 1.4 -> 0.9 s CPU); `--output matches` tallies files in parallel; the indexed path hashes and decodes the texts it
  loads in parallel and keeps its text cache order in O(log n) instead of O(n) per file (vscode `import` with
  `OKCODE_GREP_FAST=0`: 840 -> 560 ms wall, about the same CPU).
- **grep's trigram index is built only where it pays** (`trigram: 'auto'`, the default): for remote stores, and for
  local ones from 10,000 indexed files (`trigramMinFiles`) or 100 MB of indexed text (`trigramMinBytes`); it is dropped
  when a store shrinks below 80% of both. Below that grep narrows literals with the word index (as fast as the trigram
  index at every size measured) and scans for regexes; the index would cost django (4.3k indexed files) 1.5 s of a
  fresh index and 18 MB. When this was decided a regex scan took ~0.21 s on django instead of ~0.06 s with the index,
  ~0.7 s at 3x django (12.8k files) and ~1.5 s at 6x; since the parallel scan a regex grep without the index takes
  ~0.06 s on django, so the index pays only on larger stores, where it is built. `trigram: true` / `false` (CLI `--trigram on|off`) force it; `status()`
  says `off` with the reason. The decision is made after each scan and recorded for other processes.
- grep narrows with okdb's trigram index over file content (`tri`) when okdb supports it and parks its builds
  (`capabilities().buildParks`). okcode 2.0 requires `@kedem/okdb` `^3.4.1`; a host that passes its own older okdb
  gets grep's previous word-index / scan path.
- Upgrade cost: an existing workspace builds `tri` ONCE, in the background, after the first open. The open does not
  wait; until the index is ready greps use the previous paths and answer the same. Every indexable file is read once
  (over the facade: a remote workspace transfers its text once). Measured (with the earlier spool-based builder) from
  open to ready, local disk, on an 8-core machine with a load average of 4–9, partly from other work: 1.0 s for 1,501
  files, 1.6 s for django (4,282 files
  read), 10 s for vscode (19,940 files), 18 s for 400 MB in 13,870 files. Peak memory of that process: 165 MB,
  276 MB, 857 MB (vscode) and 637 MB (400 MB of text; 263 MB for an open without a build). The host's event loop was
  held for up to 0.2 s (django) and 0.9 s (vscode, 400 MB) by single okdb steps of the build. The store grew by
  15 MB (django), 106 MB (vscode) and 144 MB (400 MB of text).
- A build needs a process that stays: a short CLI command never starts one; `okcode sync` waits for it.
- A fresh store over the native `localFs` builds its full-text indexes (symbols, word and `tri`) after the initial
  scan, in one bulk build, instead of updating them file by file during it (the symbol index too since a later
  commit: django fdatasyncs 840 -> 438); a missing word index over existing rows is built the
  same way in the background instead of at the open. `sync()` / `flush()` wait for the build (read-your-writes); a
  CLI command on a fresh store waits for it before it answers. Meanwhile grep scans, `find` / `ask` mark `contentEyeSkipped` with
  `contentIndex: 'building'`, and `status()` says `building`. Remote facades keep the live path. django, fresh
  `okcode sync` at the time of that change (load 10–15 on 8 cores): 28.8 → 21.6 s CPU, 52.7 → 27.5 s wall;
  fdatasyncs 1858 → 856; bytes written 1.57 → 0.60 GB.
- An interrupted full-text build (an entry neither READY nor being built, e.g. after `kill -9`) is rebuilt at once at
  the next open, like an absent one: a CLI command waits for it before it answers, and `status()` says `building`
  (with `reason` when nothing builds it yet; trigram's former `pending` is `building` with that reason).
- The store records its fts mode, so a `status` that does not open the store reports it right while a content index is
  missing.
- CLI command latency on django at the time of that change (CPU per command; wall depends on load): `read file#sym`
  0.37 -> 0.16 s (it loads
  the symbols of the files that can define the name, through the store's name index, instead of all of them),
  callers 0.21 -> 0.17 s, refs 0.26 -> 0.21 s, outline 0.22 -> 0.18 s. The open's walk counts as a freshness check
  (a lookup within `freshnessWindowMs` of it does not stat the tree again; grep and glob still check every call), and
  a reopen with an unchanged registry record writes nothing. `OKCODE_TRACE_OPEN=1` prints where an open's time goes.
- grep (CLI, django, at the time of that change; load ~11, so wall is inflated): 0.28-0.35 -> 0.17-0.27 s (0.03–0.07 s
  at release on a quiet machine, with the store-less grep and the parallel scan). A CLI command's own open walk is its
  freshness check (it began after the command did), and the trigram tree is asked alone first: the word index joins
  only for an answer of more than `trigramAndMin` (64) files, as on the path without containsQuery (a word leaf made
  okdb load the word index, ~25 ms per process, on every grep). ripgrep: 0.04-0.09 s; the rest is the per-process
  open (okdb load/open/close, the row load, the walk).
- The call graph at index time. `okcode sync` brings the call graph up to date too (while the content indexes are
  built), so the first `callers` after it resolves nothing: django 0.2 s instead of 7.9 s at the time (0.06 s at
  release). A long-lived process
  builds a never-built call graph in the background after its first scan (`callGraphAtScan`, default true; the CLI
  turns it off); a call-graph question arriving meanwhile waits for it and does the rest, `close()` stops it at its
  next chunk. Once built, later changes are relinked in the background (as after a question). `sync({ callGraph:
  true })` (and `oc.sync(id, { callGraph: true })`) does the same in the foreground. django `okcode sync` incl. the
  call graph, at the time of that change: 24.5–27.4 s CPU, 25–37 s wall depending on load (was 30.0 + 6.9 s CPU over
  two commands; 8.3–8.7 s CPU and 5.0–5.6 s wall at release).
- `status()`: `workspaces[].fts.trigram` = `{ kind, status, reason? }` (`ready` | `building` (also an interrupted
  build, with a `reason`: the next open rebuilds it) | `error` | `absent` | `unsupported`). grep's `via: 'trigram'` now means the trigram index took part in the answer.
- Downgrade: an okcode without trigram support opens the store as before. Its okdb does not know `tri` as a trigram
  index; what it changes makes `tri` stale, and the newer okcode rebuilds it on return. With this okcode on an older
  okdb `tri` is dropped (that okdb would keep it up as a second word index), and rebuilt on return.
- New, renamed and deleted files are seen without a sync. Before a lookup (find, ask, callers, impact, …; not edits)
  okcode runs one coalesced check of the workspace's directories, unless one began within `freshnessWindowMs` (default
  2000); grep and glob check every time, and a grep then uses that check instead of its own stats (one round trip). A
  grep with `paths` or an anchored glob checks only its scope. Needs a facade with the new optional `statTree` /
  `listDirs` (localFs and the bash shell facade have them; a facade without them works as before). Opt out with
  `trackNewFiles: false`. Limits (clock granularity, network filesystems): docs/DESIGN.md.
- `close()` is final, for a workspace and for okcode (`ws.close()`, `oc.close()`): calls in flight finish first, later
  calls reject with `OKCODE_CLOSED`, and once it resolves nothing of it runs any more (no pending store write, no
  flusher). A workspace object kept after `oc.reset(id, { scope: 'all' })`, `oc.removeWorkspace(id)` or a re-add of the
  same id is closed.
  A second close waits for the first.
- okcode's calls that may wait on JavaScript (workspace calls, store calls, opens, shell/fn facades, tool renders) run
  on okcode's own threads instead of libuv's pool, so a JS facade whose own work needs the pool (fs, a spawn) can no
  longer hang them. At most `OKCODE_MAX_THREADS` (default 256; a soft cap: calls blocked on each other get one more,
  with a warning) are live; idle ones above a small warm floor exit after `OKCODE_THREAD_IDLE_MS` (default 5000).
  `nativeThreads()` reports them.
- `okcode impact <symbol|file#symbol> [--depth N]`, `ws.impact(symbol, { depth, limit })` and `code_impact { symbol }`:
  the callers of one definition by level, the test files among them, its overrides and the docs naming it. A shared
  name lists its candidates (the CLI exits 1); call sites bound only by name are listed apart, and those of its callers
  counted (`nameOnly.deeper`); PHP callers bound by a unique name (`uniqueName`) and the places it is passed as a value
  (`valueReferences`) are listed apart too, never counted. `complete` / `reasons` / `scope` say what may be missing
  (name-only sites, depth, limit, base members it overrides, unparsed files, value references), and the text always
  ends with it. The change form is unchanged.
- The call graph follows files that appear, go or change what they define: a file's importers, the files calling
  into it, the docs naming it and one re-export hop are relinked, and so are the files whose imports could resolve to a
  file that appears or goes, by the paths the resolver probed (JS/TS, Python, PHP, C/C++, Go, Rust, Java, C#; project
  configs such as `tsconfig.json`, `go.mod` and `composer.json` only when what the resolver reads of them changed).
  Before, only the changed file itself was relinked. Once a process has answered a call-graph question, a refresh, an
  edit or a freshness check relinks in the background, in steps; a question finishes whatever is still outstanding
  first. One process relinks at a time: another that needs it waits up to 10 s, then fails with `OKCODE_BUSY` (naming
  the holder; retryable). The link rows are resolved anew once after the upgrade (resolver version `r14`).
- PHP calls across files: PHP has no imports, so a call to another file's function is bound as `unique-name` when the
  workspace has exactly one definition of the name (`unique-name-guarded` when that one is conditional). `callers`,
  `impact`, `callees`, `subtypes` and `supertypes` keep these in their own group (`uniqueName`), never counted with the
  resolved ones. Methods are looked up through the class, its traits and parents (`$this->`, `self::`, `static::`
  (late-bound), `parent::`, `C::`); `includeAmbiguous` now lists and follows name-only callers from the first hop, as
  their own group (`nameOnly`).
- PHP includes are anchored at the including file; PHP receivers bound by `$x = new C()` in the same block; functions
  passed as values (Python, JS/TS, PHP) are answered by `callers` as `valueReferences`, never counted or followed.
- Callers / impact lists in the model-facing tools are capped (100 lines a list, 24,000 characters an answer), the rest
  counted.
- One CLI. npm's `okcode` now starts the native binary in the package instead of a second implementation in JS, so it
  has `callers`, `callees`, `subtypes`, `supertypes`, `impact`, `docs` and `refs --substring`, which only the binary had,
  and `okcode --help` lists them. Output and exit codes are otherwise those of the JS CLI; error texts that came from
  Node (a missing file, a JSON syntax error in a config) are worded by the binary. `OKCODE_CLI_BINARY` chooses the binary.

**Fixes**

- A malformed or truncated PHP file no longer aborts indexing. One such file (for example a class cut off in the middle
  of a method) made every indexing command on its tree fail, every time. More generally, a file whose analysis fails
  is now recorded as not parsed (shown by `coverage`, with no symbols) and indexing goes on with the other files; and a
  very deeply nested JavaScript or TypeScript file (generated code, a long `else if` chain, thousands of open
  brackets) is parsed without overflowing the stack, which used to end the whole process.
- A broken okjs component (`.ok.js`, `.ok.mjs`, `.ok.html`; for example one cut off inside an import's path) no
  longer makes indexing hang forever. The component analyser now stops after 10 seconds on one file (real components
  take well under a second); that file is recorded as not parsed, with the reason, and indexing goes on.
- A file of thousands of nested definitions (generated or broken code: nested classes, functions in functions) no
  longer takes gigabytes of memory or minutes to index: each symbol's path named every enclosing symbol, and finding
  those was slow on a very deep tree. Past 64 levels of nesting (real code stays under 10) the deeper symbols are
  listed under the symbol at the 64th level; a 512 KiB file of nested classes now indexes in about a second.
- refs and importers listed the files of a freshly indexed workspace in the order the filesystem lists a directory
  (ext4: hash order), and in path order once the index came back from the store: the same question answered two ways.
  A fresh walk now installs the files in path order too.
- An empty `code_ask` / `okcode ask` answer while the vectors (or the file-text index) are still being built said only
  "nothing matched": it now says what is still being indexed, as a non-empty answer does.
- A content index built over an existing store of more than about a thousand files (`tri` after an upgrade, the
  full-text index on `fts: 'symbols'` → `'full'`) never finished: okdb discards a build when a text is still being
  read, and okcode dropped the texts it had already read with it, so it read everything again, over and over (1,501
  files: 200,214 reads; now 1,501) — with an okdb whose builds park (okcode 2.0 requires `^3.4.1`); a host that
  passes its own older okdb re-reads on `fts: 'symbols'` → `'full'` as okcode 1.1.0 did (correct, slow).
- With an okdb whose builds park, a build cut short (killed process, downgrade, closed store) is redone by the next
  open; okdb owns retries after a failure.
- Content read for the full-text and trigram indexes is checked against the file's recorded hash. A file the facade
  cannot read, or whose bytes changed since it was recorded, was indexed as empty (or with its old text); it is now
  indexed as unknown and stays a candidate of every grep until it is indexed anew. A failing facade read is retried
  after a growing pause (50 ms to 5 s), not at once.
- Concurrent first opens of a new store succeed, and a first open no longer waits okdb's 250 ms for each env that does
  not exist yet.
- Hangs with a JS facade (one wrapping localFs, or a slow async one): 4 concurrent workspace calls (1 with
  `UV_THREADPOOL_SIZE=1`) could hang forever; concurrent writes and queries with content full-text or an embedder
  could hang the JS thread; `db.close()` right after `ws.close()` could block on a save still in flight; `ask` with an
  async embedder slower than one turn failed with `EMBED_PENDING`. All fixed (okcode retries `EMBED_PENDING` /
  `FIELD_RESOLVER_PENDING` for up to 120 s).
- A call-graph relink killed half way no longer leaves files that claim to be current: what a sync is about to resolve
  is written down first and resolved again by the next one. One process relinks at a time.
- The binary no longer panics when its reader goes away, the disk is full or an argument is not UTF-8, and an empty
  `OKDB_NATIVE_BINARY` counts as unset.
- A source checkout without its native parts says how to build (`npm run build:native`) or install them.

**Known limits**

- Awaiting a workspace's `close()` (or `oc.removeWorkspace(id)`, `oc.reset(id)`, `oc.close()`) from inside that
  workspace's own access-facade method rejects with `OKCODE_CLOSE_IN_CALLBACK`; from an embedder callback it hangs.
- `close()` / `reset()` wait for calls in flight, so they may wait up to 120 s behind an `ask` whose embedder is slow.
  A call-graph question waiting for another process's relink gives up after 10 s (`OKCODE_BUSY`), and a close ends
  that wait, and a relink of its own, at once.
- Go, Rust, Java, C#, C and C++ files nested tens of thousands of levels deep (generated code) can take tens of
  seconds to index.

## [1.1.0] - 2026-11-27

**Fixes**

- Embeddings could stall forever with no error (often seen as `ask` never finishing). When the indexer asked for
  a batch of file contents and only part of it had been read, the finished reads were handed out and dropped on
  every retry, so the batch never completed. A batch's reads are now handed out only once all of them are in.
- `refs`, mentions (the "the text appears in N places" hint) and grep no longer miss files on a large repository.
  They read every candidate file, then scanned only what was still in the 24 MB text cache, so on a repo with more
  source than that most files were silently skipped (django: `refs models` missed 88 Python files). They now verify
  and scan the files in cache-sized batches: every file is seen, and the batch is the most text held at once.

**Changes**

- The store is about half the size on large repositories (vscode 3.07 → ~1.7 GB, django 291 → ~200 MB), and the
  call-graph build writes less. Symbol and link rows carry a short integer per file instead of its path, in the
  `file` field, the row keys and link targets. Ids come from a store-wide counter that each process reserves in
  blocks under a version check, so concurrent processes never share one; a removed file's id is never reused. Paths
  are translated inside the store: okcode's API and output still speak paths. Existing stores re-index once.
- `refs` memory follows the page, not the number of hits: it streams the files keeping one compact record per hit,
  labels the hit files a chunk at a time (definitions from the symbol name index, never by loading all symbols),
  and builds text, owner and labels only for the page. Totals stay exact.
- `refs` labels read only each hit file's import rows (by a key range the link table records), not every call row:
  on vscode `refs dispose` (21.8k hits) went from 6.6 to 3.6 s. The link table rebuilds once. Freed memory is
  handed back to the OS after each labelling chunk, so `refs` memory no longer grows with the number of hits
  (vscode: `registerSingleton` +7 MB, `URI` at 50k hits +26 MB, `dispose` +39 MB over the open).
- `okcode sync` prints its `# name: done/total embedded` progress again while it waits (it printed only at the end).
- `refs` matches whole identifiers by default (`URI` no longer matches `toURI` or `URITemplate`); `--substring` /
  `{ substring: true }` restores matching inside longer names. Hit counts drop for names that are part of others.
- `mentions` no longer loads every symbol.
- `okcode sync` no longer exits with embeddings unfinished and no message. It waited on one okdb flush (30 s
  default) and discarded its timeout. It now waits as long as the indexer advances, measured by okdb's own
  cursor/head, and only stops after 5 minutes without progress — printing where it stopped and okdb's reason
  (e.g. an embedder that is not running). New `store.settleAll({ eachMs, stallMs })` does the same for hosts;
  it rejects with `OKCODE_EMBEDDING_STALLED` and `details` { profile, cursor, head, waiting }.
- Every query opens faster and lighter on large repositories: a file row now holds only what every file needs (hash,
  size, mtime, language, flags). Imports/exports and raw call sites moved to their own tables, read per file where
  resolution or `refs` needs them, so an open reads about 4.5 MB instead of 130 MB on vscode (django: 0.25 → 0.08 s
  per query). Existing stores re-index once.
- `find` ranks, among top hits tied on score, the definition more files import first (a vendored or copied twin
  no longer outranks the original). The counts come from the link table's import rows, when it exists.
- `find` no longer loads every symbol: its substring match streams the stored symbols and decodes only the hits.
- The call-graph build caches resolved imports across chunks and skips the stale-row lookup on a first build.
  `OKCODE_TRACE_SYNC=1` prints where a build spends its time.
- New `coverage` verb (`ws.coverage({ dir, lang, limit, offset })`, `okcode coverage [--dir D] [--lang L]`): what the
  index did not parse and why — totals, per language, then each file as failed / partial (syntax errors at given
  lines) / searchable-only / opaque / skipped, with a concrete reason. code_map shows a one-line summary. Tree-sitter
  records now keep their syntax-error lines (query versions bumped: tree-sitter files re-parse once).
- Docs link to code: markdown/MDX/RST/README/docs files are read for inline code spans naming a symbol
  (`` `registerSingleton` ``, `` `Foo.bar()` ``, `` `src/a.ts#name` ``) and relative links to files (`#anchors`
  stripped), resolved through the symbol index into the call-graph table as `mentions` rows (a name several
  definitions share stays ambiguous, never guessed; a link to a missing file is `broken` until it appears). New
  `docs(query)` / `okcode docs <symbol|file>` / `code_callers direction: "docs"` list the docs naming a symbol or
  file by section and line; `impact` / `code_impact` add the docs to update. Fixed: prefix lookups on the link
  table (`rel#…`) matched nothing, so callers of a file whose symbols moved were re-resolved only via its importers.
- Type relationships: `subtypes <type>` (who extends / implements it, `--depth` up to 5) and `supertypes <type>`
  (what it extends; bases defined nowhere listed apart) for TS/JS, Python, Java, C# and PHP. Stored as `extends`
  rows of the caller index and resolved like calls (this file's types, else imports followed to the definition). A
  method query (`subtypes Base.save`) names each subtype's override, and `callers` of a method lists them too. Also
  `code_callers` direction `subtypes` / `supertypes`. Re-indexes TS, Python, Java, C#, PHP and JS files once.
- Opening an indexed workspace costs a fraction of the memory it did. The in-memory index no longer holds JSON trees:
  symbols are compact typed records shared between copies, and imports, exports, references and the other analyser
  fields are kept as compact JSON text, parsed only by the verbs that read them. The store is read in pages of 256
  rows, each converted as it arrives (no whole-table reads, no copies), and the freed memory is returned to the OS.
  Nothing changes in okcode's API or output.
- `okcode status` reads the store's counters without opening a workspace that is already registered (no index load,
  no tree walk): it costs the same on any repository. A first run still opens, and so indexes, the workspace.
- `refs` ranks compact tuples and builds JSON only for the page it returns; per-file facts (defines it, imports it,
  call sites) are computed once per file instead of once per hit. `structure`, `files` and `find` no longer copy
  records or allocate a lowercased copy of every symbol name.
- The store's replies are decoded in place, straight into the in-memory records (no intermediate JSON values), and
  symbols are loaded only when a verb first needs them: `grep` and `glob` never decode them.
- grep, `refs` and mentions narrow their candidates on the local facade natively (a parallel, streaming byte search
  that is always a superset) before any file is read into okcode, also when there is no content index.
- The local tree walk runs its top-level directories in parallel and stats each file through its directory entry.
- The edge index behind `refs`/`importers` re-resolves only the files that changed when that is provably the same
  answer as a full rebuild (same files, no config or Rust source changed, no changed file's symbols moved).
- A branch switch that removes many files drops them in one pass instead of one shift per file.
- The store's resolver stash is bounded at 32 MB (was 96 MB).
- `scripts/bench/memory.sh`: an opt-in check of peak heap per command on a pinned django checkout.

## [1.0.5] - 2026-11-26

**Changes**

- Requires `@kedem/okdb` ^3.3.0: store compaction now runs online, in place, instead of copying and swapping files.
  Nothing changes in okcode's API.

## [1.0.4] - 2026-11-18

**Changes**

- Requires `@kedem/okdb` ^3.2.0. Its vector search runs okdb's new index (an HNSW graph stored next to the vectors, read in
  place): far less memory with the index loaded, new vectors searchable at once in every process, recall at least as good.
  The first start of each workspace store builds the index once in the background (searches answer meanwhile, slower), and
  full-text search sees a new write at once. Nothing changes in okcode's API.

## [1.0.3] - 2026-10-27

**Fixes**

- A process that opened okcode's store and indexed a workspace no longer dies with SIGSEGV at exit after `close()`.
  okcode freed the callback context it had handed to okdb while okdb could still release callbacks through it (okdb
  drops them in thread-locals at process exit); okdb now owns that context and frees it through the bridge's `drop`.

**Changes**

- `ws.ask()` says when its semantic eye is still building: until the profile's indexer has embedded every file it was
  handed, the result carries `vectorsBuilding: { done, pending }`, and `code_ask` adds a line saying the answer leans
  on names and text. Vectors are embedded in the background after a workspace is indexed, so an `ask()` right after
  `addWorkspace` used to return a lexical answer that looked the same as a semantic one.

## [1.0.2] - 2026-10-19

**Changes**

- Requires `@kedem/okdb` ^3.0.1, which fixes the FTS registration that a removed environment left behind. okcode's
  workaround for it in 1.0.1 (dropping the stale index when a recreated environment's `fts.ensure` was refused) is
  removed; `oc.reset(id, { scope: 'all' })` keeps full-text search on through okdb itself.

## [1.0.1] - 2026-10-19

**Fixes**

- `analysis.registerExtension` / `registerExtractor` drive workspace indexing again, as in 0.2: a textual path a host
  extension or extractor claims is indexed (found, outlined, re-analysed on a version change) through it. 1.0.0 used
  them only in `analysis.extract()`.
- `oc.reset(id, { scope: 'all' })` no longer leaves full-text search off for the rest of the process (okdb 3.0.0
  kept the removed environment's FTS registration; okcode now clears it when it recreates the environment).

**Changes**

- The package's JavaScript moved from `src/` to `lib/` (`main` is `lib/okcode.js`). `require('@kedem/okcode')` is
  unchanged; deep requires change path (`@kedem/okcode/src/tools` is now `@kedem/okcode/lib/tools`).
- The bash/PowerShell access scripts are no longer shipped as files: they were already compiled into the native addon.
- New [docs/NATIVE.md](docs/NATIVE.md): the addon, the standalone binary, and how okcode reaches okdb through its C
  bridge. The README documents every export and CLI command; the docs are corrected for 1.0's behaviour.
- Repository: the Cargo workspace is at the root with the crates in `crates/`; the JS-era leftovers (vendored `.wasm`
  grammars, the grammar vendoring script, the JS benchmark, the recorded test corpus) are gone.

## [1.0.0] - 2026-10-18

okcode 1.0 is a native implementation of okcode 0.2: the same JavaScript API (`require('@kedem/okcode')`, `open`,
`access`, `analysis`, the tools), the same CLI, the same store layout — rewritten in Rust, with the JavaScript in `src/`
reduced to thin wrappers over the native addon.

**Breaking**

- Requires `@kedem/okdb` **^3** (was ^2). A host that passes `db` must pass a v3 instance; okcode uses that very
  instance through okdb's C bridge (it never opens a second one). A v2 `db` is refused with `OKCODE_OKDB_V3_REQUIRED`.
  Hosts on okdb v2 stay on okcode 0.2. See [docs/UPGRADING.md](docs/UPGRADING.md).
- A native addon is required: bundled in the package for linux-x64 (glibc 2.28+); other platforms fail with `OKCODE_UNSUPPORTED_PLATFORM`.
- Dropped dependencies: `acorn`, `web-tree-sitter` (and the vendored `.wasm` grammars in the package).

**Changed**

- JavaScript is parsed and validated with oxc instead of acorn / `node --check`: syntax-error messages are worded
  differently (the edit gate's rule — refuse only a *new* diagnostic — is unchanged).
- tree-sitter grammars are compiled in: no optional runtime, no "runtime unavailable" degradation.
- A standalone `okcode` binary (no Node) does what `bin/okcode.js` does, with the same output.
- `analysis` helpers that took live JavaScript AST or tree-sitter objects are not available
  (`chunk.walkInner`, `treesitter.buildImports`); `analysis.parseSource` still throws on a syntax error
  but returns a stub AST (`{ type: 'Program', sourceType, body: [] }`).
- A failed `open({ path })` closes the store it opened, so it can be retried. The full list of differences:
  [docs/UPGRADING.md §3](docs/UPGRADING.md#3-things-that-differ).

**Performance** (a 578-file TypeScript application; okcode 1.0 on okdb 3.0.0 vs okcode 0.2 on okdb 2.6.4; median of 5,
linux-x64, a shared machine at load 6–8 — CPU time and peak RSS are the fair figures)

| | okcode 0.2 | okcode 1.0 |
|---|---|---|
| cold index, full-text content: CPU / wall / peak RSS | 7.98 s / 7.44 s / 466 MB | 5.47 s / 3.96 s / 309 MB |
| cold index, symbols only: CPU / wall / peak RSS | 4.54 s / 4.30 s / 349 MB | 4.07 s / 2.48 s / 284 MB |
| warm reopen: CPU / wall / peak RSS | 0.56 s / 0.43 s / 153 MB | 0.34 s / 0.36 s / 182 MB |
| idle (open, nothing to do): CPU per minute | 51–138 ms | 32 ms |

Sizes (linux-x64, stripped): the addon 24.1 MB (5.2 MB gzipped), the standalone CLI 23.3 MB (4.9 MB gzipped); okdb's own
native package is shared with the host.

## [0.2.0]

The JavaScript implementation (last release on okdb v2).
