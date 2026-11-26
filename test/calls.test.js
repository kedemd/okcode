'use strict';
// The call graph (workspace/calls.rs): callers / callees / impact over a real store. Resolution rules,
// one per case: a local definition, an import (with a re-export hop), this./self. in the class, a module
// receiver, a class (static) receiver, a local bound by `new`, a JSX component — and a receiver nothing
// binds, which stays ambiguous and is never counted as a caller.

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
    'lib/util.ts': 'export function helper(x: number) { return x + 1; }\nexport class Repo {\n  save() { return 1; }\n  static make() { return new Repo(); }\n}\n',
    'lib/index.ts': "export { helper } from './util';\n",
    'app/main.ts':
        "import { helper } from '../lib/index';\nimport { Repo } from '../lib/util';\n" +
        'export function run() {\n  const r = new Repo();\n  r.save();\n  Repo.make();\n  return helper(1);\n}\n' +
        'export function other(thing: any) {\n  thing.save();\n  return run();\n}\n',
    'app/self.ts': 'export class Svc {\n  a() { return this.b(); }\n  b() { return 2; }\n}\n',
    'app/view.tsx': "import { run } from './main';\nexport function Card() { return <div>{run()}</div>; }\nexport function Page() { return <Card />; }\n",
    'mod.py': 'def helper2():\n    return 1\n',
    'use.py': 'import mod\nfrom mod import helper2\n\ndef f():\n    return helper2() + mod.helper2()\n\nclass K:\n    def m(self):\n        return self.n()\n    def n(self):\n        return 3\n',
    'tests/main.test.ts': "import { run } from '../app/main';\nexport function testRun() { return run(); }\n",
};

describe('call graph', () => {
    const cleanups = [];
    after(async () => {
        for (const c of cleanups) await c().catch(() => {});
    });
    async function setup() {
        const { base, root } = tmpRoot('calls');
        for (const [rel, text] of Object.entries(FILES)) {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        }
        const access = localFs(root);
        const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
        await db.open();
        const st = await openStore({ db, id: 'calls', access });
        const ws = await openWorkspace({ id: 'calls', access, store: st });
        await ws.refresh();
        cleanups.push(async () => {
            await ws.close();
            await db.close();
            fs.rmSync(base, { recursive: true, force: true });
        });
        return { ws, root };
    }
    const callers = (r) => r.callers.map((c) => c.caller).sort();

    it('binds through imports (one re-export hop), receivers, new-bound locals and JSX; ambiguous apart', async () => {
        const { ws } = await setup();
        assert.deepEqual(callers(await ws.callers('helper')), ['app/main.ts#run']);
        const save = await ws.callers('Repo.save');
        assert.deepEqual(callers(save), ['app/main.ts#run'], 'r = new Repo(); r.save()');
        assert.equal(save.ambiguous.sites, 1, 'thing.save() is name-only, not a caller');
        assert.deepEqual(callers(await ws.callers('Repo.make')), ['app/main.ts#run'], 'static');
        assert.deepEqual(callers(await ws.callers('Svc.b')), ['app/self.ts#Svc.a'], 'this.b()');
        assert.deepEqual(callers(await ws.callers('Card')), ['app/view.tsx#Page'], '<Card />');
        assert.deepEqual(callers(await ws.callers('helper2')), ['use.py#f'], 'from-import and module receiver');
        assert.equal((await ws.callers('helper2')).sites, 2);
        assert.deepEqual(callers(await ws.callers('K.n')), ['use.py#K.m'], 'self.n()');
    });

    it('depth walks callers of callers; past depth 1 only resolved calls', async () => {
        const { ws } = await setup();
        const r = await ws.callers('helper', { depth: 3 });
        assert.deepEqual(callers(r), ['app/main.ts#other', 'app/main.ts#run', 'app/view.tsx#Card', 'app/view.tsx#Page', 'tests/main.test.ts#testRun']);
        assert.equal(r.direct, 1);
        const capped = await ws.callers('helper', { depth: 3, limit: 2 });
        assert.equal(capped.capped, true);
        assert.equal(capped.atLeast, 2);
    });

    it('callees lists what a function calls and where each resolves', async () => {
        const { ws } = await setup();
        const r = await ws.callees('app/main.ts#run');
        const by = Object.fromEntries(r.callees.map((c) => [c.name, c.target || c.status]));
        assert.equal(by.helper, 'lib/util.ts#helper');
        assert.equal(by.save, 'lib/util.ts#Repo.save');
        assert.equal(by.make, 'lib/util.ts#Repo.make');
    });

    it('a changed file re-resolves itself and the files that called into it', async () => {
        const { ws, root } = await setup();
        assert.equal((await ws.callers('helper')).total, 1);
        fs.writeFileSync(path.join(root, 'lib/util.ts'), 'export function helper2x() { return 0; }\nexport class Repo {\n  save() { return 1; }\n  static make() { return new Repo(); }\n}\n');
        await ws.sync();
        assert.equal((await ws.callers('helper')).ok, false, 'helper is gone');
        fs.writeFileSync(path.join(root, 'lib/util.ts'), FILES['lib/util.ts']);
        await ws.sync();
        assert.deepEqual(callers(await ws.callers('helper')), ['app/main.ts#run']);
    });

    it('impact maps a diff to symbols, callers and tests', async () => {
        const { ws } = await setup();
        const diff = '--- a/lib/util.ts\n+++ b/lib/util.ts\n@@ -1 +1 @@\n-x\n+export function helper(x: number) { return x + 2; }\n';
        const r = await ws.impact({ diff, depth: 3 });
        assert.equal(r.ok, true);
        assert.deepEqual(r.changed.map((c) => c.symbol), ['lib/util.ts#helper']);
        assert.ok(r.impacted.some((c) => c.caller === 'tests/main.test.ts#testRun' && c.test));
        assert.deepEqual(r.tests, ['tests/main.test.ts']);
    });
});
