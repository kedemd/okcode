#!/usr/bin/env node
'use strict';
// grep latency per configuration over realistic agent queries (based on grep-narrow.js).
// A brain-like facade: stat/read/list local, filesContaining through okcode's REAL bash shell facade.
// The corpus is indexed at full speed (no latency); only after refresh+flush does every facade call cost
// --latency ms. Each query runs --reps times; the median is kept. Results (incl. the full hit lists for
// the soundness check) go to --out as JSON.
//   OKCODE_NATIVE_BINARY=... node scripts/bench/grep-experiment.js --root DIR --corpus NAME --config X
//       [--options '{"trustFresh":true}'] [--latency 5] [--reps 3] [--kinds regex,phrase] --out FILE.json
const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');
const OKDB = require('@kedem/okdb');
const { openWorkspace } = require('../../lib/workspace');
const { openStore } = require('../../lib/store');
const { localFs, shell } = require('../../lib/access');

const arg = (k, d) => { const i = process.argv.indexOf(`--${k}`); return i < 0 ? d : process.argv[i + 1]; };
const root = path.resolve(arg('root', '.'));
const corpus = arg('corpus', path.basename(root));
const config = arg('config', '?');
const options = JSON.parse(arg('options', '{}'));
const LATENCY = Number(arg('latency', 5));
const REPS = Number(arg('reps', 3));
const outFile = arg('out');
const dbBase = arg('db-dir', require('os').tmpdir());
// --db PATH: a persistent store (kept); --cold: reopen it (a process restart) and time open → first grep.
const dbKeep = arg('db');
const cold = process.argv.includes('--cold');
let LAT = 0; // full speed while indexing
const sleep = (ms) => (ms ? new Promise((r) => setTimeout(r, ms)) : null);
// --kinds a,b: only the queries of those kinds (e.g. regex,phrase)
const kinds = arg('kinds') ? new Set(arg('kinds').split(',')) : null;
const queries = (JSON.parse(fs.readFileSync(path.join(__dirname, 'grep-queries.json'), 'utf8'))[corpus] || null)?.filter((q) => !kinds || kinds.has(q[0]));
if (!queries) throw new Error(`no queries for ${corpus}`);

