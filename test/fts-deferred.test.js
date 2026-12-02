'use strict';
// A FRESH store over the native local filesystem registers neither content index during its initial scan: both are
// built once the scan is written (one bulk build, not file by file). Meanwhile grep scans (results identical to a full
// scan throughout), find/ask say the content eye was skipped and status says building; an explicit sync()/flush()
// waits for the build; an edit during the build is in the indexes afterwards; a build killed with -9 comes back at the
// next open. A remote (JS) facade keeps the live path. OKCODE_FTS_STEP_MS slows the build down so that writes and
// kills land inside it (asserted on states, never on time).
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawn, spawnSync } = require('child_process');
const OKDB = require('@kedem/okdb');
const oc = require('../lib/okcode');
const { openWorkspace } = require('../lib/workspace');

const tmp = [];
after(() => { for (const d of tmp) fs.rmSync(d, { recursive: true, force: true }); });

function corpus(n = 600) {
    const base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-ftsd-'));
    tmp.push(base);
    const root = path.join(base, 'src');
    for (let i = 0; i < n; i++) {
        const d = path.join(root, `d${i % 40}`);
        if (i < 40) fs.mkdirSync(d, { recursive: true });
        fs.writeFileSync(path.join(d, `f${i}.js`), `// file number ${i}\nexport function handler_${i}(request) {\n    return "payload_${i % 7}_" + request.identifier;\n}\n${'const filler = [1, 2, 3].map((x) => x * x);\n'.repeat(i % 30)}`);
    }
    return { base, root, store: path.join(base, 'okdb') };
}

async function open(c, access) {
    const db = new OKDB(c.store, { auth: { open: true } });
    await db.open();
    const warns = [];
    const m = await oc.open({ db, log: { warn: (x) => warns.push(String(x)) } });
    // (a small corpus: the trigram index only with trigram: true — 'auto' builds it from 10k files / 100 MB)
    const ws = await m.addWorkspace('w', { access: access || oc.access.localFs(c.root), options: { trigram: true } });
    const list = () => db.fts.list('files', ws.store.envName);
    const entry = (name) => list().find((x) => x.name === name);
    const fts = async () => (await m.status('w')).workspaces[0].fts;
    const close = async () => { await m.close(); await db.close(); };
    return { db, m, ws, list, entry, fts, warns, close };
}

async function until(fn, what, ms = 90000) {
    const end = Date.now() + ms;
    for (;;) {
        const v = await fn();
        if (v) return v;
        if (Date.now() > end) throw new Error(`gave up waiting: ${what}`);
        await new Promise((r) => setTimeout(r, 25));
    }
}

const G = { maxMatches: 100000, maxPerFile: 100000 };
const key = (r) => JSON.stringify([r.total, r.matches.map((x) => `${x.file}:${x.line}:${x.col}`)]);
const QUERIES = [['handler_12', { caseSensitive: true }], ['PAYLOAD_3', {}], ['request\\.ident\\w+', { regex: true }], ['edited_token', {}], ['fi.ler', { regex: true }], ['zz_absent_zz', {}]];
async function scanOf(root) {
    const s = await openWorkspace({ id: 's', access: oc.access.localFs(root) });
    await s.refresh({ force: true });
    return s;
}
async function sameAsScan(ws, root, via = {}) {
    const s = await scanOf(root);
    try {
        for (const [q, o] of QUERIES) {
            const r = await ws.grep(q, { ...G, ...o });
            via[r.via] = (via[r.via] || 0) + 1;
            assert.equal(key(r), key(await s.grep(q, { ...G, ...o })), `${q} via ${r.via}`);
        }
    } finally { await s.close?.(); }
    return via;
}
const ready = (e) => !!e && e.status === 'ready';

