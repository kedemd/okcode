'use strict';
// Concurrent workspace calls over a JS facade never hang, whatever the libuv pool size.
//
// A host facade wrapping localFs (logging, path mapping, brain's code plugin) makes every workspace
// call wait on the JS thread mid-flight, and the JS it waits on may need the libuv pool (the inner
// localFs call, fs.promises). Calls that blocked a pool thread while waiting deadlocked once
// UV_THREADPOOL_SIZE of them were in flight (4 by default). They now run on the addon's own worker
// threads (crates/okcode-node/src/blocking.rs). Each case runs in a child process (the pool size is
// fixed at process start); a child that does not finish in time is a hang, which fails the test.

const { describe, it } = require('node:test');
const assert = require('node:assert/strict');
const path = require('path');
const { spawn } = require('child_process');

const HELPER = path.join(__dirname, 'helpers', 'facade-load.js');
const NESTED = path.join(__dirname, 'helpers', 'nested-load.js');
const WRITES = ['grep', 'find', 'read', 'edit', 'sync'];
const READS = ['ask', 'grep', 'find', 'read'];
// everything at once over content full-text + an embedding profile: okdb's content resolvers run on the
// JS thread while workers write, flush and query (the resolver/lock/flush hangs fixed after 72b126c)
const ALL = ['grep', 'find', 'read', 'edit', 'sync', 'ask'];

function run(cfg, env = {}, timeoutMs = 60000, script = HELPER, more = []) {
    return new Promise((resolve) => {
        const child = spawn(process.execPath, [script, typeof cfg === 'string' ? cfg : JSON.stringify(cfg), ...more], {
            env: { ...process.env, OKCODE_THREAD_IDLE_MS: '200', FC_WATCHDOG_MS: String(timeoutMs - 10000), ...env },
            stdio: ['ignore', 'pipe', 'ignore'],
            detached: true, // its own process group: a timeout kills everything it started
        });
        let out = '';
        child.stdout.on('data', (d) => (out += d));
        const timer = setTimeout(() => {
            try {
                process.kill(-child.pid, 'SIGKILL');
            } catch {}
        }, timeoutMs);
        child.on('close', (code, signal) => {
            clearTimeout(timer);
            const line = out.split('\n').find((l) => l.startsWith('{'));
            let r = null;
            try {
                r = line ? JSON.parse(line) : null;
            } catch {}
            resolve({ code, signal, r, out });
        });
    });
}

function check({ code, signal, r, out }, what, { failures = true } = {}) {
    assert.ok(r, `${what}: no result (exit ${code}, ${signal || 'no signal'}) — a hang: ${out.slice(-300)}`);
    assert.ok(r.ok, `${what}: ${JSON.stringify(r).slice(0, 400)}`);
    if (failures) assert.deepEqual(r.failures, [], what);
    // no leaked threads: every worker above the warm floor retired once idle, the process is back to
    // (or below) where it started
    assert.ok(r.workers.live <= r.workers.floor, `${what}: ${r.workers.live} workers live, floor ${r.workers.floor}`);
    assert.ok(r.tasksAfter <= r.tasksBefore, `${what}: threads ${r.tasksBefore} before, ${r.tasksAfter} after`);
}

describe('concurrent calls over a JS facade', { concurrency: 4 }, () => {
    for (const pool of [1, 2, 4]) {
        for (const n of [1, 4, 16, 64]) {
            for (const facade of ['wrapped', 'slow']) {
                it(`UV_THREADPOOL_SIZE=${pool}, ${n} concurrent × each of ${WRITES.join('/')}, ${facade} facade`, async () => {
                    const res = await run({ n, facade, phases: [WRITES] }, { UV_THREADPOOL_SIZE: String(pool) });
                    check(res, `pool ${pool} n ${n} ${facade}`);
                    assert.equal(res.r.edits, Math.min(n, 16));
                });
                it(`UV_THREADPOOL_SIZE=${pool}, ${n} concurrent × each of ${READS.join('/')}, ${facade} facade`, async () => {
                    check(await run({ n, facade, phases: [READS] }, { UV_THREADPOOL_SIZE: String(pool) }), `pool ${pool} n ${n} ${facade} ask`);
                });
            }
        }
    }

    for (const pool of [1, 4]) {
        for (const facade of ['wrapped', 'slow']) {
            it(`UV_THREADPOOL_SIZE=${pool}, 16 concurrent × each of ${ALL.join('/')} with content full-text and a profile, ${facade} facade`, async () => {
                const res = await run({ n: 16, facade, fts: 'full', phases: [ALL] }, { UV_THREADPOOL_SIZE: String(pool) });
                check(res, `pool ${pool} all ${facade}`);
                assert.equal(res.r.edits, 16);
            });
        }
    }

    it('ask with a slow embedder waits for the query vector (EMBED_PENDING is retried off the JS thread)', async () => {
        check(await run({ n: 4, facade: 'wrapped', embedDelay: 40, phases: [['ask']] }, { UV_THREADPOOL_SIZE: '2' }), 'slow embedder');
    });

    it('workers waiting on JS (slow-embedder asks: okdb submits, PENDING retries) do not starve quick calls', async () => {
        const { r, out, code } = await run('3000', {}, 60000, path.join(__dirname, 'helpers', 'starve-load.js'), ['48', '32']);
        assert.equal(code, 0, out.slice(-300));
        const m = out.match(/MEDIAN (\d+)/);
        assert.ok(m && Number(m[1]) < 500, `32 reads behind 48 slow asks: ${out.split('\n').find((l) => l.startsWith('MEDIAN'))}`);
        void r;
    });

    it('worker threads are bounded: OKCODE_MAX_THREADS is a soft cap, the rest queue and still finish', async () => {
        const res = await run({ n: 64, facade: 'slow', phases: [WRITES] }, { UV_THREADPOOL_SIZE: '1', OKCODE_MAX_THREADS: '8' });
        check(res, 'cap 8');
        // past the cap only one worker per 50 ms of no progress (a loaded machine stalls a slow facade):
        // bounded, never one thread per call (64 × 5 calls here)
        assert.ok(res.r.livePeak <= 32, `live workers peaked at ${res.r.livePeak}`);
        assert.ok(res.r.livePeak >= 2, `the pool grew (${res.r.livePeak})`);
    });

    // a facade whose methods call another workspace: okcode calls blocked on okcode calls
    for (const [n, cap] of [[8, '8'], [64, '4'], [300, '']]) {
        it(`nested calls through a JS facade never deadlock the pool: ${n} concurrent, cap ${cap || 'default'}`, async () => {
            const env = { UV_THREADPOOL_SIZE: '2' };
            if (cap) env.OKCODE_MAX_THREADS = cap;
            const { r, out, code } = await run(String(n), env, 60000, NESTED);
            assert.ok(r && r.ok, `exit ${code}: ${JSON.stringify(r) || out.slice(-300)}`);
        });
    }

    it('close while calls are in flight: every call settles (later ones OKCODE_CLOSED), db.close after it, no hang, no leak', async () => {
        for (const pool of [1, 4]) {
            const res = await run({ n: 16, facade: 'slow', close: true, phases: [WRITES] }, { UV_THREADPOOL_SIZE: String(pool) });
            check(res, `close, pool ${pool}`, { failures: false });
            for (const f of res.r.failures) assert.match(f, /OKCODE_CLOSED/, f);
        }
    });
});
