'use strict';
// The rows okcode writes keep their exact shape (key order included): a fixture workspace's rows, as okdb returns them,
// equal test/fixtures/stored-rows.golden.jsonl. Write-path changes (typed rows, fewer copies) must not change a byte;
// a deliberate format change regenerates the golden file (OKCODE_GOLDEN_WRITE=1) and says so in its commit.
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const OKDB = require('@kedem/okdb');
const oc = require('../lib/okcode');

const GOLDEN = path.join(__dirname, 'fixtures', 'stored-rows.golden.jsonl');
const FILES = {
    'pkg/__init__.py': '',
    'pkg/core.py': '"""Core helpers."""\nimport os\nfrom .util import helper\n\n\nclass Thing:\n    """A thing."""\n\n    def run(self, x):\n        return helper(x) + os.sep\n\n\ndef make():\n    t = Thing()\n    return t.run(1)\n',
    'pkg/util.py': 'def helper(x):\n    # a helper\n    return str(x)\n',
    'src/app.ts': "import { util } from './lib';\n/** The app. */\nexport function app(n: number): string {\n    return util(n);\n}\nexport class Box { open() { return app(1); } }\n",
    'src/lib.ts': 'export function util(n: number) { return String(n); }\n',
    'README.md': '# Fixture\n\nSee `app` in src/app.ts and [core](pkg/core.py).\n',
    'data.bin': Buffer.from([0, 1, 2, 3, 255]),
};
const TYPES = ['files', 'symbols', 'linkpack', 'linkfiles', 'fileids', 'filedeps', 'filerefs'];
const tmp = [];
after(() => { for (const d of tmp) fs.rmSync(d, { recursive: true, force: true }); });

describe('stored rows', () => {
    it('keep their exact shape', async () => {
        const base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-rows-'));
        tmp.push(base);
        const root = path.join(base, 'root');
        for (const [rel, text] of Object.entries(FILES)) {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
            fs.utimesSync(path.join(root, rel), 1700000000, 1700000000); // mtime is part of the row
        }
        const db = new OKDB(path.join(base, 'db'), { auth: { open: true } });
        await db.open();
        const m = await oc.open({ db, log: { warn() {} } });
        const lines = [];
        try {
            const ws = await m.addWorkspace('w', { access: oc.access.localFs(root) });
            await ws.sync({ callGraph: true });
            const env = db.env(ws.store.envName);
            for (const t of TYPES) for (const { key, value } of env.getRange(t, {})) lines.push(`${t}\t${JSON.stringify(key)}\t${JSON.stringify(value)}`);
        } finally {
            await m.close();
            await db.close();
        }
        const got = lines.join('\n') + '\n';
        if (process.env.OKCODE_GOLDEN_WRITE) fs.writeFileSync(GOLDEN, got);
        const want = fs.readFileSync(GOLDEN, 'utf8').split('\n');
        const have = got.split('\n');
        for (let i = 0; i < Math.max(want.length, have.length); i++) assert.equal(have[i], want[i], `row ${i + 1}`);
    });
});
