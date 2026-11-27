'use strict';
// File ids (store.rs `Ids`): symbol and link rows carry a short integer per file, from a store-wide
// counter reserved in blocks. A crash may only ever waste ids — never lose or mix up a file's rows.

const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const OKDB = require('@kedem/okdb');
const { openWorkspace } = require('../lib/workspace');
const { openStore } = require('../lib/store');
const { localFs } = require('../lib/access');
const { tmpRoot } = require('./fixtures/code-fixture');

const FILES = {
    'lib/util.ts': 'export function helper(x: number) { return x + 1; }\n',
    'app/main.ts': "import { helper } from '../lib/util';\nexport function run() { return helper(1); }\n",
};

describe('file ids', () => {
    const cleanups = [];
    after(async () => {
        for (const c of cleanups) await c().catch(() => {});
    });
    async function setup() {
        const { base, root } = tmpRoot('fileids');
        for (const [rel, text] of Object.entries(FILES)) {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        }
        const access = localFs(root);
        const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
        await db.open();
        const open = async () => {
            const st = await openStore({ db, id: 'ids', access });
            const ws = await openWorkspace({ id: 'ids', access, store: st });
            await ws.sync();
        await ws.flush();
            return { st, ws };
        };
        const first = await open();
        const env = db.env(first.st.envName);
        const state = { ws: first.ws };
        cleanups.push(async () => {
            await state.ws.close().catch(() => {});
            await db.close();
            fs.rmSync(base, { recursive: true, force: true });
        });
        const write = (rel, text) => {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        };
        // A fresh process over the same store: the old one is gone, its unused block with it.
        const restart = async () => {
            await state.ws.close();
            const next = await open();
            state.ws = next.ws;
            return next.ws;
        };
        return { env, state, write, restart, root };
    }
    const idOf = (env, rel) => env.get('fileids', rel)?.id;
    const callers = (r) => r.callers.map((c) => c.caller).sort();

    it('every file gets a distinct id; rows answer by path', async () => {
        const { env, state } = await setup();
        const a = idOf(env, 'lib/util.ts');
        const b = idOf(env, 'app/main.ts');
        assert.ok(Number.isInteger(a) && Number.isInteger(b) && a !== b, `${a} ${b}`);
        assert.deepEqual(callers(await state.ws.callers('helper')), ['app/main.ts#run']);
    });

    it('a block reserved by a process that died unused only wastes ids', async () => {
        const { env, state, write, restart } = await setup();
        const before = { util: idOf(env, 'lib/util.ts'), main: idOf(env, 'app/main.ts') };
        await state.ws.callers('helper');
        // The dead process: it moved the counter forward, then wrote nothing.
        const next = env.get('okmeta', 'fileids.next').next;
        await env.put('okmeta', 'fileids.next', { next: next + 5000 });
        const ws = await restart();
        write('app/late.ts', "import { helper } from '../lib/util';\nexport function late() { return helper(2); }\n");
        await ws.sync();
        await ws.flush();
        assert.ok(idOf(env, 'app/late.ts') >= next + 5000, 'ids continue past the abandoned block');
        assert.deepEqual({ util: idOf(env, 'lib/util.ts'), main: idOf(env, 'app/main.ts') }, before, 'existing ids unchanged');
        assert.deepEqual(callers(await ws.callers('helper')), ['app/late.ts#late', 'app/main.ts#run']);
    });

    it('an id row left by a crash before its file was written is reused by that file', async () => {
        const { env, state, write } = await setup();
        await env.put('fileids', 'app/orphan.ts', { id: 900001 });
        write('app/orphan.ts', "import { helper } from '../lib/util';\nexport function orphan() { return helper(3); }\n");
        await state.ws.sync();
        await state.ws.flush();
        assert.equal(idOf(env, 'app/orphan.ts'), 900001);
        assert.deepEqual(callers(await state.ws.callers('helper')), ['app/main.ts#run', 'app/orphan.ts#orphan']);
        const o = await state.ws.outline('app/orphan.ts');
        assert.ok(o.ok, JSON.stringify(o));
    });

    it('find: of two equal definitions, the one other files import ranks first', async () => {
        const { state, write } = await setup();
        const body = 'export function createThing(n: number) { return { n }; }\n';
        // The vendored twin is the SMALLER symbol, so without the importer tie-break it would rank first.
        write('extensions/copilot/src/util/thing.ts', body);
        write('src/thing.ts', 'export function createThing(n: number) {\n  const v = { n };\n  return v;\n}\n');
        for (const u of ['src/u1.ts', 'src/u2.ts', 'src/u3.ts']) write(u, "import { createThing } from './thing';\nexport const x = createThing(1);\n");
        await state.ws.sync();
        await state.ws.flush();
        await state.ws.callers('createThing'); // the link table exists
        const hits = (await state.ws.find('createThing', { limit: 5 })).results ?? (await state.ws.find('createThing', { limit: 5 }));
        const files = (Array.isArray(hits) ? hits : hits.results).filter((h) => h.name === 'createThing').map((h) => h.file);
        assert.deepEqual(files.slice(0, 2), ['src/thing.ts', 'extensions/copilot/src/util/thing.ts'], JSON.stringify(files));
    });

    it('a removed file gives its id up; the id is never handed to another file', async () => {
        const { env, state, write, root } = await setup();
        await state.ws.callers('helper');
        write('app/gone.ts', 'export function gone() { return 1; }\n');
        await state.ws.sync();
        await state.ws.flush();
        const gone = idOf(env, 'app/gone.ts');
        fs.rmSync(path.join(root, 'app/gone.ts'));
        await state.ws.sync();
        await state.ws.flush();
        await state.ws.callers('helper'); // the link table lets go of it too
        assert.equal(idOf(env, 'app/gone.ts'), undefined, 'its id row is gone');
        write('app/fresh.ts', 'export function fresh() { return 2; }\n');
        await state.ws.sync();
        await state.ws.flush();
        assert.notEqual(idOf(env, 'app/fresh.ts'), gone, 'never reused');
    });
});

describe('refs at scale', () => {
    it('pages over many hits with an exact total; whole identifiers unless substring', async () => {
        const { base, root } = tmpRoot('refscale');
        fs.mkdirSync(path.join(root, 'src'), { recursive: true });
        fs.writeFileSync(path.join(root, 'src/def.ts'), 'export function useIt(n: number) { return n; }\n');
        const line = "useIt(1); useItLater(2);\n";
        for (let i = 0; i < 60; i++) fs.writeFileSync(path.join(root, `src/u${i}.ts`), "import { useIt } from './def';\n" + line.repeat(200));
        const access = localFs(root);
        const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
        await db.open();
        try {
            const st = await openStore({ db, id: 'scale', access });
            const ws = await openWorkspace({ id: 'scale', access, store: st });
            await ws.sync();
            await ws.flush();
            const r = await ws.refs('useIt', { limit: 25 });
            assert.equal(r.length, 25);
            assert.equal(r.total, 60 * 201, 'every use line + every import line, nothing from useItLater');
            assert.ok(r.every((h) => h.label === 'local' || h.label === 'imported'), JSON.stringify(r.slice(0, 3)));
            const page2 = await ws.refs('useIt', { limit: 100, offset: 12000 });
            assert.equal(page2.length, 60 * 201 - 12000);
            const sub = await ws.refs('useItLater', { limit: 1 });
            assert.equal(sub.total, 60 * 200);
            await ws.close();
        } finally {
            await db.close();
            fs.rmSync(base, { recursive: true, force: true });
        }
    });
});
