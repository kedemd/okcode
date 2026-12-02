//! The help. Every command of main.rs COMMANDS has a line in USAGE and a topic here (tested below).

pub const USAGE: &str = "okcode — find, read and edit code by name\n\nusage: okcode <command> [args] [--root DIR] [--id NAME] [--store DIR] [--json]\n\nglobal flags\n  --root DIR               the workspace folder (local; default: cwd)\n  --store DIR              okcode's okdb store (default: <root>/.okcode — one workspace,\n                           created and kept up to date automatically). Point several\n                           workspaces at one shared store with --store + --id.\n  --id NAME                workspace id (default: \"default\" in <root>/.okcode;\n                           the root's basename in a shared --store)\n  --fts full|symbols      full (default) also full-text indexes file CONTENT; symbols\n                           indexes only name/doc/signature — smaller, no file-text eye in\n                           code_find/code_ask (grep/mentions are unaffected: they scan the\n                           files directly when the content index is absent)\n  --trigram auto|on|off    grep's trigram index: auto (default) builds it for stores of\n                           10,000+ indexed files or 100 MB+ of text; below that grep\n                           narrows with the word index (literals) or scans (regexes)\n  --embedder-config FILE   embedder profiles (JSON: { \"embedders\": {...}, \"active\": \"name\" })\n  --license FILE           install an okdb license into the store (the license file; its\n                           activation token may follow on a second line). Idempotent.\n                           OKDB_LICENSE_FILE=FILE does the same on every open.\n  --json                   machine output\n  --full                   the full text answers of okcode 1.x (binding kinds, docs, at=,\n                           scope prose); the default is compact\n\nlook up\n  structure [--dir sub/]           directories, sizes, largest symbols\n  find <query> [--kind K]          where a symbol or phrase is defined\n  refs <query>                     where it is used, ranked local/imported/textual\n  callers <symbol> [--depth N]     who calls it (resolved call graph; ambiguous listed apart)\n  callees <symbol>                 what it calls\n  supertypes <type> [--depth N]    what it extends / implements\n  subtypes <type> [--depth N]      who extends / implements it (a method: with overrides)\n  impact [--since REF] [--depth N] what a change touches: changed symbols, callers, tests\n  impact <symbol> [--depth N]      its callers by level and the tests among them, before a change\n  docs <symbol|file>               which docs mention it (code spans, links), by section\n  importers <file>                 who resolved-imports this file (reverse edges)\n  coverage [--dir D] [--lang L]    what was not indexed or parsed, and why\n  grep <pattern> [--glob G]        rg over the workspace: every matching line\n  glob <pattern>                   files whose paths match a glob\n  outline <file>                   one file in named pieces with line ranges\n  read <symbol|file#symbol|file|file:a-b>\n  read-at <file> <a> <b>           a line range (at= on stderr)\n  packages [name] [--refresh]      dependencies and their exported surface\n  ask <question> [--embedder NAME] names + file text + meaning (needs an embedder)\n\nedit (every write validates first and commits atomically)\n  edit <symbol|file:a-b> --file body.txt --at HASH\n  edit-batch --json batch.json     { \"at\": \"HASH\", \"edits\": [{ \"target\", \"body\" }] }\n  write <file> --file text.txt (--create | --at HASH)\n  check <file>                     syntax check on the target (needs exec)\n\nmanage\n  status                           files, symbols, full-text and embedder state\n  sync [--force] [--no-wait]       rescan now and stay until embeddings are done\n                                   (--force re-hashes everything)\n  reset --scope vectors|fts|all    re-embed / rebuild text search / drop and rescan\n  embedders                        embedder profiles\n  workspaces                       registered workspaces\n  remove-workspace <id>            drop a workspace's index\n  stats                            this workspace's counters\n\nokcode help <command> for one command.";