(async () => {
    const inner = localFs(root);
    const target = shell({ root, dialect: 'bash', run: async (script, stdin) => {
        const r = spawnSync('bash', ['--noprofile', '--norc', '-c', script], { input: stdin, maxBuffer: 256 << 20 });
        if (r.status !== 0) throw new Error(String(r.stderr));
        return String(r.stdout);
    } });
    // Only what the repo tracks (a real brain workspace is git/ignore-aware): `git ls-files`.
    const gl = spawnSync('git', ['-C', root, 'ls-files', '-z'], { maxBuffer: 256 << 20 });
    const tracked = gl.status === 0 ? new Set(String(gl.stdout).split('\0').filter(Boolean)) : null;
    const calls = {};
    const bump = (m, n) => { const c = (calls[m] ||= { calls: 0, paths: 0 }); c.calls++; c.paths += n; };
    const access = {
        kind: 'brain', root: null,
        list: async (o) => {
            await sleep(LAT);
            bump('list', 0);
            const rows = await inner.list(o);
            return tracked ? rows.filter((r) => tracked.has(r.path)) : rows;
        },
        stat: async (p, o) => (await sleep(LAT), bump('stat', p.length), inner.stat(p, o)),
        read: async (p) => (await sleep(LAT), bump('read', p.length), inner.read(p)),
        commit: (...a) => inner.commit(...a),
        filesContaining: async (p, t, o) => (await sleep(LAT), bump('filesContaining', p.length), target.filesContaining(p, t, o)),
    };
    const tStart = process.hrtime.bigint();
    const since = () => Number(process.hrtime.bigint() - tStart) / 1e6;
    const base = dbKeep ? path.resolve(dbKeep) : fs.mkdtempSync(path.join(dbBase, 'okcode-exp-db-'));
    const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
    await db.open();
    const store = await openStore({ db, id: 'x', access });
    const ws = await openWorkspace({ id: 'x', access, store, options });
    if (cold) {
        // index already built: open → first grep (no refresh; trustFresh) and open → refresh → grep
        const opened = since();
        const [kind, pattern, opts] = queries[0];
        const r1 = await ws.grep(pattern, { ...opts, timing: true });
        const first = since();
        await ws.refresh();
        const refreshed = since();
        const r2 = await ws.grep(pattern, { ...opts, timing: true });
        const second = since();
        const out = { corpus, config, options, cold: true, contentTri: !!store.contentTri, openMs: opened, firstGrepMs: first - opened, openToFirstGrepMs: first,
            refreshMs: refreshed - first, grepAfterRefreshMs: second - refreshed, query: [kind, pattern, opts], via1: r1.via, cand1: r1.candidates, via2: r2.via, total: r1.total };
        console.error(JSON.stringify(out));
        if (outFile) fs.writeFileSync(outFile, JSON.stringify(out, null, 1));
        await ws.close();
        await db.close();
        return;
    }
    const t0 = Date.now();
    await ws.refresh();
    const refreshMs = Date.now() - t0;
    await ws.flush();
    const indexMs = Date.now() - t0;
    const indexed = (await ws.glob('**/*', { limit: 1 })).total;
    console.error(`${corpus}/${config}: tracked ${tracked ? tracked.size : '-'} indexed files ${indexed}`);
    console.error(`${corpus}/${config}: refresh ${refreshMs} ms, +flush ${indexMs} ms`);
    const du = (p) => Number(String(spawnSync('du', ['-sb', p]).stdout).split('\t')[0]);
    const dbBytes = du(path.join(base, 'okdb'));
    const ftsList = db.fts.list('files', store.envName).map((x) => ({ name: x.name, status: x.status, kind: x.config && x.config.kind, sizeBytes: x.sizeBytes }));
    console.error(`${corpus}/${config}: db ${(dbBytes / 2 ** 20).toFixed(1)} MiB, contentTri ${!!store.contentTri} ${JSON.stringify(ftsList)}`);
    await ws.grep('zz-warm-up-zz', {});
    LAT = LATENCY;
    await ws.grep('zz-warm-up-zz', {});
    const rows = [];
    let trigram = null;
    for (const [kind, pattern, opts] of queries) {
        const runs = [];
        let last;
        let lastCalls;
        for (let i = 0; i < REPS; i++) {
            for (const k of Object.keys(calls)) delete calls[k];
            const s = process.hrtime.bigint();
            last = await ws.grep(pattern, { ...opts, timing: true });
            runs.push(Number(process.hrtime.bigint() - s) / 1e6);
            lastCalls = JSON.parse(JSON.stringify(calls));
        }
        runs.sort((a, b) => a - b);
        const ms = runs[Math.floor(runs.length / 2)];
        if (last.timing && last.timing.trigram) trigram = last.timing.trigram;
        const t = last.timing || {};
        rows.push({
            kind, pattern, opts, ms, runs, via: last.via, tri: t.trigram, candidates: last.candidates, searched: last.searched,
            total: last.total, calls: lastCalls,
            narrowMs: t.narrowMs, readMs: t.readMs, matchMs: t.countMatchMs, bytesMatched: t.bytesMatched,
            hits: {
                counts: (last.counts || []).map((c) => [c.file, c.count]),
                matches: (last.matches || []).map((m) => [m.file, m.line, m.col, m.text, m.before, m.after]),
            },
        });
        console.error(`${kind.padEnd(8)} ${JSON.stringify(pattern).padEnd(40)} ${ms.toFixed(1).padStart(8)} ms  via ${last.via} cand ${last.candidates} ${JSON.stringify(last.total)} ${JSON.stringify(lastCalls)}`);
    }
    const mem = process.memoryUsage();
    if (outFile) fs.writeFileSync(outFile, JSON.stringify({ corpus, config, options, latency: LATENCY, refreshMs, indexMs, dbBytes, ftsList, contentTri: !!store.contentTri, tracked: tracked && tracked.size, indexedFiles: indexed, trigram, rss: mem.rss, rows }, null, 1));
    await ws.close();
    await db.close();
    if (!dbKeep) fs.rmSync(base, { recursive: true, force: true });
})().catch((e) => { console.error(e); process.exit(1); });
