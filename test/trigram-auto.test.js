'use strict';
// grep's trigram index follows the size of a local store ('auto', the default): built from trigramMinFiles indexed files
// or trigramMinBytes of their text, dropped below 80% of both; status says why it is off; grep answers the same either way.
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const oc = require('../lib/okcode');
const { rmShm } = require('./helpers/shm');

const dirs = [];
after(() => { for (const d of dirs) { fs.rmSync(d, { recursive: true, force: true }); rmShm(d); } });

function corpus(n) {
    const base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-triauto-'));
    dirs.push(base);
    const root = path.join(base, 'src');
    for (let i = 0; i < n; i++) {
        const d = path.join(root, `d${i % 5}`);
        fs.mkdirSync(d, { recursive: true });
        fs.writeFileSync(path.join(d, `f${i}.js`), `export function handler_${i}(req) {\n    return req.id + ${i}; // TODO(${i % 3})\n}\nconst Redirect_${i} = () => handler_${i}({ id: ${i} });\n`);
    }
    return { base, root };
}

async function open(c, options, name = 'okdb') {
    const m = await oc.open({ path: path.join(c.base, name), log: {} });
    const ws = await m.addWorkspace('w', { access: oc.access.localFs(c.root), options: { callGraphAtScan: false, ...options } });
    await ws.sync();
    const tri = async () => (await m.status('w')).workspaces[0].fts.trigram;
    return { m, ws, tri };
}

const QUERIES = [['handler_1', {}], ['TODO(2)', {}], ['Redirect_\\d+ =', { regex: true }], ['REQ.ID', { ignoreCase: true }], ['nothing_at_all', {}]];
const answers = async (ws) => {
    const out = [];
    for (const [q, o] of QUERIES) {
        const r = await ws.grep(q, o);
        out.push(JSON.stringify([r.total, r.matches ?? r.hits ?? r.results ?? r]));
    }
    return out;
};

describe('trigram: auto', () => {
    it('a small local store has none (status says why); grep answers as with one', async () => {
        const c = corpus(60);
        const a = await open(c, {});
        const b = await open(c, { trigram: true }, 'okdb-on');
        try {
            const t = await a.tri();
            assert.equal(t.status, 'off', JSON.stringify(t));
            assert.match(t.reason, /below the size threshold \(60 indexed files < 10000/);
            assert.equal((await b.tri()).status, 'ready');
            assert.deepEqual(await answers(a.ws), await answers(b.ws));
            assert.notEqual((await a.ws.grep('Redirect_\\d+ =', { regex: true })).via, 'trigram');
            assert.equal((await b.ws.grep('Redirect_\\d+ =', { regex: true })).via, 'trigram');
        } finally {
            await a.m.close();
            await b.m.close();
        }
        // another process (nothing open): the recorded decision
        const m = await oc.open({ path: path.join(c.base, 'okdb'), log: {} });
        try {
            assert.equal((await m.status('w')).workspaces[0].fts.trigram.status, 'off');
        } finally {
            await m.close();
        }
    });

    it('built past the threshold, dropped below 80% of it; trigram: false is off', async () => {
        const c = corpus(60);
        let s = await open(c, { trigramMinFiles: 50 });
        assert.equal((await s.tri()).status, 'ready');
        assert.equal((await s.ws.grep('Redirect_\\d+ =', { regex: true })).via, 'trigram');
        // 45 files: between 80% and 100% of 50 — kept
        for (let i = 45; i < 60; i++) fs.rmSync(path.join(c.root, `d${i % 5}`, `f${i}.js`));
        await s.ws.refresh({ force: true });
        assert.equal((await s.tri()).status, 'ready');
        await s.m.close();
        // 30 files: below 80% — dropped
        for (let i = 30; i < 45; i++) fs.rmSync(path.join(c.root, `d${i % 5}`, `f${i}.js`));
        s = await open(c, { trigramMinFiles: 50 });
        try {
            const t = await s.tri();
            assert.equal(t.status, 'off', JSON.stringify(t));
            assert.match(t.reason, /30 indexed files < 50/);
            assert.equal((await s.ws.grep('handler_1', {})).total.files, 11);
        } finally {
            await s.m.close();
        }
        const f = await open(c, { trigram: false }, 'okdb-off');
        try {
            const t = await f.tri();
            assert.deepEqual([t.status, /trigram: false/.test(t.reason)], ['off', true]);
        } finally {
            await f.m.close();
        }
    });
});
