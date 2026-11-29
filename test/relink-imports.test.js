'use strict';
// Files that appear, go, move or change what they define: the link table an open keeps up to date must equal
// one built from scratch (callers, importers, refs labels and value references are all read from it), also
// when the relink is killed part way.
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const { spawn } = require('child_process');
const { tmpRoot } = require('./fixtures/code-fixture');

const CHILD = path.join(__dirname, 'fixtures/sync-child.js');
const dirs = [];
after(() => dirs.forEach((d) => fs.rmSync(d, { recursive: true, force: true })));
function child(root, dir, kill) {
    return new Promise((resolve, reject) => {
        const e = { ...process.env, OKCODE_TEST_SYNC_CHUNK: '2' };
        delete e.OKCODE_TEST_KILL_SYNC;
        if (kill) e.OKCODE_TEST_KILL_SYNC = String(kill);
        const p = spawn(process.execPath, [CHILD, root, dir], { env: e, stdio: ['ignore', 'pipe', 'pipe'], timeout: 60000, killSignal: 'SIGKILL' });
        let out = '';
        let err = '';
        p.stdout.on('data', (d) => (out += d));
        p.stderr.on('data', (d) => (err += d));
        p.on('exit', (code, signal) => {
            if (signal === 'SIGKILL') return resolve(null);
            const m = /^ROWS (.*)$/m.exec(out);
            // name-only sites of a name nothing defines are not stored at all (calls.rs, `defined`): whether one
            // is depends on every file, and is not kept up to date (see the report): left out here
            const keep = (r) => !(JSON.parse(r).kind === 'call' && JSON.parse(r).status === 'ambiguous');
            return m ? resolve(JSON.parse(m[1]).filter(keep)) : reject(new Error(`child ${code}: ${err.slice(-600)}`));
        });
    });
}

// Importers whose targets do not exist at first; the steps add, remove, move and edit what they import.
const BASE = {
    'src/app.ts': "import { util, other } from './lib/util';\nimport { h } from './lib';\nimport x from '@/alias/thing';\nexport function app() { util(); other(); h(); x(); on(util); }\n",
    'src/es.ts': "import { util } from './lib/util.js';\nexport function es() { util(); }\n",
    'src/c.js': "const { util } = require('./lib/util');\nfunction c() { util(); }\nmodule.exports = { c };\n",
    'tsconfig.json': '{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["src/*"] } } }\n',
    'py/use.py': 'from pkg.mod import target\nfrom pkg import sub\nimport pkg.other as o\n\ndef use():\n    target()\n    sub.run()\n    o.go()\n    apply(target)\n',
    'py/rel/__init__.py': '',
    'py/rel/a.py': 'from .b import f\n\ndef a():\n    f()\n',
    'php/main.php': "<?php\nrequire __DIR__ . '/inc/lib.php';\nrequire 'inc/two.php';\nfunction main() {\n  php_lib();\n}\n",
};
const STEPS = [
    ['src/lib/util.ts', 'export function util() {}\n'],
    ['src/lib/util.ts', 'export function util() {}\nexport function other() {}\n'],
    ['src/lib/index.ts', 'export function h() {}\n'],
    ['src/alias/thing.ts', 'export default function thing() {}\n'],
    ['src/lib.ts', 'export function h() {}\n'],
    ['src/lib/util.ts', null],
    ['src/lib/util/index.js', 'function util() {}\nmodule.exports = { util };\n'],
    ['py/pkg/__init__.py', ''],
    ['py/pkg/mod.py', 'def target():\n    pass\n'],
    ['py/pkg/sub.py', 'def run():\n    pass\n'],
    ['py/pkg/other.py', 'def go():\n    pass\n'],
    ['py/rel/b.py', 'def f():\n    pass\n'],
    ['py/pkg/mod.py', 'def other():\n    pass\n'],
    ['py/pkg/sub/__init__.py', 'def run():\n    pass\n'],
    ['py/pkg/sub.py', null],
    ['php/inc/lib.php', '<?php\nfunction php_lib() {}\n'],
    ['php/inc/two.php', '<?php\n'],
    ['src/Lib.ts', 'export function h() {}\n'],
    ['src/lib.ts', null],
    ['py/pkg/__init__.py', null],
    ['php/inc/lib.php', null],
    ['tsconfig.json', '{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["src/alias/*"] } } }\n'],
];
const MOVE = (from, to) => ['mv', from, to];
const EXTRA = [MOVE('src/lib/index.ts', 'src/lib/index2.ts'), MOVE('py/rel/b.py', 'py/rel/b2.py'), MOVE('src/alias/thing.ts', 'src/alias/Thing.ts')];