pub fn help(topic: &str) -> Option<&'static str> {
    Some(match topic {
        "structure" => "okcode structure [--dir sub/]\n  Directories by symbol count, total lines, and the largest top-level symbols.",
        "find" => "okcode find <query> [--kind function|class|method|const|…] [--limit N] [--offset N] [--full]\n  Definitions by name, doc prose and file content, ranked: `fn path(params)  file:a-b` (a file's rows share\n  its path; `(text)` is a hit in a file's text). A cut page says total/offset and how to continue. --full adds\n  docs, spans and [exported].",
        "callers" => "okcode callers <symbol|file#symbol> [--depth N] [--include-ambiguous] [--limit N] [--names] [--offset N] [--full]\n  The functions that call it, from the resolved call graph: bound through this file's definitions, imports\n  (one re-export hop), this./self. in the same class, a module or class receiver, or a local `x = new C()`.\n  --depth walks callers of callers (default 1, at most 5), following resolved calls only. Call sites bound only\n  by name are listed apart with how many definitions share it; --include-ambiguous also lists and follows them,\n  from the first hop on, as a group of their own. PHP calls bound because the workspace has one definition of\n  the name, and the places it is passed as a value (a callback), are groups of their own too, never counted.\n  --limit caps distinct callers (default 500; reported as capped / at least).\n  The answer is one list grouped by file: `~` marks a PHP call bound only by a unique name, `?` a call site\n  bound by name only (listed when few: at most 30, and when bound callers exist at most 3 definitions of the\n  name; else counted in one line). --names lists the name-only sites anyway; a long list is paged with\n  --offset N (the answer names it), 100 rows a page; an explicit --limit N also sets the page size (at most\n  500) and never lowers the walk below 500 callers or the page's end. --full prints okcode 1.x's text, unpaged.",
        "impact" => "okcode impact [--since REF] [--depth N] [--limit N]\nokcode impact <symbol|file#symbol|Class.member> [--depth N] [--limit N] [--names] [--offset N] [--full]\n  What a change touches: git diff against REF (default HEAD: the uncommitted changes) mapped to the\n  symbols its lines are in, their callers through the call graph (default depth 2), and the test files\n  among them — which tests to run. New untracked files are not in git diff: add them first.\n  With a symbol: that definition's callers by level (default depth 2, at most 5), the test files among them,\n  its overrides and the docs naming it. A name several definitions share lists them and exits 1 (pick one as\n  file#symbol). Call sites bound only by name are listed apart, labelled, and never counted as callers;\n  those of its callers are counted, not followed. PHP callers bound by a unique name and the places it is\n  passed as a value are listed apart too. The answer ends with its scope and what may be missing: only\n  resolved calls are walked (not through a function passed or stored as a value, nor dynamic calls).\n  The symbol form answers like callers (one list, `~` / `?` tags, --names, --offset); --full prints the\n  scope prose and okcode 1.x's layout.",
        "docs" => "okcode docs <symbol|file#symbol|file>\n  The documentation (markdown, rst, README, docs/) that names it: inline code spans resolved to the\n  definition (a name several definitions share is listed apart as ambiguous, never guessed) and relative\n  links to the file, each with its doc, line and section heading. impact lists these as docs to update.",
        "subtypes" => "okcode subtypes <type|Type.method|file#path> [--depth N] [--limit N]\n  The classes and interfaces that extend or implement it (TS/JS, Python, Java, C#, PHP; Go is structural\n  and has none), resolved like calls: this file's types, else imports followed to their definition.\n  --depth walks subtypes of subtypes (default 1, at most 5). A method (Base.save) walks its class and\n  names, per subtype, the member of the same name it defines (its override / implementation).",
        "supertypes" => "okcode supertypes <type|file#path> [--depth N] [--limit N]\n  What it extends or implements, resolved through this file's types and imports (--depth follows\n  supertypes of supertypes). Bases defined nowhere in the workspace (builtins, libraries) are listed apart.",
        "callees" => "okcode callees <symbol|file#symbol>\n  Every call made inside it, with where each resolves (or why it does not: ambiguous, external).",
        "refs" => "okcode refs <query> [--limit N] [--offset N] [--substring] [--full]\n  Every use of <query> as a whole identifier (--substring: inside longer names too), attributed to the symbol containing it, ranked and labelled against resolved imports:\n  local (defined in this file), imported (resolved from a file that defines it), or textual; [call] marks an actual call site.\n  Paged over the full ranked list — total is exact unless the raw scan itself hit its own (very high) cap.\n  Compact: per file its label once and per enclosing symbol its lines (`c` = a call); a use's text only for\n  textual hits in code, comment lines as `comments 12 40`, doc files and import-only files as `path label: lines`.\n  --full prints every use with its text.",
        "importers" => "okcode importers <file> [--limit N] [--offset N] [--full]\n  Files with a RESOLVED import into <file> (not a text scan — see refs): { file, line, kind, names }, following one re-export hop.\n  Importers in one directory share it; the kind is said when it is not a plain import (require, via X).",
        "grep" => "okcode grep <pattern> [--regex] [--case-sensitive | --smart-case] [--glob G[,G…]] [--path DIR[,…]]\n            [--context N] [--max N] [--max-per-file N] [--limit FILES]\n            [--output lines|files|matches] [--page N] [--offset N] [--full]\n  Every matching line as file:line: text, grouped by file (rg-style); --output files\n  counts per file (rg -c), --output matches lists distinct matched strings (rg -o | uniq -c). Literal and\n  case-insensitive by default; --glob takes rg globs (\"!x\" excludes), repeatable. --full: okcode 1.x's text\n  (each file heading's at=, tool-style footers).",
        "glob" => "okcode glob <pattern>[,<pattern>…] [--limit N] [--offset N]\n  Workspace files whose paths match (rg globs; \"!x\" excludes). Reads no file.",
        "outline" => "okcode outline <file> [--limit N] [--offset N] [--full]\n  The file in named pieces (symbols, regions or chunks) with line ranges, members under their class, and how\n  many files import it. --full adds docs, at= and who imports it.",
        "read" => "okcode read <symbol | parent.symbol | file#symbol | file | file:a-b>\n  Body on stdout; location and at= on stderr.",
        "read-at" => "okcode read-at <file> <a> <b> [--at HASH]\n  A line range; with --at, refused if the file moved.",
        "packages" => "okcode packages [name] [--refresh]\n  Declared dependencies, or one package's surface.",
        "ask" => "okcode ask <question> [--embedder NAME] [--limit N] [--full]\n  Fused lexical + semantic answer. Needs an embedder profile. --full adds each hit window's at=.",
        "edit" => "okcode edit <symbol | file:a-b> --file body.txt --at HASH\n  Replace one symbol or range. --at is the token from a read.",
        "edit-batch" => "okcode edit-batch --json batch.json   (or --batch batch.json)\n  batch.json: { \"at\": \"HASH\", \"edits\": [{ \"target\": \"...\", \"body\": \"...\" }] } — one file, non-overlapping targets.",
        "write" => "okcode write <file> --file text.txt (--create | --at HASH)\n  Create a new file, or replace an existing one whole.",
        "check" => "okcode check <file>\n  node --check on the target (needs the facade's exec capability).",
        "status" => "okcode status\n  Per workspace: files, symbols, full-text state; per embedder profile: done/pending/failed.",
        "sync" => "okcode sync [--force] [--no-wait]\n  Rescan changed files now and wait until the index — embeddings included — is\n  current, then exit (progress on stderr). --no-wait returns after the rescan;\n  unfinished embedding resumes on the next okcode run. --force re-hashes everything.",
        "reset" => "okcode reset --scope vectors|fts|all\n  vectors: re-embed · fts: rebuild text search · all: drop the index and rescan.",
        "embedders" => "okcode embedders\n  Embedder profiles known to the store (and --embedder-config).",
        "workspaces" => "okcode workspaces\n  Workspaces registered in the store.",
        "remove-workspace" => "okcode remove-workspace <id>\n  Drop a workspace's index (files are untouched).",
        "stats" => "okcode stats\n  Counters for this workspace.",
        "coverage" => "okcode coverage [--dir D] [--lang L] [--limit N] [--offset K]\n  What the index did not take, or took without symbols, and why: totals, per language,\n  then each file (failed and partial parses first) with its reason. Run it when find or\n  callers missed something.",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::COMMANDS;

    /// The commands USAGE lists: the first word of each two-space-indented line after the flags.
    fn listed() -> Vec<String> {
        let body = USAGE.split("look up\n").nth(1).unwrap();
        let mut v: Vec<String> = body
            .lines()
            .filter(|l| l.starts_with("  ") && !l.starts_with("   "))
            .filter_map(|l| l.split_whitespace().next().map(String::from))
            .collect();
        v.dedup();
        v
    }

    #[test]
    fn help_and_dispatch_list_the_same_commands() {
        let table: Vec<String> = COMMANDS.iter().map(|(n, _)| n.to_string()).collect();
        assert_eq!(listed(), table, "USAGE and COMMANDS, in order");
        for (i, n) in table.iter().enumerate() {
            assert!(!table[..i].contains(n), "{n} twice");
            let h = help(n).unwrap_or_else(|| panic!("no help topic for {n}"));
            assert!(h.starts_with(&format!("okcode {n}")), "{n}: {h}");
        }
    }

    #[test]
    fn help_topics_are_commands() {
        // every `"topic" => "okcode …` arm of help()
        for l in include_str!("help.rs").lines() {
            let Some((t, _)) = l.trim().strip_prefix('"').and_then(|r| r.split_once("\" => \"okcode ")) else { continue };
            assert!(COMMANDS.iter().any(|(n, _)| *n == t), "help topic {t} is no command");
        }
    }
}
