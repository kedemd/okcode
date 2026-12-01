'use strict';
// The call graph at index time: a long-lived process builds a never-built link table in the background after its
// first scan (a question arriving meanwhile waits on the sync lock and does the rest; close() stops the build at its
// next chunk); the CLI's `sync` builds it in the foreground, so the first callers question after it resolves
// nothing. Asserted on the link table's own rows and on what the syncs report (OKCODE_TRACE_SYNC), never on time.
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const { rmShm } = require('./helpers/shm');
const os = require('os');
const path = require('path');
const { spawnSync } = require('child_process');
const OKDB = require('@kedem/okdb');
const oc = require('../lib/okcode');

const tmp = [];
after(() => { for (const d of tmp) { fs.rmSync(d, { recursive: true, force: true }); rmShm(d); } });
function area() {
    const base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-cai-'));
    tmp.push(base);
    return base;
}
function put(root, files) {
    for (const [rel, text] of Object.entries(files)) {
        fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
        fs.writeFileSync(path.join(root, rel), text);
    }
}
const many = (n) => {
    const files = { 'util.ts': 'export function util() {}\n', 'o.ts': 'export function other() {}\n' };
    for (let i = 0; i < n; i++) files[`c${i}.ts`] = `import { util } from './util';\nimport { other } from './o';\nexport function c${i}() { util(); other(); }\n`;
    return files;
};
function withEnv(vars, f) {
    const prev = {};
    for (const k of Object.keys(vars)) {
        prev[k] = process.env[k];
        if (vars[k] === undefined) delete process.env[k];
        else process.env[k] = vars[k];
    }
    return f().finally(() => {
        for (const [k, v] of Object.entries(prev)) {
            if (v === undefined) delete process.env[k];
            else process.env[k] = v;
        }
    });
}
async function open(root, dir) {
    const db = new OKDB(dir, { auth: { open: true } });
    await db.open();
    const m = await oc.open({ db, log: { warn() {} } });
    const ws = await m.addWorkspace('w', { access: oc.access.localFs(root) });
    const env = () => db.env(ws.store.envName);
    const marker = async () => (await env().get('linkfiles', '//sync'))?.hash ?? null;
    const linkedCount = async () => [...env().getKeys('linkfiles', {})].filter((k) => !String(k).startsWith('//')).length;
    const close = async () => { await m.close(); await db.close(); };
    return { db, m, ws, marker, linkedCount, close };
}
const until = async (f, ms = 60000) => {
    for (const t0 = Date.now(); Date.now() - t0 < ms; ) {
        if (await f()) return true;
        await new Promise((r) => setTimeout(r, 20));
    }
    return false;
};
const said = (r) => JSON.stringify({ total: r.total, callers: (r.callers || []).map((c) => `${c.caller}@${c.depth}`).sort() });
// the answer of a store whose table the first question builds (no background build)
async function freshAnswer(root, q) {
    const copy = path.join(area(), 'root');
    fs.cpSync(root, copy, { recursive: true });
    return withEnv({ OKCODE_TEST_NO_BACKGROUND: '1' }, async () => {
        const f = await open(copy, path.join(path.dirname(copy), 'db'));
        try { return said(await f.ws.callers(q)); } finally { await f.close(); }
    });
}

