'use strict';
// Child process for facade-concurrency.test.js: an outer workspace over a JS facade whose every method
// first awaits a call on an inner workspace (okcode calls nested through JS). argv[2] = N concurrent
// outer greps. Prints one JSON line { ok, ms, workers } or { ok: false, hang: true }.
const fs = require('fs');
const path = require('path');
const native = require('../../lib/native/native');
const { openWorkspace } = require('../../lib/workspace');
const { localFs } = require('../../lib/access');

const N = Number(process.argv[2]);
(async () => {
    const base = fs.mkdtempSync(path.join(process.env.TMPDIR || '/tmp', 'okcode-nest-'));
    const root = path.join(base, 'root');
    fs.mkdirSync(root);
    for (let i = 0; i < 8; i++) fs.writeFileSync(path.join(root, `f${i}.js`), `function hello${i}() { return ${i}; }\n`);
    const inner = await openWorkspace({ id: 'inner', access: localFs(root) });
    await inner.refresh();
    const lf = localFs(root);
    const access = { ...lf };
    for (const m of ['list', 'stat', 'read', 'commit', 'lock', 'remove', 'exec'])
        if (lf[m])
            access[m] = async (...a) => {
                await inner.find('hello1');
                return lf[m](...a);
            };
    const outer = await openWorkspace({ id: 'outer', access });
    await outer.refresh();
    const wd = setTimeout(() => {
        process.stdout.write(JSON.stringify({ ok: false, hang: true, workers: native.nativeThreads() }) + '\n');
        process.exit(3);
    }, Number(process.env.FC_WATCHDOG_MS || 20000));
    const t0 = Date.now();
    await Promise.all(Array.from({ length: N }, (_, i) => outer.grep(`hello${i % 8}`)));
    clearTimeout(wd);
    fs.rmSync(base, { recursive: true, force: true });
    process.stdout.write(JSON.stringify({ ok: true, ms: Date.now() - t0, workers: native.nativeThreads() }) + '\n');
    process.exit(0);
})().catch((e) => {
    process.stdout.write(JSON.stringify({ ok: false, error: String(e && e.stack) }) + '\n');
    process.exit(1);
});
