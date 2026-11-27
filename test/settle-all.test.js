'use strict';
// store.settleAll: waits until every file is embedded however many flush timeouts that takes, as long
// as the indexer advances; stops with okdb's reason (OKCODE_EMBEDDING_STALLED) when it does not.
// The per-wait limit is tiny here, so a slow embedder crosses several timeouts in well under a second.

const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const okcode = require('../lib/okcode');
const { localFs } = okcode.access;
const { writeFixture, tmpRoot } = require('./fixtures/code-fixture');

const DIMS = 16;
const vec = (t) => {
    const v = new Array(DIMS).fill(0);
    for (const c of String(t)) v[c.charCodeAt(0) % DIMS] += 1;
    const n = Math.hypot(...v) || 1;
    return v.map((x) => x / n);
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

describe('settleAll', () => {
    const bases = [];
    after(() => bases.forEach((b) => fs.rmSync(b, { recursive: true, force: true })));
    async function open(embed) {
        const base = tmpRoot('settle-all').base;
        bases.push(base);
        const root = path.join(base, 'src');
        writeFixture(root);
        const oc = await okcode.open({ path: path.join(base, 'okdb'), embedders: { q: { id: 'slow-bow', dims: DIMS, embed } }, active: 'q' });
        const ws = await oc.addWorkspace('app', { access: localFs(root) });
        await ws.flush();
        return { oc, ws };
    }

    it('a slow embedder: keeps waiting across timeouts until everything is embedded', async () => {
        const { oc, ws } = await open(async (t) => {
            await sleep(120);
            return Array.isArray(t) ? t.map(vec) : vec(t);
        });
        try {
            const r = await ws.store.settleAll({ eachMs: 50, stallMs: 2000 });
            assert.deepEqual(r.map((p) => p.done), [true]);
            const e = (await oc.status('app')).workspaces[0].embedders[0];
            assert.equal(e.pending, 0, JSON.stringify(e));
            assert.ok(e.done > 0);
        } finally {
            await oc.close();
        }
    });

    it('a stuck embedder: rejects with the stall and where it stopped, instead of returning', async () => {
        let release;
        const gate = new Promise((r) => (release = r));
        const { oc, ws } = await open(async (t) => {
            await gate;
            return Array.isArray(t) ? t.map(vec) : vec(t);
        });
        try {
            await assert.rejects(ws.store.settleAll({ eachMs: 50, stallMs: 400 }), (e) => {
                assert.equal(e.code, 'OKCODE_EMBEDDING_STALLED', e.message);
                assert.match(e.message, /stopped making progress at \d+ of \d+/);
                assert.ok(e.details && e.details.head > e.details.cursor, JSON.stringify(e.details));
                return true;
            });
        } finally {
            release();
            await oc.close();
        }
    });
});