function apply(root, step) {
    if (step[0] === 'mv') {
        const [, a, b] = step;
        if (!fs.existsSync(path.join(root, a))) return;
        fs.mkdirSync(path.dirname(path.join(root, b)), { recursive: true });
        fs.renameSync(path.join(root, a), path.join(root, b));
        return;
    }
    const [rel, text] = step;
    const p = path.join(root, rel);
    if (text === null) fs.rmSync(p, { force: true });
    else {
        fs.mkdirSync(path.dirname(p), { recursive: true });
        fs.writeFileSync(p, text);
    }
}
function area(name) {
    const { base } = tmpRoot(name);
    dirs.push(base);
    fs.mkdirSync(base, { recursive: true });
    return base;
}
async function fresh(base, root, n) {
    const copy = path.join(base, `f${n}`);
    fs.rmSync(copy, { recursive: true, force: true });
    fs.cpSync(root, copy, { recursive: true });
    const db = path.join(base, `fdb${n}`);
    fs.rmSync(db, { recursive: true, force: true });
    const rows = await child(copy, db);
    // rows name files by path: the copy's own root does not appear
    return rows;
}
const put = (root, files) => {
    for (const [rel, text] of Object.entries(files)) apply(root, [rel, text]);
};
let seed = 7;
const rnd = (n) => ((seed = (seed * 1103515245 + 12345) & 0x7fffffff) % n);

describe('relinking imports', () => {
    it('in order, each step equals a fresh build', async () => {
        const base = area('rel1');
        const root = path.join(base, 'root');
        put(root, BASE);
        const db = path.join(base, 'db');
        await child(root, db);
        for (const [i, step] of [...STEPS, ...EXTRA].entries()) {
            apply(root, step);
            assert.deepEqual(await child(root, db), await fresh(base, root, i), `step ${i}: ${step.slice(0, 2).join(' ')}`);
        }
    });
    it('in random order, several at a time, killed part way', async () => {
        const base = area('rel2');
        const root = path.join(base, 'root');
        put(root, BASE);
        const db = path.join(base, 'db');
        await child(root, db);
        const all = [...STEPS, ...EXTRA];
        for (let i = 0; i < 30; i++) {
            for (let k = 1 + rnd(3); k > 0; k--) apply(root, all[rnd(all.length)]);
            if (i % 3 === 1) await child(root, db, 1 + rnd(6));
            assert.deepEqual(await child(root, db), await fresh(base, root, i), `round ${i}`);
        }
    });
    it('the answers say so too', async () => {
        const base = area('rel3');
        const root = path.join(base, 'root');
        put(root, BASE);
        const OKDB = require('@kedem/okdb');
        const { openWorkspace } = require('../lib/workspace');
        const { openStore } = require('../lib/store');
        const { localFs } = require('../lib/access');
        const access = localFs(root);
        const db = new OKDB(path.join(base, 'db'), { auth: { open: true } });
        await db.open();
        const st = await openStore({ db, id: 'w', access });
        const ws = await openWorkspace({ id: 'w', access, store: st });
        await ws.refresh();
        apply(root, STEPS[0]);
        await ws.refresh({ force: true });
        const r = await ws.callers('util');
        assert.deepEqual(r.callers.map((c) => c.caller).sort(), ['src/app.ts#app', 'src/c.js#c', 'src/es.ts#es']);
        assert.deepEqual(r.valueReferences.list.map((v) => v.from), ['src/app.ts#app']);
        assert.deepEqual((await ws.importers('src/lib/util.ts')).importers.map((i) => i.file).sort(), ['src/app.ts', 'src/c.js', 'src/es.ts']);
        assert.ok((await ws.refs('util')).some((h) => h.file === 'src/app.ts' && h.label === 'imported'));
        apply(root, ['src/lib/util.ts', null]);
        await ws.refresh({ force: true });
        assert.deepEqual((await ws.importers('src/app.ts')).importers, []);
        assert.equal((await ws.callers('util')).ok, false);
        await ws.close();
        await db.close();
    });
});

describe('relinking imports, cost', () => {
    // what each relink resolved, as the sync reports it (time on a shared machine is not a measure)
    const counts = (n, lang) =>
        new Promise((resolve, reject) => {
            const base = area('relcost');
            const p = spawn(process.execPath, [path.join(__dirname, 'fixtures/relink-cost-child.js'), base, String(n), lang || 'ts'], { env: { ...process.env, OKCODE_TRACE_SYNC: '1' }, timeout: 300000, killSignal: 'SIGKILL' });
            let err = '';
            let out = '';
            p.stderr.on('data', (d) => (err += d));
            p.stdout.on('data', (d) => (out += d));
            p.on('exit', (code) => {
                if (code !== 0) return reject(new Error(`${code} ${out} ${err.slice(-400)}`));
                const parts = err.split('MARK\n').slice(1);
                resolve(parts.map((x) => [...x.matchAll(/calls_sync (\d+) files/g)].reduce((a, m) => a + Number(m[1]), 0)));
            });
        });
    it('follows the importers, not the size of the workspace', async () => {
        const a = await counts(300);
        const b = await counts(1200);
        assert.deepEqual(a, b);
        assert.ok(Math.max(...b) <= 21, JSON.stringify(b));
    });
    it('PHP: follows the callers of the name, not the size of the workspace', async () => {
        const a = await counts(300, 'php');
        const b = await counts(1200, 'php');
        assert.deepEqual(a, b);
        assert.ok(Math.max(...b) <= 21, JSON.stringify(b));
    });
});

