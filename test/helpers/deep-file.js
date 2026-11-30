'use strict';
// Child process for worker-lifecycle.test.js: a file nested `depth` deep, changed under a workspace and
// read back (the read re-ingests it inline, on an okcode worker thread). Prints OK or crashes.
const fs = require('fs');
const path = require('path');
const { openWorkspace } = require('../../lib/workspace');
const { localFs } = require('../../lib/access');

const depth = Number(process.argv[2]);
(async () => {
    const base = fs.mkdtempSync(path.join(process.env.TMPDIR || '/tmp', 'okcode-deep-'));
    const root = path.join(base, 'root');
    fs.mkdirSync(root);
    const f = path.join(root, 'deep.js');
    fs.writeFileSync(f, 'x = 1\n');
    const ws = await openWorkspace({ id: 'deep', access: localFs(root) });
    await ws.refresh();
    await new Promise((r) => setTimeout(r, 20));
    fs.writeFileSync(f, 'x = ' + '['.repeat(depth) + ']'.repeat(depth) + '\n');
    await ws.read('deep.js');
    await ws.close();
    fs.rmSync(base, { recursive: true, force: true });
    process.stdout.write('OK\n');
})();
