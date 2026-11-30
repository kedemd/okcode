'use strict';
// close() is final, for a workspace and for okcode: calls in flight finish first, later calls are
// refused (OKCODE_CLOSED), a second close waits for the first, and nothing writes to the store after
// close resolved — so a host may close its okdb right after.

const { describe, it } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const OKDB = require('@kedem/okdb');
const okcode = require('../lib/okcode');
const { openWorkspace } = require('../lib/workspace');
const { openStore } = require('../lib/store');
const { localFs } = require('../lib/access');
const { writeFixture, tmpRoot } = require('./fixtures/code-fixture');

// a host facade: JS methods over localFs, a little slow
function slowFacade(root) {
    const inner = localFs(root);
    const out = { ...inner };
    for (const m of ['list', 'stat', 'read', 'commit', 'lock', 'remove', 'exec'])
        if (inner[m])
            out[m] = async (...a) => {
                await new Promise((r) => setTimeout(r, 2));
                return inner[m](...a);
            };
    return out;
}

describe('close() is final', () => {
    it('workspace: in-flight calls finish, later calls are refused, db.close right after is safe', async () => {
        const { base, root } = tmpRoot('close');
        writeFixture(root);
        const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
        await db.open();
        try {
            const access = slowFacade(root);
            const store = await openStore({ db, id: 'cl', access });
            const ws = await openWorkspace({ id: 'cl', access, store });
            await ws.refresh();
            const r = await ws.read('lib/math.js');
            const inflight = [ws.grep('add'), ws.find('add'), ws.edit('add', 'function add(a, b) {\n    return b + a;\n}', { at: r.at })];
            const closing = ws.close();
            const again = ws.close();
            const settled = await Promise.allSettled(inflight);
            // admitted before the close: done; queued behind it: refused
            for (const s of settled) assert.ok(s.status === 'fulfilled' || s.reason.code === 'OKCODE_CLOSED', String(s.reason));
            await closing;
            await again;
            await assert.rejects(ws.read('lib/math.js'), { code: 'OKCODE_CLOSED' });
            await assert.rejects(ws.grep('add'), { code: 'OKCODE_CLOSED' });
            assert.equal(await ws.close(), null); // idempotent
        } finally {
            await db.close(); // must not hang: nothing of the workspace is left running
            fs.rmSync(base, { recursive: true, force: true });
        }
    });

    it('closing a workspace from inside its own facade method is refused (it would wait for itself)', async () => {
        const { base, root } = tmpRoot('close-cb');
        writeFixture(root);
        try {
            const inner = localFs(root);
            const access = { ...inner };
            let ws;
            let seen = null;
            access.read = async (...a) => {
                if (!seen) seen = await ws.close().then(() => 'closed', (e) => e.code);
                return inner.read(...a);
            };
            ws = await openWorkspace({ id: 'cb', access });
            await ws.refresh();
            await ws.read('lib/math.js').catch(() => {});
            assert.equal(seen, 'OKCODE_CLOSE_IN_CALLBACK');
            await ws.close(); // from outside: fine
        } finally {
            fs.rmSync(base, { recursive: true, force: true });
        }
    });

    it('a close armed inside a facade method that fires after the call returned (an idle timer) works', async () => {
        const { base, root } = tmpRoot('close-idle');
        writeFixture(root);
        try {
            const inner = localFs(root);
            const access = { ...inner };
            let ws;
            let timer;
            let closed = null;
            access.read = async (...a) => {
                clearTimeout(timer);
                timer = setTimeout(() => (closed = ws.close().then(() => 'closed', (e) => e.code)), 100);
                return inner.read(...a);
            };
            ws = await openWorkspace({ id: 'idle', access });
            await ws.refresh();
            fs.writeFileSync(path.join(root, 'lib', 'math.js'), 'function changed() {}\n');
            await ws.read('lib/math.js');
            await new Promise((r) => setTimeout(r, 300));
            assert.ok(closed, 'the timer fired');
            assert.equal(await closed, 'closed');
        } finally {
            fs.rmSync(base, { recursive: true, force: true });
        }
    });

    it('okcode: close() from inside an open workspace\'s facade method is refused', async () => {
        const { base, root } = tmpRoot('close-oc-cb');
        writeFixture(root);
        const oc = await okcode.open({ path: path.join(base, 'okdb') });
        try {
            const inner = localFs(root);
            const access = { ...inner };
            let armed = false;
            let seen = null;
            access.read = async (...a) => {
                if (armed) {
                    armed = false;
                    seen = await oc.close().then(() => 'closed', (e) => e.code);
                }
                return inner.read(...a);
            };
            const ws = await oc.addWorkspace('app', { access });
            fs.writeFileSync(path.join(root, 'lib', 'math.js'), 'function changed() {}\n');
            armed = true;
            await ws.read('lib/math.js').catch(() => {});
            assert.equal(seen, 'OKCODE_CLOSE_IN_CALLBACK');
        } finally {
            await oc.close();
            fs.rmSync(base, { recursive: true, force: true });
        }
    });

    it('okcode: close refuses later calls', async () => {
        const { base, root } = tmpRoot('close-oc');
        writeFixture(root);
        const oc = await okcode.open({ path: path.join(base, 'okdb') });
        try {
            const ws = await oc.addWorkspace('app', { access: localFs(root) });
            const pending = ws.find('add');
            await oc.close();
            await pending.catch((e) => assert.equal(e.code, 'OKCODE_CLOSED'));
            await assert.rejects(ws.find('add'), { code: 'OKCODE_CLOSED' });
            await assert.rejects(oc.addWorkspace('other', { access: localFs(root) }), { code: 'OKCODE_CLOSED' });
        } finally {
            fs.rmSync(base, { recursive: true, force: true });
        }
    });
});
