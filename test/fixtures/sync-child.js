'use strict';
// node sync-child.js <root> <dbdir>: open the workspace, scan, bring the link table up to date, exit. Killed by
// OKCODE_TEST_KILL_SYNC part way when that is set.
const OKDB = require('@kedem/okdb');
const { openWorkspace } = require('../../lib/workspace');
const { openStore } = require('../../lib/store');
const { localFs } = require('../../lib/access');
(async () => {
    const [root, dir] = process.argv.slice(2);
    const access = localFs(root);
    const db = new OKDB(dir, { auth: { open: true } });
    await db.open();
    const st = await openStore({ db, id: 'w', access });
    const ws = await openWorkspace({ id: 'w', access, store: st });
    await ws.refresh();
    await ws.flush();
    await ws.callers('zz');
    const e = db.env('okcode_w');
    // what a sync left pending is finished in the background: wait for it
    for (let i = 0; i < 1200 && !process.env.OKCODE_TEST_NO_BACKGROUND; i++) {
        const m = await e.get('linkfiles', '//sync');
        if (!m || m.hash === 'ok') break;
        await new Promise((r) => setTimeout(r, 50));
    }
    const ids = {};
    const rows = [];
    for (const { key, value } of e.getRange('fileids')) ids[value.id] = key;
    const name = (t) => {
        const m = /^([0-9a-z]+)#(.*)$/s.exec(t);
        return m && ids[parseInt(m[1], 36)] ? `${ids[parseInt(m[1], 36)]}#${m[2]}` : t;
    };
    const links = [];
    for (const { value } of e.getRange('linkpack')) links.push(...(value.rows || []));
    for (const value of links) {
        const v = { ...value, file: ids[value.file] ?? value.file };
        if (typeof v.target === 'string') v.target = name(v.target);
        else if (typeof v.target === 'number') v.target = ids[v.target] ?? v.target;
        rows.push(JSON.stringify(v));
    }
    process.stdout.write(`\nROWS ${JSON.stringify(rows.sort())}\n`, () => ws.close().then(() => db.close()).then(() => process.exit(0)));
})().catch((e) => {
    console.error(e);
    process.exit(1);
});
