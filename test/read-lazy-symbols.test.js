'use strict';
// read() on a reopened store loads only the symbols the query can need (Workspace::ensure_symbols_for): its answers
// equal those of a process holding every symbol, for file#symbol, dotted bare names (extractors emit dotted names:
// `module.exports`, computed `[Symbol.iterator]`), bare names, file paths and misses.
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const OKDB = require('@kedem/okdb');
const oc = require('../lib/okcode');

const tmp = [];
after(() => { for (const d of tmp) fs.rmSync(d, { recursive: true, force: true }); });

const FILES = {
    'src/a.js': "class Box {\n  open() { return 1; }\n  [Symbol.iterator]() { return [][Symbol.iterator](); }\n}\nfunction open() { return 2; }\nmodule.exports = { Box, open };\n",
    'src/b.js': "const { Box } = require('./a');\nfunction useIt() { return new Box().open(); }\nmodule.exports = { useIt };\n",
    'lib/c.py': 'class Box:\n    def open(self):\n        return 3\n\n\ndef helper():\n    return Box().open()\n',
    'setup.py': 'def main():\n    pass\n',
};
const QUERIES = ['src/a.js#Box.open', 'Box.open', 'open', 'module.exports', 'src/b.js#module.exports', 'Box.[Symbol.iterator]', '[Symbol.iterator]', 'src/a.js', 'lib/c.py#helper', 'helper', 'lib/c.py#Box', 'nope', 'src/a.js#nope', 'Box.nope', 'setup.py', '#helper'];

async function answers(root, store) {
    const db = new OKDB(store, { auth: { open: true } });
    await db.open();
    const m = await oc.open({ db, log: { warn() {} } });
    try {
        const ws = await m.addWorkspace('w', { access: oc.access.localFs(root) });
        const out = {};
        for (const q of QUERIES) {
            const r = await ws.read(q);
            // (candidates as a set: the index lists files in walk order in the first process, key order after a reopen)
            out[q] = JSON.stringify([r.ok, r.file, r.path, r.lineStart, r.ambiguous, r.candidates && [...r.candidates].sort(), (r.reason || '').replace(/\d+ place/, 'N place')]);
        }
        return out;
    } finally {
        await m.close();
        await db.close();
    }
}

describe('read on a reopened store', () => {
    it('answers as with every symbol loaded', async () => {
        const base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-rls-'));
        tmp.push(base);
        const root = path.join(base, 'root');
        for (const [rel, text] of Object.entries(FILES)) {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        }
        const store = path.join(base, 'db');
        const first = await answers(root, store); // the open's walk parsed every file: all symbols in memory
        const again = await answers(root, store); // reopened: symbols loaded on demand
        assert.deepEqual(again, first);
        assert.match(first['module.exports'], /src\/a\.js#module\.exports.*src\/b\.js#module\.exports/); // dotted, in two files: ambiguous
        assert.match(first['Box.[Symbol.iterator]'], /^\[true/);
    });
});
