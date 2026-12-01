'use strict';
// The compact answers (the default text of the look-up commands and code_* tools) against golden files in
// test/fixtures/compact/: one fixture workspace, each answer through the CLI and through the tools.
// OKCODE_UPDATE_GOLDEN=1 rewrites the golden files (review the diff before committing it).
// The full form (--full / full: true) is okcode 1.x's text; the tests that assert it say so explicitly.

const { describe, it, before, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');
const OKDB = require('@kedem/okdb');
const { openWorkspace } = require('../lib/workspace');
const { openStore } = require('../lib/store');
const { localFs } = require('../lib/access');
const { createTools } = require('../lib/tools');
const { tmpRoot } = require('./fixtures/code-fixture');

const BIN = path.join(__dirname, '..', 'bin', 'okcode.js');
const CLI = process.env.OKCODE_CLI_BIN ? [process.env.OKCODE_CLI_BIN] : [process.execPath, BIN];
const GOLDEN = path.join(__dirname, 'fixtures', 'compact');
const UPDATE = process.env.OKCODE_UPDATE_GOLDEN === '1';

const FILES = {
    'lib/util.ts': 'export function helper(x: number) {\n  return x + 1;\n}\nexport class Repo {\n  save() { return 1; }\n}\n',
    'lib/store.ts': 'export class Store {\n  save() { return 2; }\n}\n',
    'app/main.ts':
        "import { helper } from '../lib/util';\nimport { Repo } from '../lib/util';\n" +
        'export function run() {\n  const r = new Repo();\n  r.save();\n  helper(1);\n  return helper(2);\n}\n' +
        'export function other(thing: any, box: any) {\n  thing.save();\n  box.save();\n  return run();\n}\n',
    'app/cb.ts': "import { helper } from '../lib/util';\nexport const callbacks = [helper];\n",
    'tests/main.test.ts': "import { run } from '../app/main';\nexport function testRun() { return run(); }\n",
    'hub.ts': 'export class Hub {\n  hit() {\n    return 1;\n  }\n}\nexport class Other {\n  hit() { return 2; }\n}\nexport class Third {\n  hit() { return 3; }\n}\nexport class Fourth {\n  hit() { return 4; }\n}\n',
    'php/funcs.php': '<?php\nfunction wp_thing($a) {\n  return $a;\n}\n',
    'php/use.php': "<?php\nrequire 'funcs.php';\nfunction use_it() {\n  wp_thing(1);\n  return wp_thing(2);\n}\nwp_thing(3);\n",
    'php/loose.php': '<?php\nfunction loose_user() {\n  return wp_thing(4);\n}\nclass Thing {\n  function go() {\n    wp_thing(5);\n    wp_thing(6);\n  }\n}\n',
    'py/mod.py': 'def pyf(a, b=2):\n    """Add things."""\n    return a + b\n\n\nclass K:\n    def m(self):\n        return pyf(1)\n',
    'py/use.py': 'from mod import pyf\n\n\ndef u():\n    return pyf(1) + pyf(2)\n',
    'README.md': '# Fixture\n\nCall `helper` to add one.\n',
    'docs/guide.md': '# Guide\n\nThe helper adds one; helper(1) is 2.\n',
    'lib/notes.ts': "// helper: see lib/util.ts\n/* helper is pure */\nexport const helperName = 'helper';\nexport function describe() {\n  return 'helper adds one to a number, which is all that the helper function in lib/util.ts does';\n}\n",
};
FILES['lib/many.ts'] = 'export function many() {\n  return 1;\n}\n';
FILES['app/users.ts'] = "import { many } from '../lib/many';\n" + Array.from({ length: 25 }, (_, i) => `export function u${String(i).padStart(2, '0')}() {\n  return many();\n}\n`).join('');
for (let i = 0; i < 110; i++) FILES[`tests/hub${String(i).padStart(3, '0')}.test.ts`] = `export function t${i}(x: any) {\n  return x.hit();\n}\n`;

// [golden name, 'cli' | 'tool', args]
const CASES = [
    ['callers-bound', 'cli', ['callers', 'lib/util.ts#helper']],
    ['callers-bound', 'tool', ['code_callers', { symbol: 'lib/util.ts#helper' }]],
    ['callers-depth', 'cli', ['callers', 'lib/util.ts#helper', '--depth', '3']],
    ['callers-mixed', 'cli', ['callers', 'lib/util.ts#Repo.save']],
    ['callers-mixed', 'tool', ['code_callers', { symbol: 'lib/util.ts#Repo.save' }]],
    ['callers-unique', 'cli', ['callers', 'wp_thing']],
    ['callers-python', 'cli', ['callers', 'py/mod.py#pyf']],
    ['callers-summarised', 'cli', ['callers', 'Hub.hit']],
    ['callers-names-page2', 'cli', ['callers', 'Hub.hit', '--names', '--offset', '100']],
    ['callers-names-page2', 'tool', ['code_callers', { symbol: 'Hub.hit', names: true, offset: 100 }]],
    ['impact-bound', 'cli', ['impact', 'lib/util.ts#helper']],
    ['impact-bound', 'tool', ['code_impact', { symbol: 'lib/util.ts#helper' }]],
    ['impact-mixed', 'cli', ['impact', 'lib/util.ts#Repo.save']],
    ['impact-unique', 'cli', ['impact', 'wp_thing']],
    ['impact-summarised', 'cli', ['impact', 'Hub.hit']],
    ['find', 'cli', ['find', 'save']],
    ['find', 'tool', ['code_find', { query: 'save' }]],
    ['find-paged', 'cli', ['find', 'hit', '--limit', '2']],
    ['find-paged', 'tool', ['code_find', { query: 'hit', limit: 2, offset: 2 }]],
    ['outline-py', 'cli', ['outline', 'py/mod.py']],
    ['outline-ts', 'tool', ['code_outline', { file: 'lib/util.ts' }]],
    ['outline-paged', 'cli', ['outline', 'hub.ts', '--limit', '3']],
    ['outline-md', 'cli', ['outline', 'README.md']],
    ['importers', 'cli', ['importers', 'lib/util.ts']],
    ['importers-none', 'cli', ['importers', 'hub.ts']],
    ['refs', 'cli', ['refs', 'helper']],
    ['refs', 'tool', ['code_find', { query: 'helper', uses: true }]],
    ['refs-mixed', 'cli', ['refs', 'wp_thing']],
    ['refs-paged', 'cli', ['refs', 'helper', '--limit', '4']],
    ['refs-paged', 'tool', ['code_find', { query: 'helper', uses: true, limit: 4, offset: 4 }]],
    ['grep', 'cli', ['grep', 'wp_thing']],
    ['grep', 'tool', ['code_grep', { pattern: 'helper', context: 1 }]],
];

describe('compact answers (golden files)', () => {
    let base;
    let root;
    let db;
    let ws;
    let tools;
    let store;
    before(async () => {
        ({ base, root } = tmpRoot('compact'));
        for (const [rel, text] of Object.entries(FILES)) {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        }
        const access = localFs(root);
        db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
        await db.open();
        const st = await openStore({ db, id: 'compact', access });
        ws = await openWorkspace({ id: 'compact', access, store: st });
        await ws.refresh();
        tools = createTools({ workspace: async () => ws, workspaces: () => [{ id: 'compact', root }] });
        store = path.join(base, 'cli');
        if (UPDATE) fs.mkdirSync(GOLDEN, { recursive: true });
    });
    after(async () => {
        await ws?.close();
        await db?.close();
        if (base) fs.rmSync(base, { recursive: true, force: true });
    });

    const cli = (args) => {
        const r = spawnSync(CLI[0], [...CLI.slice(1), ...args, '--root', root, '--store', store, '--id', 'compact'], { encoding: 'utf8', timeout: 60000, env: { ...process.env, OKCODE_VERBOSE: '' } });
        assert.equal(r.status, 0, `${args.join(' ')}: ${r.stderr}${r.stdout}`);
        return r.stdout;
    };
    const golden = (name, text) => {
        const f = path.join(GOLDEN, `${name}.txt`);
        if (UPDATE) fs.writeFileSync(f, text);
        assert.equal(text, fs.readFileSync(f, 'utf8'), `golden ${name}`);
    };

    for (const [name, surface, args] of CASES) {
        it(`${surface} ${name}`, async () => {
            if (surface === 'cli') golden(`${name}.cli`, cli(args));
            else golden(`${name}.tool`, `${await tools.render(args[0], args[1])}\n`);
        });
    }

    it('the full form stays the 1.x text; compact never prints the binding kind', async () => {
        const full = cli(['callers', 'lib/util.ts#helper', '--full']);
        assert.match(full, /caller\(s\) of lib\/util\.ts#helper within depth 1 — 1 direct, 2 call site\(s\)/);
        assert.match(full, /app\/main\.ts#run {2}app\/main\.ts:\d+ {2}\[import\] {2}×2/);
        assert.doesNotMatch(cli(['callers', 'lib/util.ts#helper']), /\[import\]|within depth/);
        assert.match(await tools.render('code_callers', { symbol: 'lib/util.ts#helper', full: true }), /1 caller\(s\) of lib\/util\.ts#helper within depth 1/);
        const fullTools = createTools({ workspace: async () => ws, workspaces: () => [{ id: 'compact', root }], verbosity: 'full' });
        assert.match(await fullTools.render('code_callers', { symbol: 'lib/util.ts#helper' }), /within depth 1 — 1 direct/);
        assert.doesNotMatch(await fullTools.render('code_callers', { symbol: 'lib/util.ts#helper', full: false }), /within depth/);
    });

    it('footers name the surface: --offset on the CLI, offset= in the tools; the legend is on every page', async () => {
        const p1 = cli(['callers', 'Hub.hit', '--names']);
        assert.match(p1, /^callers of hub\.ts#Hub\.hit: 110 site\(s\) — 110 \? \(rows 1-100\)\n/);
        assert.match(p1, /\n\[rows 1-100 of 110 \? sites; not shown: 10 \?; more: --names --offset 100\]\n$/);
        assert.equal(p1.split('\n').filter((l) => /^ {2}\d+ t\d+ \(x\.\)$/.test(l)).length, 100);
        const t = await tools.render('code_callers', { symbol: 'Hub.hit', names: true });
        assert.match(t, /\n\[rows 1-100 of 110 \? sites; not shown: 10 \?; more: names=true offset=100\]$/);
        assert.doesNotMatch(t, /--offset|--names/);
        const p2 = cli(['callers', 'Hub.hit', '--names', '--offset', '10']);
        assert.match(p2, /\n {2}\? = name only, not bound to this definition \(4 definitions share the name\); \(x\.\) = receiver\n/);
        assert.match(p2, /\(rows 11-110\)\n/);
        assert.match(cli(['callers', 'Hub.hit']), /^callers of hub\.ts#Hub\.hit: no bound call site\n\[not shown: 110 \? sites \(name only; 4 definitions share the name\); list them: --names\]\n$/);
        assert.match(await tools.render('code_callers', { symbol: 'Hub.hit' }), /list them: names=true\]/);
        assert.match(cli(['callers', 'Hub.hit', '--names', '--offset', '200']), /\n\[offset 200 is past the end; 110 rows in all\]\n$/);
    });

    it('a workspace that lists fewer name-only sites says so, with no further page', async () => {
        // a host's own workspace object (bridged) that ignores ambiguousLimit: 8 sites at most
        const own = { ...ws, callers: (q, o = {}) => ws.callers(q, { ...o, ambiguousLimit: undefined }) };
        const bridged = createTools({ workspace: async () => own, workspaces: () => [{ id: 'compact', root }] });
        const t = await bridged.render('code_callers', { symbol: 'Hub.hit', names: true });
        assert.match(t, /\(rows 1-8\)\n/);
        assert.match(t, /\n\[not shown: 102 \? sites; this workspace lists only the first 8, no further page\]$/);
    });

    it('impact of the changes answers compactly too (one list, tests, docs)', async () => {
        const diff = '--- a/lib/util.ts\n+++ b/lib/util.ts\n@@ -2 +2 @@\n-x\n+  return x + 1;\n';
        const own = { ...ws, impact: (o = {}) => ws.impact({ ...o, diff }) };
        const t = createTools({ workspace: async () => own, workspaces: () => [{ id: 'compact', root }] });
        golden('impact-changes.tool', `${await t.render('code_impact', {})}\n`);
        assert.match(await t.render('code_impact', { full: true }), /^changes since HEAD: 1 file\(s\), 1 symbol\(s\) changed/);
    });

    it('CLI grep speaks CLI: no tool names or tool arguments in its compact text', () => {
        const g = cli(['grep', 'hit', '--max', '3']);
        assert.match(g, /^grep "hit" in compact — /);
        assert.match(g, /; more: --(offset|page) \d+\]/);
        assert.match(g, /\[okcode read <file>:<from>-<to> for more around a line; okcode edit to change one\]\n$/);
        assert.doesNotMatch(g, /code_grep|code_read|code_edit|offset=|output:'|max_per_file|glob\/paths/);
        assert.match(cli(['grep', 'hit', '--max', '3', '--full']), /^code_grep "hit"/);
    });

    it('CLI glob, ask and the grep miss speak CLI', () => {
        const g = cli(['glob', 'tests/*', '--limit', '3']);
        assert.match(g, /\n\[rows 1-3 of \d+; more: --offset 3\]\n$/);
        assert.doesNotMatch(g, /offset=/);
        const miss = spawnSync(CLI[0], [...CLI.slice(1), 'grep', 'zzzNowhere', '--root', root, '--store', store, '--id', 'compact'], { encoding: 'utf8' });
        assert.equal(miss.status, 1, 'a miss still exits 1 (its line still starts with "(code_grep")');
        assert.match(miss.stdout, /^\(code_grep "zzzNowhere"\) — .* or okcode ask to search by meaning\.\n$/);
        const ask = spawnSync(CLI[0], [...CLI.slice(1), 'ask', 'how', 'numbers', '--root', root, '--store', store, '--id', 'compact'], { encoding: 'utf8' });
        assert.equal(ask.status, 1);
        assert.match(ask.stdout, /Use okcode find for names and doc prose, or okcode grep for exact text\./);
    });

    it('grep omissions are bracketed lines too, with rows in the header', async () => {
        const g = cli(['grep', 'hit', '--max', '3']);
        assert.match(g, /^grep "hit" in compact — \d+ matching lines in \d+ files \(.*\) \(rows 1-3\):\n/);
        assert.match(g, /\n\[rows 1-3 of \d+ matching lines; not shown: \d+ in \d+ file\(s\); more: --(offset|page) \d+\]\n/);
        const f = await tools.render('code_grep', { pattern: 'hit', output: 'files', max_files: 5 });
        assert.match(f, /\n\[rows 1-5 of \d+ files; not shown: \d+ matching line\(s\) in \d+ file\(s\); more: (offset|page)=\d+\]/);
        assert.match(cli(['impact', 'Hub.hit']), /tests \(\?\): .* … 90 more \(all: --names\)\n/);
    });

    it('every cut answer has its bracketed line and a header with its rows', async () => {
        const answers = [
            cli(['callers', 'Hub.hit', '--names']), cli(['callers', 'Hub.hit', '--names', '--offset', '100']), cli(['impact', 'Hub.hit', '--names', '--limit', '5']),
            cli(['find', 'hit', '--limit', '2']), cli(['find', 'hit', '--limit', '2', '--offset', '8']), cli(['outline', 'hub.ts', '--limit', '3']),
            cli(['refs', 'helper', '--limit', '4']), cli(['refs', 'helper', '--limit', '4', '--offset', '8']),
            await tools.render('code_callers', { symbol: 'Hub.hit', names: true, offset: 50 }), await tools.render('code_find', { query: 'hit', limit: 3 }),
            await tools.render('code_outline', { file: 'hub.ts', limit: 2, offset: 2 }), await tools.render('code_find', { query: 'helper', uses: true, limit: 3 }),
        ];
        for (const a of answers) {
            const lines = a.trimEnd().split('\n');
            const foot = lines.filter((l) => /^\[(rows|not shown)/.test(l));
            assert.equal(foot.length, 1, a);
            const m = /^\[rows (\d+)-(\d+) of/.exec(foot[0]);
            assert.ok(m, a);
            assert.ok(lines.some((l) => !l.startsWith(' ') && l.includes(`(rows ${m[1]}-${m[2]})`)), a);
            assert.doesNotMatch(a, /^… /m, 'no list tail in the old wording');
        }
        // impact: the list's line sits right under the list, before tests
        const imp = cli(['impact', 'Hub.hit', '--names', '--limit', '5']);
        assert.match(imp, /\(x\.\)\n\[rows 1-5 of 110 \? sites; not shown: 105 \?; more: --names --offset 5\]\ntests \(bound\)/);
    });

    it('an explicit --limit sets the CLI page size (at most 500); the tools keep 100', async () => {
        const all = cli(['callers', 'Hub.hit', '--names', '--limit', '120']);
        assert.equal(all.split('\n').filter((l) => /^ {2}\d+ t\d+ \(x\.\)$/.test(l)).length, 110);
        assert.doesNotMatch(all, /--offset/);
        const small = cli(['callers', 'Hub.hit', '--names', '--limit', '7']);
        assert.equal(small.split('\n').filter((l) => /^ {2}\d+ t\d+ \(x\.\)$/.test(l)).length, 7);
        assert.match(small, /--offset 7/);
    });

    it('a page size never lowers the walk: --offset 5 --limit 5 lists bound callers 6-10', () => {
        const rows = (t) => t.split('\n').filter((l) => /^ {2}\d+ u\d+$/.test(l)).map((l) => l.trim().split(' ')[1]);
        const p1 = cli(['callers', 'lib/many.ts#many', '--limit', '5']);
        assert.deepEqual(rows(p1), ['u00', 'u01', 'u02', 'u03', 'u04']);
        assert.match(p1, /^callers of lib\/many\.ts#many: 25 site\(s\) \(rows 1-5\)/);
        assert.match(p1, /\n\[rows 1-5 of 25 callers; not shown: 20 bound; more: --offset 5\]\n$/);
        const p2 = cli(['callers', 'lib/many.ts#many', '--offset', '5', '--limit', '5']);
        assert.deepEqual(rows(p2), ['u05', 'u06', 'u07', 'u08', 'u09']);
        assert.doesNotMatch(p2, /capped/);
    });

    it('a capped walk says so with + and names the call that lifts it', async () => {
        const t = await tools.render('code_callers', { symbol: 'lib/many.ts#many', limit: 10 });
        assert.match(t, /^callers of lib\/many\.ts#many: \d+\+ site\(s\)\n/);
        assert.match(t, /\n\[capped: the walk stopped at 10 callers; more: limit=20\]$/);
        const all = await tools.render('code_callers', { symbol: 'lib/many.ts#many', limit: 20 * 2 });
        assert.doesNotMatch(all, /capped/);
        const imp = await tools.render('code_impact', { symbol: 'lib/many.ts#many', limit: 10 });
        assert.match(imp, /10\+ bound caller\(s\)/);
        assert.match(imp, /\[capped: the walk stopped at 10 callers; more: limit=20\]/);
    });

    it('a size cut drops ? before ~ before bound, and the offset continues it', async () => {
        const small = createTools({ workspace: async () => ws, workspaces: () => [{ id: 'compact', root }], grepMaxChars: 2000 });
        const t = await small.render('code_impact', { symbol: 'Hub.hit', names: true });
        assert.ok(t.length <= 2000, `${t.length}`);
        const more = /\[rows 1-(\d+) of 110 \? sites; not shown: (\d+) \?; more: names=true offset=(\d+)\]/.exec(t);
        assert.ok(more, t);
        assert.equal(Number(more[1]) + Number(more[2]), 110);
        assert.equal(more[1], more[3]);
        const next = await small.render('code_impact', { symbol: 'Hub.hit', names: true, offset: Number(more[3]) });
        assert.match(next, new RegExp(`\\(rows ${Number(more[3]) + 1}-\\d+\\)`));
        assert.match(next, /\? = name only/);
    });

    it('the schemas offer full / names / offset and describe the compact answers', () => {
        const defs = Object.fromEntries(tools.schemas().map((d) => [d.name, d]));
        for (const t of ['code_find', 'code_callers', 'code_impact', 'code_grep', 'code_outline', 'code_ask']) assert.equal(defs[t].parameters.properties.full.type, 'boolean', t);
        for (const t of ['code_callers', 'code_impact']) {
            assert.equal(defs[t].parameters.properties.names.type, 'boolean', t);
            assert.equal(defs[t].parameters.properties.offset.type, 'number', t);
        }
        assert.doesNotMatch(defs.code_outline.description, /and the file's "at"/);
        assert.doesNotMatch(defs.code_callers.description, /listed apart as ambiguous/);
        assert.match(defs.code_callers.description, /one list of call sites/);
    });

    it('JSON is unchanged by the compact form', () => {
        const j = JSON.parse(cli(['callers', 'Hub.hit', '--json']));
        assert.deepEqual([j.ambiguous.sites, j.ambiguous.shown.length], [110, 8]);
    });
});
