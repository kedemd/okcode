'use strict';
// The addon's worker threads against the process around them: deep recursion on a worker (16 MiB
// stacks, like the parse pool), and worker_threads Workers terminated with calls in flight (a call
// settles only while its env is alive; a JS round trip gives up once the env is gone). Each case in a
// child process: a crash or a hang fails it.

const { describe, it } = require('node:test');
const assert = require('node:assert/strict');
const path = require('path');
const { spawn } = require('child_process');

function run(script, args, env = {}, timeoutMs = 90000) {
    return new Promise((resolve) => {
        const child = spawn(process.execPath, [path.join(__dirname, 'helpers', script), ...args], {
            env: { ...process.env, ...env },
            stdio: ['ignore', 'pipe', 'pipe'],
            detached: true,
        });
        let out = '';
        child.stdout.on('data', (d) => (out += d));
        child.stderr.on('data', (d) => (out += d));
        const timer = setTimeout(() => {
            try {
                process.kill(-child.pid, 'SIGKILL');
            } catch {}
        }, timeoutMs);
        child.on('close', (code, signal) => {
            clearTimeout(timer);
            resolve({ code, signal, out });
        });
    });
}

describe('okcode worker threads', { concurrency: 4 }, () => {
    for (const depth of [2000, 6000]) {
        it(`a ${depth}-deep nested file re-ingested on a worker does not overflow its stack`, async () => {
            const r = await run('deep-file.js', [String(depth)]);
            assert.equal(r.code, 0, `exit ${r.code} ${r.signal || ''}: ${r.out.slice(-300)}`);
            assert.match(r.out, /OK/);
        });
    }

    it('a worker that cannot start fails its call: every promise settles', async () => {
        const r = await run('no-threads.js', [], { OKCODE_TEST_NO_THREADS: '1' }, 30000);
        assert.equal(r.code, 0, `exit ${r.code} ${r.signal || ''}: ${r.out.slice(-300)}`);
        const line = r.out.split('\n').find((l) => l.startsWith('['));
        assert.deepEqual(JSON.parse(line).map((m) => /cannot start a worker thread/.test(m)), [true, true, true], line);
    });

    for (const kind of ['JS facade', 'plain localFs']) {
        it(`worker_threads Workers terminated with calls in flight (${kind}): no crash, main thread fine`, async () => {
            for (let i = 0; i < 4; i++) {
                const r = await run('worker-terminate.js', ['6'], kind === 'plain localFs' ? { NATIVE: '1' } : {});
                assert.equal(r.code, 0, `run ${i}: exit ${r.code} ${r.signal || ''}: ${r.out.slice(-300)}`);
                assert.match(r.out, /DONE/);
            }
        });
    }
});
