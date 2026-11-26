'use strict';
// Doc → code links (workspace/docs_links.rs): docs name symbols in code spans and link to files; both
// resolve into the links table as kind "mentions". docs(query) reads them back, impact lists the docs
// that name what changed, and a name several definitions share stays ambiguous — never guessed.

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
    'src/registry.ts': 'export function registerSingleton(x: number) { return x; }\nexport class Foo {\n  bar() { return 1; }\n}\n',
    'src/a.ts': "import { registerSingleton } from './registry';\nexport function run() { return registerSingleton(1); }\n",
    'src/b.ts': 'export function run() { return 2; }\n',
    'docs/guide.md':
        '# Guide\n\n## Setup\n\nCall `registerSingleton` first, then `Foo.bar()`.\n\n```ts\nregisterSingleton(2);\n```\n\n' +
        '## Files\n\nSee [the registry](../src/registry.ts#L1) and [later](../src/later.ts). `run` is ambiguous; `src/b.ts#run` is not.\n',
    'README.md': '# Project\n\nStart at `src/a.ts` and [the guide](docs/guide.md).\n',
};

describe('doc mentions', () => {
    const cleanups = [];
    after(async () => {
        for (const c of cleanups) await c().catch(() => {});
    });
    async function setup() {
        const { base, root } = tmpRoot('docs-links');
        for (const [rel, text] of Object.entries(FILES)) {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        }
        const access = localFs(root);
        const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
        await db.open();
        const st = await openStore({ db, id: 'docs-links', access });
        const ws = await openWorkspace({ id: 'docs-links', access, store: st });
        await ws.refresh();
        cleanups.push(async () => {
            await ws.close();
            await db.close();
            fs.rmSync(base, { recursive: true, force: true });
        });
        return { ws, root };
    }

    it('code spans resolve to the definition, with section and line; examples in fences are not mentions', async () => {
        const { ws } = await setup();
        const r = await ws.docs('registerSingleton');
        assert.equal(r.ok, true);
        assert.deepEqual(r.targets, ['src/registry.ts#registerSingleton']);
        assert.equal(r.total, 1, 'the fenced example is skipped');
        assert.deepEqual(r.docs[0], { file: 'docs/guide.md', line: 5, section: 'Guide > Setup', text: 'registerSingleton', target: 'src/registry.ts#registerSingleton', via: 'code-span' });
        const bar = await ws.docs('Foo.bar');
        assert.deepEqual(bar.docs.map((d) => `${d.file}:${d.line}`), ['docs/guide.md:5']);
    });

    it('ambiguous names are listed apart; a file hint binds them', async () => {
        const { ws } = await setup();
        const r = await ws.docs('src/b.ts#run');
        assert.deepEqual(r.docs.map((d) => d.text), ['src/b.ts#run']);
        assert.ok(r.ambiguous.some((d) => d.text === 'run' && d.file === 'docs/guide.md'));
        const a = await ws.docs('src/a.ts#run');
        assert.equal(a.total, 0, 'the bare `run` is never guessed');
    });

    it('a file query finds links (anchors stripped), code spans naming it, and mentions of its symbols', async () => {
        const { ws } = await setup();
        const r = await ws.docs('src/registry.ts');
        assert.equal(r.file, true);
        const vias = r.docs.map((d) => `${d.line}:${d.via}:${d.target}`).sort();
        assert.deepEqual(vias, ['13:link:src/registry.ts', '5:code-span:src/registry.ts#Foo.bar', '5:code-span:src/registry.ts#registerSingleton']);
        const a = await ws.docs('src/a.ts');
        assert.deepEqual(a.docs.map((d) => [d.file, d.via, d.section]), [['README.md', 'code-span', 'Project']]);
        const g = await ws.docs('docs/guide.md');
        assert.deepEqual(g.docs.map((d) => [d.file, d.via]), [['README.md', 'link']]);
    });

    it('doc rows never count as callers', async () => {
        const { ws } = await setup();
        const r = await ws.callers('registerSingleton');
        assert.deepEqual(r.callers.map((c) => c.caller), ['src/a.ts#run']);
    });

    it('a broken link resolves once the file appears; a doc edit re-resolves it', async () => {
        const { ws, root } = await setup();
        fs.writeFileSync(path.join(root, 'src/later.ts'), 'export const later = 1;\n');
        await ws.sync();
        assert.deepEqual((await ws.docs('src/later.ts')).docs.map((d) => [d.file, d.line]), [['docs/guide.md', 13]]);
        fs.writeFileSync(path.join(root, 'docs/guide.md'), '# Guide\n\nNothing here.\n');
        await ws.sync();
        assert.equal((await ws.docs('registerSingleton')).total, 0);
    });

    it('impact lists the docs that name a changed symbol', async () => {
        const { ws } = await setup();
        const diff = '--- a/src/registry.ts\n+++ b/src/registry.ts\n@@ -1 +1 @@\n-x\n+export function registerSingleton(x: number) { return x; }\n';
        const r = await ws.impact({ diff });
        assert.equal(r.ok, true);
        assert.deepEqual(r.docFiles, ['docs/guide.md']);
        assert.ok(r.docs.some((d) => d.target === 'src/registry.ts#registerSingleton' && d.section === 'Guide > Setup'));
        assert.ok(r.docs.some((d) => d.target === 'src/registry.ts' && d.via === 'link'), 'a link to the changed file');
    });
});