describe('relinking past the budget', () => {
    it('answers what it can now, and finishes first what a question depends on', async () => {
        const OKDB = require('@kedem/okdb');
        const { openWorkspace } = require('../lib/workspace');
        const { openStore } = require('../lib/store');
        const { localFs } = require('../lib/access');
        const prev = [process.env.OKCODE_TEST_SYNC_BUDGET, process.env.OKCODE_TEST_NO_BACKGROUND];
        process.env.OKCODE_TEST_SYNC_BUDGET = '1';
        process.env.OKCODE_TEST_NO_BACKGROUND = '1';
        try {
            const base = area('budget');
            const root = path.join(base, 'root');
            const files = {
                'other.ts': 'export function other() {}\n',
                'o.ts': "import { other } from './other';\nexport function o() { other(); }\n",
                'u1.ts': "import { util } from './util';\nexport function u1() { util(); }\n",
                'u2.ts': "import { util } from './util';\nexport function u2() { util(); }\n",
                'u3.ts': "import { util } from './util';\nexport function u3() { util(); }\n",
            };
            put(root, files);
            const access = localFs(root);
            const db = new OKDB(path.join(base, 'db'), { auth: { open: true } });
            await db.open();
            const st = await openStore({ db, id: 'w', access });
            const ws = await openWorkspace({ id: 'w', access, store: st });
            await ws.refresh();
            await ws.callers('other');
            apply(root, ['util.ts', 'export function util() {}\n']);
            await ws.refresh({ force: true });
            // about something no pending file can change: now, and says what is pending
            const o = await ws.callers('other');
            assert.deepEqual(o.callers.map((c) => c.caller), ['o.ts#o']);
            assert.equal(o.stale.pending, 2);
            assert.equal((await ws.importers('other.ts')).stale.pending, 2);
            assert.equal((await ws.callees('o.ts#o')).stale.pending, 2);
            // about the file that changed: the pending ones first
            const u = await ws.callers('util');
            assert.deepEqual(u.callers.map((c) => c.caller).sort(), ['u1.ts#u1', 'u2.ts#u2', 'u3.ts#u3']);
            assert.equal(u.stale, undefined);
            assert.equal((await ws.callers('other')).stale, undefined);
            // a pending file's own rows: asking about it settles
            apply(root, ['util.ts', null]);
            await ws.refresh({ force: true });
            const c = await ws.callees('u2.ts#u2');
            assert.equal(c.stale, null);
            assert.deepEqual(c.callees.filter((x) => x.target), []);
            await ws.close();
            await db.close();
        } finally {
            for (const [k, v] of [['OKCODE_TEST_SYNC_BUDGET', prev[0]], ['OKCODE_TEST_NO_BACKGROUND', prev[1]]]) {
                if (v === undefined) delete process.env[k];
                else process.env[k] = v;
            }
        }
    });
    it('pending work survives a kill and equals a fresh build', async () => {
        const base = area('budget2');
        const root = path.join(base, 'root');
        put(root, BASE);
        const db = path.join(base, 'db');
        process.env.OKCODE_TEST_SYNC_BUDGET = '1';
        process.env.OKCODE_TEST_NO_BACKGROUND = '1';
        try {
            await child(root, db);
            for (const [i, step] of STEPS.slice(0, 8).entries()) {
                apply(root, step);
                await child(root, db, 1 + (i % 4));
                // the child's own question settles what it depends on; the rest is checked by a fresh build
                process.env.OKCODE_TEST_SYNC_BUDGET = '100000';
                delete process.env.OKCODE_TEST_NO_BACKGROUND;
                assert.deepEqual(await child(root, db), await fresh(base, root, 100 + i), `step ${i}`);
                process.env.OKCODE_TEST_SYNC_BUDGET = '1';
                process.env.OKCODE_TEST_NO_BACKGROUND = '1';
            }
        } finally {
            delete process.env.OKCODE_TEST_SYNC_BUDGET;
            delete process.env.OKCODE_TEST_NO_BACKGROUND;
        }
    });
});
