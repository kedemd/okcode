'use strict';
// Child process for worker-lifecycle.test.js: worker_threads Workers open a workspace (over a JS facade,
// or a plain localFs with NATIVE=1) and fire calls; each is terminated with calls in flight. Then one
// Worker finishes normally and the main thread still works. Prints DONE.
const { Worker, isMainThread, parentPort } = require('worker_threads');
const fs = require('fs');
const path = require('path');

if (isMainThread) {
    (async () => {
        const terminations = Number(process.argv[2] || 6);
        for (let k = 0; k < terminations; k++) {
            const w = new Worker(__filename);
            await new Promise((r) => w.once('message', r));
            await new Promise((r) => setTimeout(r, 5 + (k % 6) * 3));
            await w.terminate();
        }
        const w = new Worker(__filename);
        await new Promise((r) => w.on('message', (x) => x === 'finished' && r()));
        await w.terminate();
        const { openWorkspace } = require('../../lib/workspace');
        const { localFs } = require('../../lib/access');
        const ws = await openWorkspace({ id: 'm', access: localFs(path.join(__dirname, '..', '..', 'lib')) });
        await ws.grep('require');
        process.stdout.write('DONE\n');
        process.exit(0);
    })();
} else {
    (async () => {
        const { openWorkspace } = require('../../lib/workspace');
        const { localFs } = require('../../lib/access');
        const base = fs.mkdtempSync(path.join(process.env.TMPDIR || '/tmp', 'okcode-wt-'));
        for (let i = 0; i < 30; i++) fs.writeFileSync(path.join(base, `f${i}.js`), `function hello${i}() { return ${i}; }\n`);
        const inner = localFs(base);
        const access = { ...inner };
        for (const m of ['list', 'stat', 'read', 'commit', 'lock', 'remove', 'exec'])
            if (inner[m])
                access[m] = async (...a) => {
                    await new Promise((r) => setTimeout(r, 1));
                    return inner[m](...a);
                };
        const ws = await openWorkspace({ id: 'w', access: process.env.NATIVE ? inner : access });
        parentPort.postMessage('started');
        const ps = [];
        for (let i = 0; i < 32; i++) ps.push(ws.grep(`hello${i % 30}`), ws.find(`hello${i % 30}`));
        await Promise.allSettled(ps);
        parentPort.postMessage('finished');
    })();
}
