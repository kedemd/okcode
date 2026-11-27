#!/usr/bin/env node
'use strict';
// Breakdown variant of grep-narrow.js: times store.contentCandidates alone and each stat call.
// Which narrowing should a warm grep use: the target's filesContaining over EVERY file, or the ready index?
// The facade mimics brain's: stat/read from a local facade, filesContaining through okcode's REAL bash shell facade
// (grep -lF over the paths on the "target"), each call + LAT ms (a transport + brain function call).
//   OKCODE_NATIVE_BINARY=... node scripts/bench/grep-narrow.js --root DIR [--latency 5]
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawnSync } = require('child_process');
const OKDB = require('@kedem/okdb');
const { openWorkspace } = require('../../lib/workspace');
const { openStore } = require('../../lib/store');
const { localFs, shell } = require('../../lib/access');

const arg = (k, d) => { const i = process.argv.indexOf(`--${k}`); return i < 0 ? d : process.argv[i + 1]; };
const root = path.resolve(arg('root', '.'));
const LAT = Number(arg('latency', 5));
const sleep = (ms) => (ms ? new Promise((r) => setTimeout(r, ms)) : null);

const T = [];
(async () => {
    const inner = localFs(root);
    const target = shell({ root, dialect: 'bash', run: async (script, stdin) => {
        const r = spawnSync('bash', ['--noprofile', '--norc', '-c', script], { input: stdin, maxBuffer: 64 << 20 });
        if (r.status !== 0) throw new Error(String(r.stderr));
        return String(r.stdout);
    } });
    const calls = {};
    const bump = (m, n) => { const c = (calls[m] ||= { calls: 0, paths: 0 }); c.calls++; c.paths += n; };
    const access = {
        kind: 'brain', root: null,
        list: async (o) => (await sleep(LAT), bump('list', 0), inner.list(o)),
        stat: async (p, o) => { await sleep(LAT); bump('stat', p.length); const s = process.hrtime.bigint(); const r = await inner.stat(p, o); T.push([p.length, +(Number(process.hrtime.bigint() - s) / 1e6).toFixed(1)]); return r; },
        read: async (p) => (await sleep(LAT), bump('read', p.length), inner.read(p)),
        commit: (...a) => inner.commit(...a),
        filesContaining: async (p, t, o) => (await sleep(LAT), bump('filesContaining', p.length), target.filesContaining(p, t, o)),
    };
    const base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-narrow-'));
    const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
    await db.open();
    const store = await openStore({ db, id: 'n', access });
    const ws = await openWorkspace({ id: 'n', access, store });
    const t0 = Date.now(); await ws.refresh(); console.error("refresh", Date.now() - t0, "ms"); await ws.flush(); console.error("flush", Date.now() - t0, "ms");
    console.log(`root ${root}  latency ${LAT} ms/call  native ${process.env.OKCODE_NATIVE_BINARY || 'packaged'}`);
    const out = [];
    for (const [name, pattern, opts] of [
        ['rare literal', 'containsMany', {}],
        ['common literal', 'require(', {}],
        ['phrase', 'workspace.contains', {}],
        ['ignoreCase word', 'okfacade', {}],
        ['regex', 'contains[M]any', { regex: true }],
    ]) {
        const runs = [];
        let last;
        for (let i = 0; i < 5; i++) {
            for (const k of Object.keys(calls)) delete calls[k];
            const s = process.hrtime.bigint();
            const c0 = process.hrtime.bigint();
            const cc = opts.regex ? null : store.contentCandidates(pattern);
            const cms = Number(process.hrtime.bigint() - c0) / 1e6;
            T.length = 0;
            const g0 = process.hrtime.bigint();
            last = await ws.grep(pattern, opts);
            const g = Number(process.hrtime.bigint() - g0) / 1e6;
            if (i === 4) console.error('BRK', name, 'contentCandidates', cms.toFixed(1), 'ms n=', cc && cc.length, '| grep', g.toFixed(1), 'ms | stats [paths, ms excl. latency]', JSON.stringify(T), '| keys', Object.keys(last).join(','));
            runs.push(Number(process.hrtime.bigint() - s) / 1e6);
        }
        console.error(name, runs.map(Math.round).join(" "));
        runs.sort((a, b) => a - b);
        out.push({ name, via: last.via, total: JSON.stringify(last.total), median_ms: Math.round(runs[2]), calls: JSON.stringify(calls) });
    }
    console.table(out);
    await ws.close();
    await db.close();
    fs.rmSync(base, { recursive: true, force: true });
})().catch((e) => { console.error(e); process.exit(1); });
