'use strict';
// Builds of the content indexes over a store that already has rows: every text is read about once (okdb parks a
// build while the resolver reads), the open is not blocked, and an interrupted build comes back by itself. Asserted on
// READ COUNTS and gates, never on time. The trigram cases need an okdb whose builds park (`buildParks`); `symbols` →
// `full` runs on any (an earlier okdb re-reads files, as okcode 1.1.0 did: only its result is checked there).
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawn } = require('child_process');
const OKDB = require('@kedem/okdb');
const oc = require('../lib/okcode');
const { openWorkspace } = require('../lib/workspace');

const N = 1600;
const tmp = [];
after(() => { for (const d of tmp) fs.rmSync(d, { recursive: true, force: true }); });

function corpus(n = N) {
    const base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-ftsb-'));
    tmp.push(base);
    const root = path.join(base, 'src');
    for (let i = 0; i < n; i++) {
        const d = path.join(root, `d${i % 40}`);
        if (i < 40) fs.mkdirSync(d, { recursive: true });
        fs.writeFileSync(path.join(d, `f${i}.js`), `// file number ${i}\nexport function handler_${i}(request) {\n    return "payload_${i % 7}_" + request.identifier;\n}\n${'const filler = [1, 2, 3].map((x) => x * x);\n'.repeat(i % 30)}`);
    }
    return { base, root, store: path.join(base, 'okdb') };
}

// A host facade over localFs that counts reads per file; `gate` (a promise) holds back reads of many files.
function counting(root, ctl = {}) {
    const inner = oc.access.localFs(root);
    const per = new Map();
    const acc = {
        kind: 'localFs', root: inner.root, dialect: inner.dialect,
        list: (o) => inner.list(o), stat: (p, o) => inner.stat(p, o), commit: (...a) => inner.commit(...a),
        read: async (p) => {
            for (const x of p) per.set(x, (per.get(x) || 0) + 1);
            if (p.length > 1) ctl.batches = (ctl.batches || 0) + 1;
            if (ctl.fail && ctl.fail-- > 0 && p.length > 1) throw new Error('facade down');
            if (ctl.failUntil && Date.now() < ctl.failUntil && p.length > 1) { ctl.failedCalls = (ctl.failedCalls || 0) + 1; throw new Error('facade down'); }
            // the first batch is read now and delivered only once released (a slow transfer)
            if (ctl.holdFirst && p.length > 1 && !ctl.held) { ctl.held = p; const r = await inner.read(p); await ctl.holdFirst; return r; }
            // the first batch waits before it is read
            if (ctl.holdBefore && p.length > 1 && !ctl.held) { ctl.held = p; await ctl.holdBefore; }
            if (ctl.gate && p.length > 1) await ctl.gate;
            if (ctl.slow && p.length > 1) await new Promise((r) => setTimeout(r, ctl.slow));
            return ctl.omit ? inner.read(p.filter((x) => !ctl.omit.test(x))) : inner.read(p);
        },
    };
    const sum = () => ({ total: [...per.values()].reduce((a, b) => a + b, 0), max: Math.max(0, ...per.values()), distinct: per.size });
    return { acc, per, sum };
}