describe('content indexes of a fresh local store: built after the initial scan', () => {
    it('none during the scan; built after it; grep = scan throughout; an edit during the build is indexed; sync waits', { timeout: 240000 }, async () => {
        const c = corpus(3000); // big enough for a build of several steps (a small one is done inside okdb's ensure)
        process.env.OKCODE_FTS_STEP_MS = '1500'; // read when a build starts: a pause after each of its steps
        // okdb's build slice (default 50 ms) holds this whole corpus on a fast, quiet machine: the build was READY before
        // the edit; 10 ms gives it several steps (1 ms: hundreds, each paused above)
        process.env.OKDB_FTS_BUILD_SLICE_MS = '10';
        const a = await open(c);
        try {
            // the open (addWorkspace's walk) is done and written; the indexes are being built in the background
            assert.equal(ready(a.entry('text')), false, 'not built during the scan');
            // an edit while the build runs (`text` registered, not READY)
            await until(() => a.entry('text'), 'the build registered `text`');
            assert.equal(ready(a.entry('text')), false, 'the edit lands during the build');
            fs.appendFileSync(path.join(c.root, 'd3/f3.js'), '\nconst edited_token = 1;\n');
            fs.writeFileSync(path.join(c.root, 'd5/new_file.js'), 'export const edited_token_two = 2;\n');
            await a.ws.refresh({ force: true });
            assert.equal(ready(a.entry('text')), false, 'the edit was written during the build');
            delete process.env.OKCODE_FTS_STEP_MS; // (read by each build when it starts: `tri`'s may still pause)
            // meanwhile (the readiness sampled AFTER each answer: it only ever turns true)
            const st = await a.fts();
            assert.equal(st.mode, 'full');
            const symReady = () => a.db.fts.list('symbols', a.ws.store.envName).some((x) => x.name === 'text' && x.status === 'ready');
            if (!symReady()) assert.equal(st.symbols.status, 'building', JSON.stringify(st));
            if (!ready(a.entry('text'))) assert.equal(st.files.status, 'building', JSON.stringify(st));
            if (!ready(a.entry('tri'))) assert.equal(st.trigram.status, 'building', JSON.stringify(st));
            const f = await a.ws.find('payload_3');
            if (!ready(a.entry('text'))) assert.deepEqual([f.contentEyeSkipped, f.contentIndex], [true, 'building'], 'find says the content eye was skipped');
            if (!symReady()) assert.equal(f.symbolIndex, 'building', 'find says the symbol index is not there yet');
            const cc = a.ws.store.contentCandidates('payload_3');
            if (!ready(a.entry('text'))) assert.equal(cc, null, 'the word index is not asked before it is READY');
            await sameAsScan(a.ws, c.root);
            // the explicit sync waits for the build: read-your-writes
            await a.ws.sync();
            assert.ok(ready(a.entry('text')) && ready(a.entry('tri')), JSON.stringify(a.list()));
            const st2 = await a.fts();
            assert.deepEqual([st2.symbols.status, st2.files.status, st2.trigram.status], ['ready', 'ready', 'ready']);
            // the symbol index answers (a prose word only its doc/signature holds)
            assert.ok(symReady());
            // (a file of this corpus parses only with at most one `filler` line: i % 30 <= 1)
            const fh = await a.ws.find('handler_31');
            assert.ok(fh.some((h) => h.file === 'd31/f31.js' && h.name === 'handler_31' && h.via === 'fts'), JSON.stringify(fh.slice(0, 4).map((h) => [h.file, h.name, h.via, h.score])));
            assert.ok(a.ws.store.contentTri);
            assert.ok(a.ws.store.contentCandidates('edited_token').has('d3/f3.js'), 'the edit is in the word index');
            assert.ok(a.ws.store.contentCandidates('edited_token_two').has('d5/new_file.js'), 'the new file is in the word index');
            const g = await a.ws.grep('edited_token', { ...G, caseSensitive: true });
            assert.deepEqual(g.matches.map((x) => x.file).sort(), ['d3/f3.js', 'd5/new_file.js']);
            const f2 = await a.ws.find('edited_token');
            assert.ok(!f2.contentEyeSkipped, 'the content eye is back');
            assert.ok(f2.some((h) => h.file === 'd3/f3.js'), JSON.stringify(f2));
            const via = await sameAsScan(a.ws, c.root);
            assert.ok(via.trigram >= 1, JSON.stringify(via));
            assert.deepEqual(a.warns.filter((w) => /index/.test(w)), []);
        } finally { delete process.env.OKCODE_FTS_STEP_MS; delete process.env.OKDB_FTS_BUILD_SLICE_MS; await a.close(); }
    });

    it('flush() waits for the build too, and the next open finds both READY (nothing rebuilt)', { timeout: 240000 }, async () => {
        const c = corpus(300);
        const a = await open(c);
        await a.ws.flush();
        const t0 = a.entry('text');
        assert.ok(ready(t0) && ready(a.entry('tri')), JSON.stringify(a.list()));
        await a.close();
        const b = await open(c);
        try {
            const t1 = b.entry('text');
            assert.deepEqual([t1.status, t1.created], ['ready', t0.created], 'not rebuilt');
            assert.equal((await b.fts()).files.status, 'ready');
            await sameAsScan(b.ws, c.root);
        } finally { await b.close(); }
    });

    it('a remote (JS) facade keeps the live path: the indexes exist as soon as the open returns', { timeout: 240000 }, async () => {
        const c = corpus(200);
        const inner = oc.access.localFs(c.root);
        const acc = { kind: 'localFs', root: inner.root, dialect: inner.dialect, list: (o) => inner.list(o), stat: (p, o) => inner.stat(p, o), read: (p) => inner.read(p) };
        const a = await open(c, acc);
        try {
            assert.ok(a.entry('text'), 'registered at the open');
            await a.ws.flush();
            assert.ok(ready(a.entry('text')));
            await sameAsScan(a.ws, c.root);
        } finally { await a.close(); }
    });

    const CHILD = `
        const OKDB = require(${JSON.stringify(require.resolve('@kedem/okdb'))});
        const oc = require(${JSON.stringify(require.resolve('../lib/okcode'))});
        const [root, store] = process.argv.slice(1);
        (async () => {
            const db = new OKDB(store, { auth: { open: true } });
            await db.open();
            const m = await oc.open({ db, log: { warn() {} } });
            const ws = await m.addWorkspace('w', { access: oc.access.localFs(root), options: { trigram: true } });
            const has = () => db.fts.list('files', ws.store.envName).some((x) => x.name === 'text');
            for (let i = 0; i < 2000 && !has(); i++) await new Promise((r) => setTimeout(r, 5));
            console.log('BUILDING ' + JSON.stringify(db.fts.list('files', ws.store.envName).map((x) => [x.name, x.status])));
            setInterval(() => {}, 1000);
        })().catch((e) => { console.log('FAIL ' + e.stack); process.exit(1); });`;
    const kids = new Set();
    after(() => { for (const k of kids) k.kill('SIGKILL'); });
    function child(c) {
        const k = spawn(process.execPath, ['-e', CHILD, c.root, c.store], { stdio: ['ignore', 'pipe', 'ignore'], env: { ...process.env, OKCODE_FTS_STEP_MS: '150' } });
        kids.add(k);
        let out = '';
        k.stdout.on('data', (d) => { out += d; });
        const exit = new Promise((r) => k.on('exit', () => { kids.delete(k); r(); }));
        return { k, exit, line: (p) => until(() => (out.match(new RegExp(`^${p}.*$`, 'm')) || [])[0], p) };
    }

    it('kill -9 during the build: the next open rebuilds both, grep = scan meanwhile', { timeout: 300000 }, async () => {
        for (const ms of [0, 400, 1200]) {
            const c = corpus(400);
            const p = child(c);
            const line = await p.line('(BUILDING|FAIL)');
            assert.match(line, /^BUILDING/, line);
            await new Promise((r) => setTimeout(r, ms));
            p.k.kill('SIGKILL');
            await p.exit;
            const b = await open(c);
            try {
                await sameAsScan(b.ws, c.root);
                await b.ws.flush(); // waits for the rebuild
                assert.ok(ready(b.entry('text')) && ready(b.entry('tri')), `${ms}: ${JSON.stringify(b.list())}`);
                assert.ok(b.ws.store.contentCandidates('handler_12').has('d12/f12.js'));
                const via = await sameAsScan(b.ws, c.root);
                assert.ok(via.trigram >= 1, JSON.stringify(via));
            } finally { await b.close(); }
        }
    });
    it('CLI: kill -9 during the build; status says building; the next command rebuilds it before it answers', { timeout: 300000 }, async (t) => {
        const bin = process.env.OKCODE_CLI_BIN || path.join(__dirname, '..', 'native', 'linux-x64-gnu', 'okcode');
        if (!fs.existsSync(bin)) return t.skip(`no standalone binary (${bin})`);
        const c = corpus(3000);
        const cli = (...a) => spawnSync(bin, [...a, '--root', c.root, '--store', c.store, '--trigram', 'on'], { encoding: 'utf8', timeout: 120000 });
        const fts = () => {
            const r = cli('status', '--json');
            try { return JSON.parse(r.stdout).workspaces[0].fts; } catch { return null; }
        };
        const k = spawn(bin, ['sync', '--root', c.root, '--store', c.store, '--trigram', 'on'], { env: { ...process.env, OKCODE_FTS_STEP_MS: '3000' }, stdio: 'ignore' });
        kids.add(k);
        let gone = false;
        const exit = new Promise((r) => k.on('exit', () => { gone = true; kids.delete(k); r(); }));
        // `status` on a store where the workspace is not registered yet opens (and so indexes) it itself, with no
        // step pause: polled before `sync` registers it, it would build every index and leave `sync` nothing to do.
        // `workspaces` never indexes: poll it until `sync` has registered the workspace; `status` only reads after that.
        const registered = () => {
            const r = cli('workspaces', '--json');
            try { return JSON.parse(r.stdout).length > 0; } catch { return false; }
        };
        const alive = (v) => { if (gone) throw new Error('sync ended before the word index build was seen'); return v; };
        assert.ok(await until(() => alive(registered()), 'sync registers the workspace', 120000));
        // the word index's build is running (built after the symbol index)
        const live = (s) => s && s.files && s.files.status === 'building' && !s.files.reason;
        assert.ok(await until(() => alive(live(fts())), 'the build runs', 120000));
        k.kill('SIGKILL');
        await exit;
        const after = fts();
        const states = [after.symbols, after.files, after.trigram];
        // (one not registered yet is absent: the next open builds it too)
        assert.ok(states.every((x) => ['ready', 'building', 'absent'].includes(x.status)), JSON.stringify(after));
        assert.ok(states.some((x) => x.status === 'building' && /interrupted/.test(x.reason || '')), JSON.stringify(after));
        // a plain command rebuilds what was interrupted before it answers
        const f = cli('find', 'handler_31', '--json');
        assert.equal(f.status, 0, f.stderr);
        const hits = JSON.parse(f.stdout);
        assert.ok(!hits.contentEyeSkipped, f.stdout.slice(0, 300));
        const done = fts();
        assert.deepEqual([done.symbols.status, done.files.status, done.trigram.status], ['ready', 'ready', 'ready'], JSON.stringify(done));
        const g = cli('grep', 'handler_31(', '--json');
        assert.equal(JSON.parse(g.stdout).via, 'trigram', g.stdout.slice(0, 300));
    });
});
