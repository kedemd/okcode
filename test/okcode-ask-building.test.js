'use strict';
// Vectors are embedded in the background after a workspace is indexed. An ask() that lands before
// they caught up is answered mostly (or wholly) by the lexical eyes — and must say so
// (`vectorsBuilding: { done, pending }`, rendered by code_ask), or a host takes a lexical answer
// for a semantic one. Once the indexer has drained, the mark is gone.

const { describe, it, before, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const okcode = require('../lib/okcode');
const { localFs } = okcode.access;
const { createTools } = require('../lib/tools');
const { writeFixture, tmpRoot } = require('./fixtures/code-fixture');

const DIMS = 16;
function bow(text) {
    const v = new Array(DIMS).fill(0);
    for (const w of String(text).toLowerCase().match(/[a-z]{3,}/g) || []) {
        let h = 0;
        for (const c of w) h = (h * 31 + c.charCodeAt(0)) >>> 0;
        v[h % DIMS] += 1;
    }
    const n = Math.hypot(...v) || 1;
    return v.map((x) => x / n);
}

describe('ask() while the vectors are still building', () => {
    let base;
    let root;
    before(() => {
        base = tmpRoot('ask-building').base;
        root = path.join(base, 'src');
        writeFixture(root);
    });
    after(() => fs.rmSync(base, { recursive: true, force: true }));

    it('marks the answer vectorsBuilding until the indexer drains, and code_ask says so', async () => {
        // The index's embed calls wait on a gate; the query never embeds (a host vector).
        let open;
        const gate = new Promise((r) => (open = r));
        const oc = await okcode.open({
            path: path.join(base, 'okdb'),
            embedders: {
                q: {
                    id: 'gated-bow',
                    dims: DIMS,
                    embed: async (t) => {
                        await gate;
                        return Array.isArray(t) ? t.map(bow) : bow(t);
                    },
                },
            },
            active: 'q',
        });
        try {
            const ws = await oc.addWorkspace('app', { access: localFs(root) });
            const { identity } = oc.embedders().find((e) => e.active);
            const vector = bow('add two numbers');

            const early = await ws.ask({ text: 'add two numbers', vector, identity }, { limit: 5 });
            assert.ok(early.vectorsBuilding, 'an ask before the vectors exist is marked');
            // 6 files: the 4 with chunks wait on the gate; the 2 with nothing to embed are done whenever okdb's indexer
            // reaches them (which batch they land in depends on the commit stream), so `done` is 0..2
            const vb = early.vectorsBuilding;
            assert.equal(vb.done + vb.pending, 6, JSON.stringify(vb));
            assert.ok(vb.pending >= 4 && vb.done <= 2, JSON.stringify(vb));
            assert.ok(early.every((h) => h.via !== 'vector'), 'no vector hits yet');

            const tools = createTools({ workspace: async () => ws, workspaces: () => [{ id: 'app', root }] });
            const text = await tools.render('code_ask', { full: true, question: 'add two numbers', vector, identity });
            assert.match(text, new RegExp(`meaning is still being indexed \\(${vb.done} of \\d+ files embedded\\)`));

            open();
            await ws.store.settle();
            const later = await ws.ask({ text: 'add two numbers', vector, identity }, { limit: 5 });
            assert.equal(later.vectorsBuilding, undefined, 'the mark is gone once the indexer drained');
            assert.ok(later.some((h) => h.via === 'vector'));
            assert.doesNotMatch(await tools.render('code_ask', { full: true, question: 'add two numbers', vector, identity }), /still being indexed/);
        } finally {
            await oc.close();
        }
    });

    it('an EMPTY answer while the vectors are building says so too (not just "nothing matched")', async () => {
        let open;
        const gate = new Promise((r) => (open = r));
        const oc = await okcode.open({
            path: path.join(base, 'okdb-empty'),
            embedders: { q: { id: 'gated-bow', dims: DIMS, embed: async (t) => { await gate; return Array.isArray(t) ? t.map(bow) : bow(t); } } },
            active: 'q',
        });
        try {
            const ws = await oc.addWorkspace('app2', { access: localFs(root) });
            const { identity } = oc.embedders().find((e) => e.active);
            // no name, doc or text has these words: only the vector eye could answer, and it has nothing yet
            const question = 'zqxv wvkj qzfx';
            const vector = bow(question);
            const early = await ws.ask({ text: question, vector, identity }, { limit: 5 });
            assert.equal(early.length, 0, JSON.stringify(early));
            assert.ok(early.vectorsBuilding, 'an ask before the vectors exist is marked');
            const tools = createTools({ workspace: async () => ws, workspaces: () => [{ id: 'app2', root }] });
            const text = await tools.render('code_ask', { question, vector, identity });
            assert.match(text, /nothing in app2 matched/);
            assert.match(text, /meaning is still being indexed \(\d+ of \d+ files embedded\)/);
            open();
            await ws.store.settle();
        } finally {
            open();
            await oc.close();
        }
    });
});