describe('the call graph at index time', () => {
    it('a long-lived process builds it after the first scan, no question asked; the question then resolves nothing', () =>
        withEnv({ OKCODE_TEST_NO_BACKGROUND: undefined }, async () => {
            const base = area();
            const root = path.join(base, 'root');
            put(root, many(40));
            const a = await open(root, path.join(base, 'db'));
            try {
                assert.ok(await until(async () => (await a.marker()) === 'ok'), 'built in the background');
                assert.equal(await a.linkedCount(), 42);
                const before = await a.db.env(a.ws.store.envName).get('linkfiles', 'c0.ts');
                const got = said(await a.ws.callers('util'));
                assert.deepEqual(await a.db.env(a.ws.store.envName).get('linkfiles', 'c0.ts'), before, 'the question resolved nothing');
                assert.equal(got, await freshAnswer(root, 'util'));
                // once built it is kept up to date in the background, as after a question
                put(root, { 'util2.ts': 'export function util2() {}\n' });
                await a.ws.refresh({ force: true });
                assert.ok(await until(async () => !!(await a.db.env(a.ws.store.envName).get('linkfiles', 'util2.ts'))), 'relinked in the background');
            } finally { await a.close(); }
        }));

    it('a question during the background build waits on the lock and answers as a fresh build does', () =>
        withEnv({ OKCODE_TEST_NO_BACKGROUND: undefined, OKCODE_TEST_SYNC_CHUNK: '5', OKCODE_TEST_CHUNK_DELAY_MS: '40' }, async () => {
            const base = area();
            const root = path.join(base, 'root');
            put(root, many(60));
            const a = await open(root, path.join(base, 'db'));
            try {
                assert.ok(await until(async () => (await a.marker()) === 'p:*'), 'the background build is running');
                const got = said(await a.ws.callers('util'));
                assert.equal(await a.marker(), 'ok');
                await withEnv({ OKCODE_TEST_CHUNK_DELAY_MS: undefined }, async () => assert.equal(got, await freshAnswer(root, 'util')));
            } finally { await a.close(); }
        }));

    it('close() during the background build stops it at a chunk; the next question builds it whole', () =>
        withEnv({ OKCODE_TEST_NO_BACKGROUND: undefined, OKCODE_TEST_SYNC_CHUNK: '5', OKCODE_TEST_CHUNK_DELAY_MS: '100' }, async () => {
            const base = area();
            const root = path.join(base, 'root');
            put(root, many(150));
            const dir = path.join(base, 'db');
            const a = await open(root, dir);
            assert.ok(await until(async () => (await a.linkedCount()) >= 5), 'the build wrote its first chunk');
            await a.m.close();
            const done = await a.linkedCount();
            const m = await a.marker();
            await a.db.close();
            console.log(`# close() mid-build: ${done} of 152 file(s) linked`);
            assert.ok(done < 152 && done <= 5 * 12, `${done} linked: it did not run on after close`);
            assert.equal(m, 'p:*', 'an interrupted first build cannot be trusted');
            await withEnv({ OKCODE_TEST_CHUNK_DELAY_MS: undefined }, async () => {
                const b = await open(root, dir);
                try {
                    const got = said(await b.ws.callers('util'));
                    assert.equal(await b.marker(), 'ok');
                    assert.equal(got, await freshAnswer(root, 'util'));
                } finally { await b.close(); }
            });
        }));

    it('CLI: `sync` builds the call graph; the first callers question after it resolves nothing', { timeout: 240000 }, () => {
        const base = area();
        const root = path.join(base, 'root');
        put(root, many(40));
        const bin = process.env.OKCODE_CLI_BIN ? [process.env.OKCODE_CLI_BIN] : [process.execPath, path.join(__dirname, '..', 'bin', 'okcode.js')];
        const run = (...args) => spawnSync(bin[0], [...bin.slice(1), ...args, '--root', root], { encoding: 'utf8', env: { ...process.env, OKCODE_TRACE_SYNC: '1' }, timeout: 120000 });
        const s = run('sync');
        assert.equal(s.status, 0, s.stderr);
        assert.match(s.stderr, /calls_sync 42 files/, 'sync built it');
        const c = run('callers', 'util', '--json');
        assert.equal(c.status, 0, c.stderr);
        assert.doesNotMatch(c.stderr, /calls_sync/, 'nothing left to resolve');
        assert.equal(JSON.parse(c.stdout).total, 40);
        // a plain command does not start a background build it would only stop (and leaves the table to sync / a question)
        const root2 = path.join(base, 'root2');
        put(root2, many(10));
        const f = spawnSync(bin[0], [...bin.slice(1), 'find', 'util', '--root', root2], { encoding: 'utf8', env: { ...process.env, OKCODE_TRACE_SYNC: '1' }, timeout: 120000 });
        assert.equal(f.status, 0, f.stderr);
        assert.doesNotMatch(f.stderr, /calls_sync/);
    });
});
