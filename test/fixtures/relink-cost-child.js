'use strict';
// node relink-cost-child.js <dir> <n>: n unrelated files and 20 importers of a missing ./util; util comes and
// goes three times. The link syncs print what they resolved (OKCODE_TRACE_SYNC); the parent reads that.
const fs = require('fs');
const path = require('path');
const OKDB = require('@kedem/okdb');
const { openWorkspace } = require('../../lib/workspace');
const { openStore } = require('../../lib/store');
const { localFs } = require('../../lib/access');
(async () => {
    const [base, n] = [process.argv[2], Number(process.argv[3])];
    const root = path.join(base, 'root');
    fs.mkdirSync(root, { recursive: true });
    for (let i = 0; i < n; i++) fs.writeFileSync(path.join(root, `f${i}.ts`), `import { g${(i + 1) % n} } from './f${(i + 1) % n}';\nexport function g${i}() { g${(i + 1) % n}(); }\n`);
    for (let i = 0; i < 20; i++) fs.writeFileSync(path.join(root, `c${i}.ts`), `import { util } from './util';\nexport function c${i}() { util(); }\n`);
    const inner = localFs(root);
    let reads = 0;
    const access = { kind: 'x', root: null, list: (o) => inner.list(o), stat: (p, o) => inner.stat(p, o), read: (p) => ((reads += p.length), inner.read(p)) };
    const db = new OKDB(path.join(base, 'db'), { auth: { open: true } });
    await db.open();
    const st = await openStore({ db, id: 'w', access });
    const ws = await openWorkspace({ id: 'w', access, store: st });
    await ws.refresh();
    await ws.callers('g0');
    const check = (ok, what) => ok || (console.log(`BAD ${what}`), process.exit(1));
    for (let k = 0; k < 3; k++) {
        fs.writeFileSync(path.join(root, 'util.ts'), 'export function util() {}\n');
        await ws.refresh({ force: true });
        reads = 0;
        process.stderr.write('MARK\n');
        check((await ws.callers('util')).total === 20, 'callers');
        check(reads <= 2, `reads ${reads}`);
        fs.rmSync(path.join(root, 'util.ts'));
        await ws.refresh({ force: true });
        process.stderr.write('MARK\n');
        check((await ws.callers('util')).ok === false, 'gone');
    }
    await ws.close();
    await db.close();
    process.exit(0);
})();
