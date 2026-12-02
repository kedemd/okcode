'use strict';
// find() on a reopened store streams the stored symbols (the symbol table is not in memory). With an okdb that filters range
// reads by text (bridge features `rangeMatch`), okdb sends only the rows whose name, path or doc contains the query; with
// OKCODE_RANGE_MATCH=0 (or an okdb without it) every row is read and matched here. Both must answer alike (with an okdb
// without the filter both runs take the same path).
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const OKDB = require('@kedem/okdb');
const oc = require('../lib/okcode');

const tmp = [];
after(() => {
    for (const d of tmp) fs.rmSync(d, { recursive: true, force: true });
});

const FILES = {
    'src/textModel.js':
        '/** The text buffer model. Holds a TEXTMODEL. */\nclass TextModel {\n  /** Returns the value of the model. */\n  getValue() { return 1; }\n  dispose() {}\n}\nfunction createTextModel() { return new TextModel(); }\nmodule.exports = { TextModel, createTextModel };\n',
    'src/other.js': "const { TextModel } = require('./textModel');\n/** Ünïcode Straße ΟΔΟΣ docs */\nfunction straße() { return new TextModel().getValue(); }\nfunction İndex() {}\nfunction Kelvin() {}\nmodule.exports = { straße, İndex };\n",
    'lib/model.py': 'class Model:\n    """A model of the text."""\n    def get_value(self):\n        return 3\n\n\ndef make_model():\n    """Returns a Model."""\n    return Model()\n',
};
const QUERIES = [
    ['TextModel'],
    ['textmodel'],
    ['TEXTMODEL'],
    ['model'],
    ['Model', { kind: 'class' }],
    ['get', { kind: 'method' }],
    ['value'],
    ['returns the'],
    ['buffer'],
    ['straße'],
    ['STRASSE'],
    ['οδος'],
    ['i'],
    ['k'],
    ['e', { limit: 3, offset: 2 }],
    ['nothing_like_this'],
    ['TextModel.get'],
];

async function answers(root, store) {
    const db = new OKDB(store, { auth: { open: true } });
    await db.open();
    const m = await oc.open({ db, log: { warn() {} } });
    try {
        const ws = await m.addWorkspace('w', { access: oc.access.localFs(root) });
        const out = {};
        for (const [q, o] of QUERIES) {
            const r = await ws.find(q, o || {});
            out[`${q} ${JSON.stringify(o || {})}`] = JSON.stringify({ rows: [...r], total: r.total, offset: r.offset, next: r.next });
        }
        return out;
    } finally {
        await m.close();
        await db.close();
    }
}

describe('find on a reopened store (streamed symbols)', () => {
    it('answers alike with and without the okdb text filter, and as with every symbol in memory', async () => {
        const base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-fst-'));
        tmp.push(base);
        const root = path.join(base, 'root');
        for (const [rel, text] of Object.entries(FILES)) {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        }
        const store = path.join(base, 'db');
        await answers(root, store); // the first process indexes (every symbol in memory)
        const saved = process.env.OKCODE_RANGE_MATCH;
        let filtered, unfiltered;
        try {
            delete process.env.OKCODE_RANGE_MATCH;
            filtered = await answers(root, store);
            process.env.OKCODE_RANGE_MATCH = '0';
            unfiltered = await answers(root, store);
        } finally {
            if (saved === undefined) delete process.env.OKCODE_RANGE_MATCH;
            else process.env.OKCODE_RANGE_MATCH = saved;
        }
        assert.deepEqual(filtered, unfiltered);
        assert.match(filtered['TextModel {}'], /createTextModel/);
        assert.match(filtered['οδος {}'], /straße/); // a doc match, non-ASCII lowercasing
        assert.match(filtered["k {}"], /\u212Aelvin/); // U+212A lowercases to an ASCII k
        assert.match(filtered['nothing_like_this {}'], /"rows":\[\]/);
    });
});
