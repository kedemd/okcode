'use strict';
// The open walk's listing starts before the record load (Workspace::open_with). A file created after that listing
// passed its directory and indexed by ANOTHER process before this process's load is in the records and not in the
// listing: the walk must not drop it from the shared store (it confirms such a path with a stat first).
// OKCODE_TEST_LOAD_DELAY_MS holds process A's record load back so the other process's sync lands in between.

const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const { spawn, spawnSync } = require('child_process');
const OKDB = require('@kedem/okdb');
const { tmpRoot } = require('./fixtures/code-fixture');

const BIN = path.join(__dirname, '..', 'bin', 'okcode.js');
const BIN_CMD = process.env.OKCODE_CLI_BIN ? [process.env.OKCODE_CLI_BIN] : [process.execPath, BIN];
const bases = [];
after(() => {
    for (const b of bases) fs.rmSync(b, { recursive: true, force: true });
});

const cli = (root, args, env = {}) =>
    spawnSync(BIN_CMD[0], [...BIN_CMD.slice(1), ...args, '--root', root], { encoding: 'utf8', env: { ...process.env, ...env } });

async function storedFile(root, rel) {
    const db = new OKDB(path.join(root, '.okcode'), { auth: { open: true }, log: { console: 'off' } });
    await db.open();
    try {
        return db.env('okcode_default').get('files', rel) ?? null;
    } finally {
        await db.close();
    }
}

describe('early listing vs another process', () => {
    it('a file another process indexed between the listing and the load is not dropped', async () => {
        const { base, root } = tmpRoot('early-race');
        bases.push(base);
        fs.mkdirSync(root, { recursive: true });
        fs.writeFileSync(path.join(root, 'a.ts'), 'export function helper(n: number) { return n + 1; }\nexport function user() { return helper(2); }\n');
        fs.writeFileSync(path.join(root, 'c.ts'), 'export const c = 1;\n');
        let r = cli(root, ['sync']);
        assert.equal(r.status, 0, r.stderr);

        // A: its listing runs right away, its load waits 2 s
        const a = spawn(BIN_CMD[0], [...BIN_CMD.slice(1), 'callers', 'helper', '--root', root], {
            env: { ...process.env, OKCODE_TEST_LOAD_DELAY_MS: '2000' },
            stdio: ['ignore', 'pipe', 'pipe'],
        });
        let aOut = '';
        a.stdout.on('data', (d) => (aOut += d));
        a.stderr.on('data', (d) => (aOut += d));
        const aDone = new Promise((res) => a.on('exit', res));
        await new Promise((res) => setTimeout(res, 600));

        // meanwhile: a new file, indexed by B
        fs.writeFileSync(path.join(root, 'b.ts'), 'export function freshB() { return 1; }\n');
        r = cli(root, ['find', 'freshB']);
        assert.equal(r.status, 0, r.stderr);
        assert.match(r.stdout, /b\.ts/, 'B indexed the new file');

        assert.equal(await aDone, 0, aOut);
        const ws = JSON.parse(cli(root, ['workspaces', '--json']).stdout).find((w) => w.id === 'default');
        assert.equal(ws.lastScan.removed, 0, `A's walk removed nothing: ${JSON.stringify(ws.lastScan)}`);
        assert.ok(await storedFile(root, 'b.ts'), "b.ts is still in the store after A's walk");
    });
});