async function open(c, ctl, o = {}) {
    const db = new OKDB(c.store, { auth: { open: true } });
    await db.open();
    const warns = [];
    const m = await oc.open({ db, log: { warn: (x) => warns.push(String(x)) } });
    const f = counting(c.root, ctl);
    const ws = await m.addWorkspace('w', { access: f.acc, ...o });
    const list = () => db.fts.list('files', ws.store.envName);
    const tri = () => list().find((x) => x.name === 'tri');
    const state = async () => (await m.status('w')).workspaces[0].fts.trigram || {};
    const close = async () => { await m.close(); await db.close(); };
    return { db, m, ws, ...f, list, tri, state, warns, close };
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
async function sameAsScan(ws, s, via = {}) {
    for (const [q, o] of QUERIES) {
        const r = await ws.grep(q, { ...G, ...o, timing: true });
        via[r.via] = (via[r.via] || 0) + 1;
        assert.equal(key(r), key(await s.grep(q, { ...G, ...o })), `${q} via ${r.via}`);
        if (r.via !== 'trigram') assert.ok(!r.timing.trigram || r.timing.trigram.used !== true, 'timing must not claim trigram narrowing');
    }
    return via;
}
const readOnce = (f, what) => {
    const s = f.sum();
    assert.ok(s.max <= 2, `${what}: a file was read ${s.max} times`);
    assert.ok(s.total <= N * 1.1 + 20, `${what}: ${s.total} reads of ${N} files`);
};

let trigrams = null;
const parks = (db) => { try { return db.fts.capabilities().buildParks === true; } catch { return false; } };
// A store as an okcode without trigram indexes left it: full text READY, no `tri`.
async function upgraded(c = corpus()) {
    const a = await open(c);
    await a.ws.flush();
    trigrams = !!a.tri();
    if (trigrams) a.db.fts.drop('files', 'tri', a.ws.store.envName);
    await a.close();
    return c;
}

describe('content index builds over an existing store', () => {
    it('symbols → full: every file is read about once (the resolver livelock)', { timeout: 240000 }, async () => {
        const c = corpus();
        const a = await open(c, {}, { fts: 'symbols' });
        await a.ws.flush();
        await a.close();
        const b = await open(c, {}, { fts: 'full' });
        try {
            // built in the background (no longer at the open); an explicit flush waits for it
            await b.ws.flush();
            assert.equal(b.list().find((x) => x.name === 'text').status, 'ready', 'waited for by flush()');
            if (!['unsupported', undefined].includes((await b.state()).status)) await until(() => b.ws.store.contentTri, 'tri ready');
            // text and tri each read the corpus once (an okdb that does not park re-reads: not counted there)
            const s = b.sum();
            if (parks(b.db)) assert.ok(s.max <= 3, `a file was read ${s.max} times`);
            if (parks(b.db)) assert.ok(s.total <= N * 2.1 + 20, `${s.total} reads of ${N} files`);
            await sameAsScan(b.ws, await scanOf(c.root));
        } finally { await b.close(); }
    });

    it('an upgraded store: each file is read once', { timeout: 240000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        const b = await open(c);
        try {
            await until(() => b.tri() && b.tri().status === 'ready' && b.ws.store.contentTri, 'tri ready', 150000);
            readOnce(b, 'upgrade');
        } finally { await b.close(); }
    });

    it('an upgraded store: the open is not blocked, each file is read once, `text` is untouched, greps stay right', { timeout: 240000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        let release;
        const ctl = { gate: new Promise((r) => { release = r; }) };
        const b = await open(c, ctl); // resolves although no batch read is answered
        try {
            const text0 = b.list().find((x) => x.name === 'text');
            assert.equal(text0.status, 'ready');
            assert.equal(b.ws.store.contentTri, false);
            await until(async () => (await b.state()).status === 'building', 'building shows');
            assert.equal((await b.state()).kind, 'trigram');
            release();
            await until(() => b.ws.store.contentTri, 'tri ready');
            readOnce(b, 'upgrade');
            const text1 = b.list().find((x) => x.name === 'text');
            assert.deepEqual([text1.status, text1.created, text1.updated], ['ready', text0.created, text0.updated], '`text` was not rebuilt');
            assert.equal((await b.state()).status, 'ready');
            const via = await sameAsScan(b.ws, await scanOf(c.root));
            assert.ok(via.trigram >= 4, JSON.stringify(via));
            assert.deepEqual(b.warns, []);
        } finally { await b.close(); }
    });

    it('greps and edits during a build equal a scan; changed files cost bounded extra reads', { timeout: 240000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        const b = await open(c, { slow: 60 });
        try {
            let edits = 0;
            const viaDuring = {};
            await until(() => b.m.status('w').then((s) => s.workspaces[0].fts.trigram.status === 'building'), 'building');
            while (!b.ws.store.contentTri && edits < 25) {
                const f = path.join(c.root, `d${edits % 40}`, `f${edits}.js`);
                fs.appendFileSync(f, `\nconst edited_token = ${edits};\n`);
                if (edits % 5 === 4) fs.rmSync(path.join(c.root, `d${30 + (edits % 10)}`, `f${30 + (edits % 10)}.js`), { force: true });
                edits++;
                await b.ws.refresh({ force: true });
                const s = await scanOf(c.root);
                await sameAsScan(b.ws, s, viaDuring);
                await s.close();
            }
            assert.ok(edits > 0);
            await until(() => b.ws.store.contentTri, 'tri ready');
            await b.ws.refresh({ force: true });
            await sameAsScan(b.ws, await scanOf(c.root));
            // the build's own reads: one per text (a changed row is a new text)
            const st = b.sum();
            assert.ok([...b.per].filter(([f]) => /d3[5-9]\/f(7[5-9])\.js/.test(f)).every(([, n]) => n <= 2 + edits), JSON.stringify(st));
        } finally { await b.close(); }
    });

    it('close during a build is clean, and the next open builds it', { timeout: 240000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        for (const phase of ['hung facade', 'slow facade', 'early']) {
            const ctl = phase === 'hung facade' ? { gate: new Promise(() => {}) } : phase === 'slow facade' ? { slow: 400 } : {};
            const a = await open(c, ctl);
            if (phase !== 'early') await until(async () => (await a.state()).status === 'building', phase);
            await a.m.close(); // returns: the build is abandoned, a hung read is left behind
            assert.notEqual((await a.db.fts.list('files', a.ws.store.envName).find((x) => x.name === 'tri') || {}).building, true, `${phase}: still owned`);
            assert.equal(a.list().find((x) => x.name === 'text').status, 'ready');
            await a.db.close();
        }
        const b = await open(c);
        try {
            await until(() => b.ws.store.contentTri, 'tri ready');
            await sameAsScan(b.ws, await scanOf(c.root));
        } finally { await b.close(); }
    });

    const CHILD = `
        const OKDB = require(${JSON.stringify(require.resolve('@kedem/okdb'))});
        const oc = require(${JSON.stringify(require.resolve('../lib/okcode'))});
        const [root, store, slow, act] = process.argv.slice(1);
        (async () => {
            const db = new OKDB(store, { auth: { open: true } });
            await db.open();
            const inner = oc.access.localFs(root);
            let n = 0;
            const acc = { kind: 'localFs', root: inner.root, dialect: inner.dialect, list: (o) => inner.list(o), stat: (p, o) => inner.stat(p, o),
                read: async (p) => { n += p.length; if (+slow && p.length > 1) await new Promise((r) => setTimeout(r, +slow)); return inner.read(p); } };
            const m = await oc.open({ db, log: { warn() {} } });
            const ws = await m.addWorkspace('w', { access: acc });
            if (act === 'hold') { console.log('OPEN'); setInterval(() => {}, 1000); return; }
            if (act.startsWith('edit:')) {
                require('fs').appendFileSync(require('path').join(root, act.slice(5)), '\\nconst secret_needle_77 = 1;\\n');
                await ws.refresh({ force: true }); await ws.flush(); await m.close(); await db.close(); console.log('DONE {}'); process.exit(0);
            }
            if (act === 'state') { console.log('STATE ' + JSON.stringify([(await m.status('w')).workspaces[0].fts.trigram, db.fts.list('files', ws.store.envName).map((x) => [x.name, x.status])])); setInterval(() => {}, 1000); return; }
            for (let i = 0; i < 1200 && !ws.store.contentTri; i++) await new Promise((r) => setTimeout(r, 50));
            const g = await ws.grep('handler_12', { caseSensitive: true, maxMatches: 100000, maxPerFile: 100000 });
            console.log('DONE ' + JSON.stringify({ tri: ws.store.contentTri, via: g.via, total: g.total, reads: n }));
            await m.close(); await db.close(); process.exit(0);
        })().catch((e) => { console.log('FAIL ' + e.stack); process.exit(1); });`;
    const kids = new Set();
    after(() => { for (const k of kids) k.kill('SIGKILL'); });
    function child(c, slow, act) {
        const k = spawn(process.execPath, ['-e', CHILD, c.root, c.store, String(slow), act], { stdio: ['ignore', 'pipe', 'ignore'] });
        kids.add(k);
        let out = '';
        k.stdout.on('data', (d) => { out += d; });
        const exit = new Promise((r) => k.on('exit', () => { kids.delete(k); r(); }));
        return { k, exit, out: () => out, line: (p) => until(() => (out.match(new RegExp(`^${p}.*$`, 'm')) || [])[0], p) };
    }
    const result = async (p) => JSON.parse((await p.line('DONE')).slice(5));

    it('a late read of an abandoned build is never used for a file changed since', { timeout: 300000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        let release;
        const ctl = { holdFirst: new Promise((r) => { release = r; }) };
        process.env.OKCODE_FTS_STALL_MS = '1500';
        const b = await open(c, ctl);
        const has = async (rel) => ((await b.ws.store.searchContent('secret_needle_77', 50)) || []).some((h) => JSON.stringify(h).includes(rel));
        try {
            await until(() => b.warns.some((w) => /no progress/.test(w)), 'the build gave up while a read hangs');
            delete process.env.OKCODE_FTS_STALL_MS;
            const rel = ctl.held[0]; // in the hung batch: its old text is about to be delivered
            const p = child(c, 0, `edit:${rel}`); // another process edits it: this one's caches never see the new text
            await result(p);
            await p.exit;
            release(); // the old text arrives
            // the change is indexed here or by the peer (whoever drains): with the new text, never the old one
            const t0 = Date.now();
            await until(async () => (await has(rel)) || Date.now() - t0 > 10000, 'indexed');
            assert.ok(await has(rel), 'the word index has the new text');
            await b.m.reset('w', { scope: 'fts' }); // rebuilds both content indexes: the same first batch is asked again
            await until(() => b.ws.store.contentTri, 'ready');
            assert.ok(await has(rel), 'the rebuilt word index has the new text');
            const s = await scanOf(c.root);
            const q = ['secret_needle_77', { ...G, caseSensitive: true }];
            assert.equal(key(await b.ws.grep(...q)), key(await s.grep(...q)));
            await sameAsScan(b.ws, s);
        } finally { delete process.env.OKCODE_FTS_STALL_MS; release(); await b.close(); }
    });

    it('kill -9 at any point of a build: the next open rebuilds it by itself', { timeout: 240000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        for (const ms of [0, 700, 1500]) {
            const p = child(c, ms === 700 ? 200 : 0, 'hold');
            await p.line('OPEN');
            await new Promise((r) => setTimeout(r, ms));
            p.k.kill('SIGKILL');
            await p.exit;
            const b = await open(c);
            try {
                await until(() => b.ws.store.contentTri, `ready after a kill at ${ms}`);
                readOnce(b, `after a kill at ${ms}`);
                await sameAsScan(b.ws, await scanOf(c.root));
            } finally {
                b.db.fts.drop('files', 'tri', b.ws.store.envName);
                await b.close();
            }
        }
    });

    it('a `tri` in error or resetting is rebuilt by the next open', { timeout: 240000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        for (const how of ['ensure', 'reset']) {
            // an okdb process with no resolver: its build of `tri` does not finish (error, or left for a process that has one)
            const db = new OKDB(c.store, { auth: { open: true } });
            await db.open();
            const env = db.listEnvironments ? db.listEnvironments().map((e) => e.name || e).find((e) => /okcode_w/.test(e)) : 'okcode_w';
            if (how === 'ensure') await Promise.resolve(db.fts.ensure('files', 'tri', { kind: 'trigram', fields: ['content'] }, env || 'okcode_w')).catch(() => {});
            else await Promise.resolve(db.fts.reset('files', 'tri', true, env || 'okcode_w')).catch(() => {});
            assert.notEqual(db.fts.list('files', env || 'okcode_w').find((x) => x.name === 'tri').status, 'ready');
            await db.close();
            const b = await open(c);
            try {
                await until(() => b.ws.store.contentTri, `ready after ${how}`);
                readOnce(b, how);
                await sameAsScan(b.ws, await scanOf(c.root));
            } finally { await b.close(); }
        }
    });

    it('a facade read that fails during the build is read again, never indexed as empty', { timeout: 240000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        const b = await open(c, { fail: 6 });
        try {
            await until(() => b.ws.store.contentTri, 'ready');
            const reads = b.sum().total; // before the greps read their candidates
            assert.ok(reads <= N * 1.1 + 6 * 128 + 20, `${reads} reads`);
            const via = await sameAsScan(b.ws, await scanOf(c.root));
            assert.ok(via.trigram >= 4, JSON.stringify(via));
            const g = await b.ws.grep('handler_12', { ...G, caseSensitive: true, timing: true });
            assert.equal(g.timing.trigram.unvouched, 0, 'every file was read for the index');
        } finally { await b.close(); }
    });

    it('failing reads back off: no hot re-reads, the build completes with every file read', { timeout: 240000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        const ctl = { failUntil: Date.now() + 4000 };
        const b = await open(c, ctl);
        try {
            await until(() => b.ws.store.contentTri, 'ready');
            // 50 ms doubling: ~7 attempts in 4 s (each okdb chunk is its own call; without the backoff: hundreds)
            assert.ok(ctl.failedCalls >= 1 && ctl.failedCalls <= 25, `${ctl.failedCalls} failed batch reads`);
            const g = await b.ws.grep('handler_12', { ...G, caseSensitive: true, timing: true });
            assert.equal(g.timing.trigram.unvouched, 0);
            await sameAsScan(b.ws, await scanOf(c.root));
        } finally { await b.close(); }
    });

    it('a file unreadable during the build is never vouched as empty; the build completes', { timeout: 240000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        let release;
        const ctl = { holdBefore: new Promise((r) => { release = r; }) };
        const b = await open(c, ctl); // the rows are written; the build's first batch read waits
        const [later, never] = await until(() => ctl.held && ctl.held.slice(0, 2), 'the first batch');
        try {
            for (const f of [later, never]) fs.chmodSync(path.join(c.root, f), 0); // the facade leaves them out
            release();
            await until(() => b.ws.store.contentTri, 'ready although two files cannot be read');
            fs.chmodSync(path.join(c.root, later), 0o644); // same size and mtime: nothing tells the workspace it changed
            const q = (`handler_${later.match(/f(\d+)\.js/)[1]}(`);
            const g = await b.ws.grep(q, { ...G, caseSensitive: true, timing: true });
            assert.deepEqual(g.matches.map((m) => m.file), [later], JSON.stringify(g.timing.trigram));
            assert.ok(g.timing.trigram.unvouched >= 1, 'left unvouched, not indexed as empty');
            await sameAsScan(b.ws, await scanOf(c.root));
        } finally { fs.chmodSync(path.join(c.root, never), 0o644); release(); await b.close(); }
    });

    it('a file the WORD index could not be given stays a candidate of it, in this process and later ones', { timeout: 240000 }, async () => {
        const c = corpus(300);
        const a = await open(c, {}, { fts: 'symbols' });
        await a.ws.flush();
        await a.close();
        const o = { fts: 'full', options: { trigram: false } };
        const ctl = { omit: /d12\/f12\.js$/ };
        const b = await open(c, ctl, o); // builds `text` over the rows (in the background); the facade leaves one file out
        const q = ['handler_12(', { ...G, caseSensitive: true }];
        try {
            await b.ws.flush(); // waits for the build
            ctl.omit = null;
            assert.ok(b.ws.store.contentCandidates('.identifier;').has('d12/f12.js'));
            assert.deepEqual((await b.ws.grep('request.identifier;', { ...G, caseSensitive: true })).counts.length, 300);
        } finally { await b.close(); }
        const d = await open(c, {}, { ...o, options: { trigram: false, trustFresh: true } });
        try {
            assert.ok(d.ws.store.contentCandidates('.identifier;').has('d12/f12.js'), 'known to a later process');
            const s = await scanOf(c.root);
            assert.equal(key(await d.ws.grep(...q)), key(await s.grep(...q)));
            assert.equal(key(await d.ws.grep('.identifier;', G)), key(await s.grep('.identifier;', G)));
            // written anew: the word index has it, the mark goes
            fs.appendFileSync(path.join(c.root, 'd12/f12.js'), '\nconst marked_anew = 1;\n');
            await d.ws.refresh({ force: true });
            await d.ws.flush();
            assert.ok(d.ws.store.contentCandidates('.marked_anew ').has('d12/f12.js'));
        } finally { await d.close(); }
    });

    it('concurrent processes: one builds, opens during the build do no harm', { timeout: 240000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        const a = child(c, 100, 'done');
        await new Promise((r) => setTimeout(r, 900));
        const b = child(c, 0, 'done');
        const ra = await result(a);
        const rb = await result(b);
        await Promise.all([a.exit, b.exit]);
        assert.ok(ra.tri && rb.tri, JSON.stringify([ra, rb]));
        assert.deepEqual(ra.total, rb.total);
        assert.ok(ra.reads + rb.reads <= N * 1.2 + 40, `together ${ra.reads} + ${rb.reads} reads`);
        // opens that come and go while the index is being written (okdb's own open clears a half-built index)
        const d = await open(c);
        d.db.fts.drop('files', 'tri', d.ws.store.envName);
        await d.close();
        const w = child(c, 0, 'done');
        const churn = [];
        for (let i = 0; i < 4; i++) {
            const k = child(c, 0, 'state');
            churn.push(k);
            await Promise.race([k.line('STATE'), new Promise((r) => setTimeout(r, 4000))]);
            k.k.kill('SIGKILL');
            await k.exit;
        }
        const rw = await result(w);
        await w.exit;
        assert.equal(rw.tri, true);
        const e = await open(c);
        try {
            await until(() => e.ws.store.contentTri, 'ready');
            await sameAsScan(e.ws, await scanOf(c.root));
        } finally { await e.close(); }
    });

    it('okdb processes opening the store while the index is written (each clears it): never an index that misses files', { timeout: 240000 }, async (t) => {
        // long enough to index that several opens land inside
        const base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-ftsb-'));
        tmp.push(base);
        const c = { base, root: path.join(base, 'src'), store: path.join(base, 'okdb') };
        for (let i = 0; i < 400; i++) {
            if (i < 20) fs.mkdirSync(path.join(c.root, `d${i}`), { recursive: true });
            let x = i + 1;
            const words = Array.from({ length: 5000 }, () => ((x = (Math.imul(x, 1103515245) + 12345) >>> 0)).toString(36).slice(0, 3) + (i % 97).toString(36));
            fs.writeFileSync(path.join(c.root, `d${i % 20}`, `f${i}.txt`), `handler_${i}\n${words.join(' ').replace(/(.{90}) /g, '$1\n')}\n`);
        }
        await upgraded(c);
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        const PEER = `const OKDB = require(${JSON.stringify(require.resolve('@kedem/okdb'))}); (async () => { const db = new OKDB(process.argv[1], { auth: { open: true } }); await db.open(); await db.close(); process.exit(0); })().catch(() => process.exit(1));`;
        const b = await open(c);
        const fresh = async () => {
            await until(() => b.ws.store.contentTri, 'ready');
            const s = await scanOf(c.root);
            await sameAsScan(b.ws, s);
            await s.close();
        };
        try {
            await until(async () => ['ready', 'building'].includes((await b.state()).status), 'building');
            for (let i = 0; i < 4; i++) {
                const k = spawn(process.execPath, ['-e', PEER, c.store], { stdio: 'ignore' });
                kids.add(k);
                await new Promise((r) => k.on('exit', r));
                kids.delete(k);
            }
            await until(() => b.ws.store.contentTri, 'ready');
            const reads = b.sum().total; // before the greps below read their candidates
            await fresh();
            assert.equal(b.tri().config.kind, 'trigram');
            assert.ok(reads <= 400 * 1.2 + 20, `${reads} reads: a cleared index must not re-read`);
            assert.deepEqual(b.warns, []);
        } finally { await b.close(); }
        const d = await open(c); // and what it left is sound for the next process
        try {
            await until(() => d.ws.store.contentTri, 'ready after');
            const g = await d.ws.grep('handler_3', { ...G, caseSensitive: true });
            const s = await scanOf(c.root);
            assert.equal(key(g), key(await s.grep('handler_3', { ...G, caseSensitive: true })));
        } finally { await d.close(); }
    });

    it('an empty word index named `tri` (a raced drop) is never asked and is replaced', { timeout: 120000 }, async (t) => {
        const c = await upgraded();
        if (!trigrams) return t.skip('this okdb has no trigram indexes');
        const db = new OKDB(c.store, { auth: { open: true } });
        await db.open();
        await db.fts.ensure('files', 'tri', { fields: ['no_such_field'] }, 'okcode_w');
        assert.equal(db.fts.list('files', 'okcode_w').find((x) => x.name === 'tri').status, 'ready');
        await db.close();
        const b = await open(c);
        try {
            const s = await scanOf(c.root);
            await sameAsScan(b.ws, s); // at once, while it is still there
            await until(() => b.ws.store.contentTri, 'replaced');
            assert.equal(b.tri().config.kind, 'trigram');
            await sameAsScan(b.ws, s);
        } finally { await b.close(); }
    });
});
