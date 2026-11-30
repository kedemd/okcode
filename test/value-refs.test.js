'use strict';
// Value references, PHP includes and PHP receivers over a real store: what callers/importers answer, that a
// value reference is never a caller nor followed, that edits re-resolve, and what an analyser upgrade re-reads.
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
    'm.py': 'def target():\n    return 1\n\ndef plain():\n    return 2\n',
    'use.py': 'from m import target\n\ndef hook():\n    apply(target)\n\ndef direct():\n    return target()\n\ndef outer():\n    return hook()\n',
    'a.ts': 'export function cb() { return 1; }\n',
    'b.ts': "import { cb } from './a';\nexport function wire() { on(cb); on(cb); }\nexport function top() { wire(); }\n",
    'plug/plug.php': "<?php\nrequire_once plugin_dir_path(__FILE__) . 'inc/g.php';\nrequire PLUG_DIR . 'inc/g.php';\n",
    'plug/inc/g.php': "<?php\nrequire __DIR__ . '/../plug.php';\nclass Guarded {\n  function run() {}\n}\nfunction go() {\n  $g = new Guarded();\n  $g->run();\n}\nfunction maybe($g) {\n  $g->run();\n}\n",
    'x.go': 'package x\nfunc F() {}\n',
    'y.rs': 'fn f() {}\n',
};

describe('value references', () => {
    const cleanups = [];
    after(async () => {
        for (const c of cleanups) await c().catch(() => {});
    });
    async function setup() {
        const { base, root } = tmpRoot('values');
        for (const [rel, text] of Object.entries(FILES)) {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        }
        const access = localFs(root);
        const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
        await db.open();
        const st = await openStore({ db, id: 'values', access });
        const ws = await openWorkspace({ id: 'values', access, store: st });
        await ws.refresh();
        cleanups.push(async () => {
            await ws.close();
            await db.close();
            fs.rmSync(base, { recursive: true, force: true });
        });
        return { ws, root };
    }
    const callers = (r) => r.callers.map((c) => c.caller).sort();
    const values = (r) => r.valueReferences.list.map((v) => `${v.from} ${v.kind} ${v.sites}`);

    it('are a labelled group: not callers, not counted, not followed', async () => {
        const { ws } = await setup();
        const r = await ws.callers('target', { depth: 5, includeAmbiguous: true });
        assert.deepEqual(callers(r), ['use.py#direct'], 'hook passes it, outer calls hook: neither calls target');
        assert.equal(r.sites, 1);
        assert.deepEqual(values(r), ['use.py#hook value reference 1']);
        const t = await ws.callers('cb');
        assert.equal(t.total, 0);
        assert.deepEqual(values(t), ['b.ts#wire value reference 2']);
        assert.equal(t.valueReferences.sites, 2);
        assert.deepEqual((await ws.callers('plain')).valueReferences, { total: 0, sites: 0, capped: false, list: [] });
        const diff = '--- a/m.py\n+++ b/m.py\n@@ -1 +1 @@\n-x\n+def target():\n';
        assert.deepEqual((await ws.impact({ diff, depth: 3 })).impacted.map((x) => x.caller), ['use.py#direct']);
        assert.deepEqual((await ws.callees('hook')).callees, [], 'passing it is not calling it');
    });

    it('follow the edited file: an export that stops being certain, and starts again', async () => {
        const { ws, root } = await setup();
        assert.equal((await ws.callers('target')).valueReferences.total, 1);
        // same symbols, other bytes: `global target` elsewhere may rebind it
        fs.writeFileSync(path.join(root, 'm.py'), 'def target():\n    return 1\n\ndef plain():\n    global target\n    target = 2\n');
        await ws.sync();
        assert.equal((await ws.callers('target')).valueReferences.total, 0);
        fs.writeFileSync(path.join(root, 'm.py'), FILES['m.py']);
        await ws.sync();
        assert.equal((await ws.callers('target')).valueReferences.total, 1);
        fs.rmSync(path.join(root, 'm.py'));
        await ws.refresh({ force: true });
        assert.equal((await ws.callers('target')).ok, false);
    });

    it('PHP: file-anchored includes are importers; a local bound by `new` is a caller, a parameter is not', async () => {
        const { ws } = await setup();
        assert.deepEqual((await ws.importers('plug/inc/g.php')).importers.map((i) => [i.file, i.line, i.kind]), [['plug/plug.php', 2, 'require']]);
        assert.deepEqual((await ws.importers('plug/plug.php')).importers.map((i) => i.file), ['plug/inc/g.php']);
        const r = await ws.callers('Guarded.run');
        assert.deepEqual(callers(r), ['plug/inc/g.php#go']);
        assert.equal(r.ambiguous.sites, 1);
        assert.equal(r.ambiguous.shown[0].recv, '$g');
    });
});
