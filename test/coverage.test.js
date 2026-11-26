'use strict';
// coverage (workspace/coverage.rs): what the index did not take, or took without symbols, and why —
// over a real store. A .ts with a syntax error is partial (parsed, error lines recorded at extract
// time and persisted), a broken .js failed, a .toml searchable-only, a binary and a .env opaque.

const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const OKDB = require('@kedem/okdb');
const { openWorkspace } = require('../lib/workspace');
const { openStore } = require('../lib/store');
const { localFs } = require('../lib/access');
const { createTools } = require('../lib/tools');
const { tmpRoot } = require('./fixtures/code-fixture');

const FILES = {
    'src/ok.ts': 'export function fine(x: number) { return x + 1; }\n',
    'src/broken.ts': 'export function a() { return 1; }\n\nfunction (\nexport const b = 2;\n',
    'src/bad.js': 'function {\n',
    'Cargo.toml': '[package]\nname = "x"\n',
    'img.bin': Buffer.from([0, 1, 2, 3, 0, 255, 0, 7]),
    '.env': 'TOKEN=secret\n',
};

describe('coverage', () => {
    const cleanups = [];
    after(async () => {
        for (const c of cleanups) await c().catch(() => {});
    });
    async function setup() {
        const { base, root } = tmpRoot('coverage');
        for (const [rel, text] of Object.entries(FILES)) {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        }
        const access = localFs(root);
        const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
        await db.open();
        const open = async () => {
            const st = await openStore({ db, id: 'cov', access });
            const ws = await openWorkspace({ id: 'cov', access, store: st });
            await ws.refresh();
            return ws;
        };
        const state = { ws: await open() };
        cleanups.push(async () => {
            await state.ws.close();
            await db.close();
            fs.rmSync(base, { recursive: true, force: true });
        });
        return { state, open, root };
    }
    const byFile = (r) => Object.fromEntries(r.files.map((f) => [f.file, f]));

    it('reports each file that is not fully parsed, with a state and a concrete reason', async () => {
        const { state, open } = await setup();
        const check = (r) => {
            assert.equal(r.totals.files, 6);
            assert.equal(r.totals.parsed, 2, 'ok.ts and broken.ts (recovered)');
            assert.equal(r.totals.partial, 1);
            assert.equal(r.totals.failed, 1);
            assert.equal(r.totals.searchableOnly, 1);
            assert.equal(r.totals.opaque, 2);
            assert.equal(r.totals.skipped, 0);
            const f = byFile(r);
            assert.equal(f['src/ok.ts'], undefined, 'a clean parse is not listed');
            assert.equal(f['src/broken.ts'].state, 'partial');
            assert.match(f['src/broken.ts'].reason, /^syntax errors at lines? \d/);
            assert.equal(f['src/bad.js'].state, 'failed');
            assert.match(f['src/bad.js'].reason, /^javascript parse failed: /);
            assert.equal(f['Cargo.toml'].state, 'searchable-only');
            assert.equal(f['Cargo.toml'].reason, 'no symbol extractor for toml');
            assert.equal(f['img.bin'].state, 'opaque');
            assert.equal(f['img.bin'].reason, 'binary');
            assert.equal(f['.env'].state, 'opaque');
            assert.match(f['.env'].reason, /^secret file/);
            assert.deepEqual(
                r.files.map((x) => x.state),
                ['failed', 'partial', 'searchable-only', 'opaque', 'opaque'],
                'failed and partial first',
            );
            const ts = r.byLang.find((l) => l.lang === 'typescript');
            assert.deepEqual(ts, { lang: 'typescript', files: 2, parsed: 2, failed: 0, searchableOnly: 0 });
        };
        check(await state.ws.coverage());

        // The syntax-error lines are persisted: a reopened workspace (rows from the store) agrees.
        await state.ws.close();
        state.ws = await open();
        check(await state.ws.coverage());
    });

    it('filters by dir and lang, and pages', async () => {
        const { state } = await setup();
        const ws = state.ws;
        const src = await ws.coverage({ dir: 'src' });
        assert.equal(src.totals.files, 3);
        assert.deepEqual(src.files.map((f) => f.file), ['src/bad.js', 'src/broken.ts']);
        const toml = await ws.coverage({ lang: 'toml' });
        assert.deepEqual(toml.files.map((f) => f.file), ['Cargo.toml']);
        const p1 = await ws.coverage({ limit: 2 });
        assert.equal(p1.files.length, 2);
        assert.equal(p1.total, 5);
        assert.equal(p1.truncated, true);
        const p2 = await ws.coverage({ limit: 2, offset: p1.next });
        assert.equal(p2.files[0].state, 'searchable-only');
    });

    it('code_map names failed and partial parses (the ones that can hide symbols), nothing else', async () => {
        const { state, root } = await setup();
        const tools = createTools({ workspace: async () => state.ws, workspaces: () => [{ id: 'cov', root }] });
        const out = await tools.render('code_map', {});
        assert.match(out, /coverage: 1 failed, 1 partial \(syntax errors\) of 6 files — symbols may be missing/);
        const line = out.split('\n').find((l) => l.startsWith('coverage:'));
        assert.doesNotMatch(line, /searchable only|opaque/);
    });
});
