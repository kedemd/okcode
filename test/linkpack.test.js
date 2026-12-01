'use strict';
// The packed link table (STORE_FORMAT 4): per file its link rows in chunks `p:<id36>:<c>` (16 rows each, the last one
// shorter), and the reverse postings `tf:` / `ts:` / `n:` -> "<id36>:<row>,<row> …". The postings are exactly what the
// packs imply (round trip) after a first build, an edit that shrinks a pack below a chunk, and a removal; a format-3
// store keeps everything but the link table, which is relinked.
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const OKDB = require('@kedem/okdb');
const oc = require('../lib/okcode');

const PACK_ROWS = 16;
const tmp = [];
after(() => { for (const d of tmp) fs.rmSync(d, { recursive: true, force: true }); });

// n callers, each its own row (one row per caller and target)
const many = (n) => Array.from({ length: n }, (_, i) => `def run_${i}():\n    return helper_${i % 7}(${i})\n`).join('\n\n');
const FILES = {
    'pkg/__init__.py': '',
    'pkg/util.py': Array.from({ length: 7 }, (_, i) => `def helper_${i}(x):\n    return x\n`).join('\n'),
    'pkg/big.py': `from .util import ${Array.from({ length: 7 }, (_, i) => `helper_${i}`).join(', ')}\n\n\n${many(45)}`,
    'pkg/small.py': 'from .util import helper_1\n\n\ndef go():\n    return helper_1(2)\n',
    'src/app.ts': "import { util } from './lib';\nexport function app(n: number): string {\n    return util(n) + util(n + 1);\n}\n",
    'src/lib.ts': 'export function util(n: number) { return String(n); }\n',
};

function corpus() {
    const base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-pack-'));
    tmp.push(base);
    const root = path.join(base, 'root');
    for (const [rel, text] of Object.entries(FILES)) {
        fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
        fs.writeFileSync(path.join(root, rel), text);
    }
    return { root, store: path.join(base, 'db') };
}

async function withWs(c, fn, logs = []) {
    const db = new OKDB(c.store, { auth: { open: true } });
    await db.open();
    const log = { warn: (m) => logs.push(String(m)), info: (m) => logs.push(String(m)), log: (m) => logs.push(String(m)) };
    const m = await oc.open({ db, log });
    try {
        const ws = await m.addWorkspace('w', { access: oc.access.localFs(c.root) });
        return await fn(ws, db);
    } finally {
        await m.close();
        await db.close();
    }
}

async function withDb(c, fn) {
    const db = new OKDB(c.store, { auth: { open: true } });
    await db.open();
    try {
        return await fn(db.env('okcode_w'));
    } finally {
        await db.close();
    }
}

// the stored packs and postings, checked against each other
function check(e) {
    const chunks = {};
    const postings = {};
    for (const { key, value } of e.getRange('linkpack')) {
        const m = /^p:([0-9a-z]+):(\d+)$/.exec(key);
        if (m) (chunks[m[1]] ||= []).push([Number(m[2]), value.rows]);
        else postings[key] = value.f;
    }
    const want = {};
    const packs = {};
    for (const [k, list] of Object.entries(chunks)) {
        list.sort((a, b) => a[0] - b[0]);
        list.forEach(([c, rows], i) => {
            assert.equal(c, i, `pack ${k}: chunks contiguous from 0`);
            if (i < list.length - 1) assert.equal(rows.length, PACK_ROWS, `pack ${k}: chunk ${c} full`);
            else assert.ok(rows.length >= 1 && rows.length <= PACK_ROWS, `pack ${k}: last chunk 1..${PACK_ROWS} rows`);
        });
        const rows = list.flatMap((x) => x[1]);
        packs[k] = rows;
        rows.forEach((r, n) => {
            const terms = [];
            if (typeof r.target === 'number') terms.push(`tf:${r.target}`);
            else if (typeof r.target === 'string') terms.push(`ts:${r.target}`);
            if (typeof r.name === 'string' && !r.name.startsWith('\\n:')) terms.push(`n:${r.name}`);
            for (const t of terms) ((want[t] ||= {})[k] ||= []).push(n);
        });
    }
    const text = (o) => Object.keys(o).sort().map((k) => `${k}:${o[k].join(',')}`).join(' ');
    const expected = Object.fromEntries(Object.entries(want).map(([t, o]) => [t, text(o)]));
    assert.deepEqual(postings, expected, 'postings = what the packs imply');
    return packs;
}

