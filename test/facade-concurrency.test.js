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
const WRITES = ['grep', 'find', 'read', 'edit', 'sync'];
// ask runs in a child of its own, with an embedding profile and no writes: with a JS facade, a profile
// and concurrent writes, okdb's content resolvers can stall the JS thread on a read that needs it (a
// separate, pre-existing issue — not the threadpool deadlock this file is about)
const READS = ['ask', 'grep', 'find', 'read'];

function run(cfg, env = {}, timeoutMs = 60000) {
    return new Promise((resolve) => {
        const child = spawn(process.execPath, [HELPER, JSON.stringify(cfg)], {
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
            resolve({ code, signal, r: line ? JSON.parse(line) : null, out });
        });
    });
}

function check({ code, signal, r, out }, what, { failures = true } = {}) {
    assert.ok(r, `${what}: no result (exit ${code}, ${signal || 'no signal'}) — a hang: ${out.slice(-300)}`);
    assert.ok(r.ok, `${what}: ${JSON.stringify(r).slice(0, 400)}`);
    if (failures) assert.deepEqual(r.failures, [], what);
    // no leaked threads: every worker retired once idle, the process is back to (or below) where it started
    assert.equal(r.workers.live, 0, `${what}: workers still live`);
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

    it('worker threads are bounded: OKCODE_MAX_THREADS caps them, the rest queue and still finish', async () => {
        const res = await run({ n: 64, facade: 'slow', phases: [WRITES] }, { UV_THREADPOOL_SIZE: '1', OKCODE_MAX_THREADS: '8' });
        check(res, 'cap 8');
        assert.ok(res.r.livePeak <= 8, `live workers peaked at ${res.r.livePeak}`);
        assert.ok(res.r.livePeak >= 2, `the pool grew (${res.r.livePeak})`);
    });

    it('close while calls are in flight: every call settles (some reject), no hang, no leak', async () => {
        for (const pool of [1, 4]) {
            const res = await run({ n: 16, facade: 'slow', close: true, phases: [WRITES] }, { UV_THREADPOOL_SIZE: String(pool) });
            check(res, `close, pool ${pool}`, { failures: false });
        }
    });
});
