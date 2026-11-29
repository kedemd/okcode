'use strict';
// Child process for facade-concurrency.test.js (UV_THREADPOOL_SIZE is fixed at process start).
// argv[2] = JSON { n, facade: 'wrapped'|'slow', phases: [[op...], ...], close: bool }: each phase runs n
// concurrent calls of each of its ops (grep/find/read/edit/sync/ask), phases one after another. Prints one JSON line:
// { ok, failures, edits, tasksBefore, tasksPeak, tasksAfter, livePeak, workers, ms }.
const fs = require('fs');
const path = require('path');
const OKDB = require('@kedem/okdb');
const native = require('../../lib/native/native');
const { openWorkspace } = require('../../lib/workspace');
const { openStore } = require('../../lib/store');
const { localFs } = require('../../lib/access');

const cfg = JSON.parse(process.argv[2]);
// nativeThreads: absent in addons before the worker pool (lets this run against an older build)
const workers = () => (native.nativeThreads ? native.nativeThreads() : { live: 0, idle: 0, floor: 0 });
const tasks = () => fs.readdirSync('/proc/self/task').length;
// '# stage' lines (sync writes): where a hung child stopped
const stage = (s) => fs.writeSync(1, `# ${s}\n`);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// A host facade over localFs: plain JS methods (no native tag), so every workspace call reaches JS.
// 'slow' also awaits a timer and an fs.promises call (libuv pool work) before delegating.
function facadeOver(inner, slow) {
    const out = { ...inner };
    for (const m of ['list', 'stat', 'read', 'commit', 'lock', 'remove', 'exec']) {
        if (typeof inner[m] !== 'function') continue;
        out[m] = slow
            ? async (...a) => {
                  await sleep(2);
                  await fs.promises.stat(inner.root);
                  return inner[m](...a);
              }
            : (...a) => inner[m](...a);
    }
    return out;
}

(async () => {
    const base = fs.mkdtempSync(path.join(process.env.TMPDIR || '/tmp', 'okcode-fc-'));
    const root = path.join(base, 'root');
    fs.mkdirSync(path.join(root, 'lib'), { recursive: true });
    const F = 16;
    for (let i = 0; i < F; i++) fs.writeFileSync(path.join(root, 'lib', `f${i}.js`), `// helper number ${i}\nfunction hello${i}(x) {\n    return x + ${i};\n}\nmodule.exports = { hello${i} };\n`);
    const access = facadeOver(localFs(root), cfg.facade === 'slow');
    const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
    // a JS embedder (ask's query embedding is a JS round trip too); slow mode also awaits pool work
    db.embeddings.registerEmbedderFactory('fake', () => ({
        dims: 16,
        // async but never delayed: okdb answers EMBED_PENDING to a query whose embedding is not back yet,
        // and okcode's ask does not retry that (separate from the threading under test)
        embed: async (t) => {
            const v = new Float32Array(16);
            for (const w of String(t).split(/\W+/)) if (w) v[w.length % 16] += 1;
            v[0] += 1;
            return v;
        },
    }));
    await db.open();
    const profiles = cfg.phases.flat().includes('ask') ? [{ name: 'p', embedder: { type: 'fake', model: 'fake' }, dims: 16 }] : undefined;
    // fts 'symbols': no resolved content field. okdb's content resolver path stalls the JS thread with a JS
    // facade under load (a separate, pre-existing issue; see the commit message), not what this exercises.
    const store = await openStore({ db, id: 'fc', access, profiles, fts: cfg.fts || 'symbols' });
    const ws = await openWorkspace({ id: 'fc', access, store });
    await ws.refresh();
    await ws.flush();
    stage('opened');
    const tasksBefore = tasks();
    let edits = 0;
    const op = (name, i) => {
        const f = `lib/f${i % F}.js`;
        switch (name) {
            case 'grep':
                return ws.grep(`hello${i % F}`);
            case 'find':
                return ws.find(`hello${i % F}`);
            case 'read':
                return ws.read(f);
            case 'edit':
                // one edit per file: concurrent edits of the same file would (correctly) go stale
                if (i >= F) return ws.read(f);
                edits++;
                return ws.read(f).then((r) => ws.edit(`hello${i}`, `function hello${i}(x) {\n    return x - ${i};\n}`, { at: r.at }));
            case 'sync':
                return ws.sync();
            case 'ask':
                return ws.ask(`helper number ${i % F}`);
        }
        throw new Error(name);
    };
    let tasksPeak = tasksBefore;
    let livePeak = 0;
    const peak = setInterval(() => {
        tasksPeak = Math.max(tasksPeak, tasks());
        livePeak = Math.max(livePeak, workers().live);
    }, 5);
    const t0 = process.hrtime.bigint();
    const pending = {};
    const phase = (ops) => {
        const calls = [];
        for (const name of ops)
            for (let i = 0; i < cfg.n; i++) {
                pending[name] = (pending[name] || 0) + 1;
                const done = () => pending[name]--;
                calls.push(op(name, i).then(() => (done(), null), (e) => (done(), `${name}: ${e.code || ''} ${e.message}`)));
            }
        return Promise.all(calls);
    };
    // a hang is reported (and fails the parent) instead of waiting forever
    const watchdog = setTimeout(() => {
        process.stdout.write(JSON.stringify({ ok: false, hang: true, pending, workers: workers(), tasks: tasks() }) + '\n');
        process.exit(3);
    }, Number(process.env.FC_WATCHDOG_MS || 20000));
    let closed = null;
    if (cfg.close) closed = sleep(1).then(() => ws.close()).then(() => 'closed', (e) => `close: ${e.message}`);
    // phases run one after another, every call of a phase at once
    const results = [];
    for (const ops of cfg.phases) {
        results.push(...(await phase(ops)));
        stage(`phase ${ops.join(',')} settled`);
    }
    if (closed) await closed;
    clearTimeout(watchdog);
    const ms = Number(process.hrtime.bigint() - t0) / 1e6;
    clearInterval(peak);
    tasksPeak = Math.max(tasksPeak, tasks());
    const failures = results.filter(Boolean);
    // close is a flush, not an end state: calls still in flight after the early close queue more saves,
    // so close again once everything settled — db.close() with a save in flight blocks in okdb
    await ws.close();
    stage('ws closed');
    await db.close();
    stage('db closed');
    // workers above the warm floor retire after OKCODE_THREAD_IDLE_MS
    const idle = Number(process.env.OKCODE_THREAD_IDLE_MS || 5000);
    const until = Date.now() + idle + 3000;
    while (workers().live > workers().floor && Date.now() < until) await sleep(20);
    await sleep(50);
    const tasksAfter = tasks();
    fs.rmSync(base, { recursive: true, force: true });
    process.stdout.write(JSON.stringify({ ok: true, failures, edits, tasksBefore, tasksPeak, tasksAfter, livePeak, workers: workers(), ms }) + '\n');
    process.exit(0);
})().catch((e) => {
    process.stdout.write(JSON.stringify({ ok: false, error: String((e && e.stack) || e) }) + '\n');
    process.exit(1);
});
