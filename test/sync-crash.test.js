'use strict';
// A relink killed at any step, then whatever happens next (nothing, the edit taken back, another edit, another
// kill, another process): the link table must end equal to one built from scratch.
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const { rmShm } = require('./helpers/shm');
const path = require('path');
const { spawn } = require('child_process');
const { tmpRoot } = require('./fixtures/code-fixture');

const CHILD = path.join(__dirname, 'fixtures/sync-child.js');
const dirs = [];
after(() => dirs.forEach((d) => { fs.rmSync(d, { recursive: true, force: true }); rmShm(d); }));

// another okcode to open the store with in between (not in the suite's reach: given by hand)
const OLD = process.env.OKCODE_OLD_BINARY;
function child(root, dir, kill, env = {}) {
    return new Promise((resolve, reject) => {
        const e = { ...process.env, OKCODE_TEST_SYNC_CHUNK: '1', ...env };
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
            return m ? resolve(JSON.parse(m[1])) : reject(new Error(`child ${code} ${signal}: ${err.slice(-600)}`));
        });
    });
}

const V1 = {
    'a.php': '<?php\nfunction uniq() {}\nclass P {\n  function step() {}\n}\n',
    'b.php': '<?php\nfunction b() {\n  uniq();\n  late();\n}\nclass C extends P {\n  function t() {\n    $this->step();\n  }\n}\n',
    'c.php': '<?php\nfunction c() {\n  uniq();\n  b();\n  other();\n}\n',
    'm.py': 'def target():\n    return 1\n',
    'u.py': 'from m import target\ndef hook():\n    apply(target)\n    target()\n',
    'x.ts': 'export function f() {}\n',
    'y.ts': "import { f } from './x';\nexport function g() { f(); on(f); }\n",
};
// several triggers at once: a second uniq, another P, `target` and `f` gone, a file removed
const V2 = {
    ...V1,
    'a2.php': '<?php\nif ($x) {\n  function UNIQ() {}\n}\nclass P {}\nfunction late() {}\n',
    'm.py': 'def other():\n    return 1\n',
    'x.ts': 'export function h() {}\n',
    'c.php': '<?php\nfunction c() {\n  late();\n}\n',
};
const V3 = { ...V2, 'a2.php': '<?php\nfunction other() {}\n', 'x.ts': 'export function f() {}\nexport function h() {}\n' };
delete V3['a.php'];

const put = (root, files) => {
    fs.rmSync(root, { recursive: true, force: true });
    fs.mkdirSync(root, { recursive: true });
    for (const [rel, text] of Object.entries(files)) fs.writeFileSync(path.join(root, rel), text);
};
function area(name) {
    const { base } = tmpRoot(name);
    dirs.push(base);
    fs.mkdirSync(base, { recursive: true });
    return base;
}
async function scratch(base, files, n) {
    const root = path.join(base, `s${n}`);
    put(root, files);
    return child(root, path.join(base, `sdb${n}`));
}

describe('a relink that is killed', () => {
    it('at every step, converges whatever comes next', async () => {
        const base = area('crash');
        const want = { 1: await scratch(base, V1, 1), 2: await scratch(base, V2, 2), 3: await scratch(base, V3, 3) };
        assert.notDeepEqual(want[1], want[2]);
        const root = path.join(base, 'root');
        const seed = path.join(base, 'seed');
        put(root, V1);
        assert.deepEqual(await child(root, seed), want[1]);
        let killed = 0;
        for (let k = 1; k < 40; k++) {
            const db = path.join(base, `db${k}`);
            fs.cpSync(seed, db, { recursive: true });
            put(root, V2);
            const r = await child(root, db, k);
            if (r) {
                assert.deepEqual(r, want[2], 'not killed: done');
                break;
            }
            killed++;
            const next = async (tag, files, n, before) => {
                const d = `${db}-${tag}`;
                fs.cpSync(db, d, { recursive: true });
                if (before) await before(d);
                put(root, files);
                assert.deepEqual(await child(root, d), want[n], `killed at step ${k}, then ${tag}`);
                fs.rmSync(d, { recursive: true, force: true });
            };
            await next('nothing', V2, 2);
            await next('taken back', V1, 1);
            await next('another edit', V3, 3);
            if (k % 3 === 1) {
                await next('killed again on another edit, then taken back', V1, 1, async (d) => {
                    put(root, V3);
                    await child(root, d, 1 + (k % 5));
                });
            }
            if (OLD) {
                await next('an older okcode opened it', V1, 1, async (d) => {
                    put(root, V2);
                    await child(root, d, 0, { OKCODE_NATIVE_BINARY: OLD });
                });
            }
            fs.rmSync(db, { recursive: true, force: true });
        }
        assert.ok(killed >= 8, `${killed} steps`);
    });

    it('during the first build', async () => {
        const base = area('crash0');
        const want = { 1: await scratch(base, V1, 1), 3: await scratch(base, V3, 3) };
        const root = path.join(base, 'root');
        for (let k = 1; k < 40; k += 2) {
            const db = path.join(base, `db${k}`);
            put(root, V2);
            if (await child(root, db, k)) break;
            put(root, k % 4 === 1 ? V1 : V3);
            assert.deepEqual(await child(root, db), want[k % 4 === 1 ? 1 : 3], `first build killed at ${k}`);
            fs.rmSync(db, { recursive: true, force: true });
        }
    });

    it('with other processes on the same store', async () => {
        const base = area('crash2');
        const want = { 1: await scratch(base, V1, 1), 2: await scratch(base, V2, 2) };
        const root = path.join(base, 'root');
        for (const k of [1, 5]) {
            const db = path.join(base, `db${k}`);
            put(root, V1);
            await child(root, db);
            put(root, V2);
            await Promise.all([child(root, db, k), child(root, db), child(root, db, k + 1)]);
            put(root, V1);
            const [a, b] = await Promise.all([child(root, db), child(root, db, 2)]);
            assert.ok(a || b === null);
            assert.deepEqual(await child(root, db), want[1], `kill at ${k}`);
            put(root, V2);
            assert.deepEqual(await child(root, db), want[2]);
        }
    });
});