describe('packed link table', () => {
    it('postings round-trip the packs: first build, a pack shrunk below a chunk, a removed file', async () => {
        const c = corpus();
        const first = await withWs(c, async (ws) => {
            await ws.refresh();
            return JSON.stringify(await ws.callers('helper_3'));
        });
        const ids = await withDb(c, (e) => Object.fromEntries([...e.getRange('fileids')].map(({ key, value }) => [key, value.id.toString(36)])));
        let packs = await withDb(c, check);
        assert.ok(packs[ids['pkg/big.py']].length > 2 * PACK_ROWS, 'big.py spans several chunks');
        assert.match(first, /pkg\/big\.py/);

        // shrink big.py to one chunk, drop small.py
        fs.writeFileSync(path.join(c.root, 'pkg/big.py'), 'from .util import helper_3\n\n\ndef run():\n    helper_3(1)\n');
        fs.rmSync(path.join(c.root, 'pkg/small.py'));
        const again = await withWs(c, async (ws) => {
            await ws.refresh();
            return [JSON.stringify(await ws.callers('helper_3')), JSON.stringify(await ws.callers('helper_1'))];
        });
        packs = await withDb(c, check);
        assert.ok(packs[ids['pkg/big.py']].length <= PACK_ROWS, 'big.py: one chunk left, none stale');
        assert.equal(packs[ids['pkg/small.py']], undefined, 'small.py: its pack is gone');
        assert.doesNotMatch(again[1], /small\.py/);
        assert.match(again[0], /pkg\/big\.py/);
    });

    it('a format-3 store keeps its rows and relinks the call graph', async () => {
        const c = corpus();
        await withWs(c, async (ws) => {
            await ws.refresh();
            await ws.callers('helper_3');
        });
        // (answered from the link table, as after the relink: the indexing process orders importers by its walk)
        const before = await withWs(c, async (ws) => [JSON.stringify(await ws.callers('helper_3')), JSON.stringify(await ws.importers('pkg/util.py'))]);
        // make it look like format 3: a `links` table instead of `linkpack`, a marker the rebuild would drop
        await withDb(c, async (e) => {
            await e.dropType('linkpack');
            await e.dropType('linkfiles');
            await e.ensureType('links', { indexes: [['target'], ['file'], ['name']] });
            await e.put('links', '1:0', { kind: 'call', file: 1, line: 1, name: 'x', target: 'stale' });
            await e.put('okmeta', 'format', { v: 3 });
            await e.put('okmeta', 'test-marker', { kept: true });
        });
        const logs = [];
        const after_ = await withWs(c, async (ws) => [JSON.stringify(await ws.callers('helper_3')), JSON.stringify(await ws.importers('pkg/util.py'))], logs);
        assert.deepEqual(after_, before);
        assert.ok(logs.some((l) => /relinked/.test(l)), logs.join('\n'));
        assert.ok(!logs.some((l) => /rebuilding the index/.test(l)), logs.join('\n'));
        await withDb(c, async (e) => {
            assert.deepEqual(await e.get('okmeta', 'test-marker'), { kept: true }, 'not rebuilt');
            assert.equal((await e.get('okmeta', 'format')).v, 4);
            let links = [];
            try { links = [...e.getRange('links')]; } catch { /* dropped */ }
            assert.deepEqual(links, [], 'the old link table is dropped');
            check(e);
        });
    });
});
