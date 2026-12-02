'use strict';
// find() on a reopened store streams the stored symbols (the symbol table is not in memory). With an okdb that filters range
// reads by text (bridge features `rangeMatch`), okdb sends only the rows whose name, path or doc contains an ASCII query; with
// OKCODE_RANGE_MATCH=0, an okdb without the filter, or a query with a non-ASCII character, every row is read and matched here.
// All must answer alike. `store.symbolStream()` says which path the last scan took.
//
// The first test runs on the okdb installed here (which may predate the filter: then it checks the fallback and says so). The
// second runs the first in a child process on an okdb build that has the filter, named by OKCODE_TEST_OKDB_ADDON (the okdb
// native addon, passed on as OKDB_NATIVE_BINARY); without it, it is skipped with a note.
const { describe, it, after } = require('node:test');
const { spawnSync } = require('child_process');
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
    'src/other.js':
        "const { TextModel } = require('./textModel');\n/** Ünïcode Straße ΟΔΟΣ docs */\nfunction straße() { return new TextModel().getValue(); }\nfunction İndex() {}\nfunction Kelvin() {}\nmodule.exports = { straße, İndex };\n",
    'lib/model.py':
        'class Model:\n    """A model of the text."""\n    def get_value(self):\n        return 3\n\n\ndef make_model():\n    """Returns a Model."""\n    return Model()\n',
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

// ASCII queries okdb may filter, a non-ASCII one it must not
const PROBES = ['TextModel', 'οδος'];

async function answers(root, store) {
    const db = new OKDB(store, { auth: { open: true } });
    await db.open();
    const m = await oc.open({ db, log: { warn() {} } });
    try {
        const ws = await m.addWorkspace('w', { access: oc.access.localFs(root) });
        const out = {};
        for (const [q, o] of QUERIES) {
            const r = await ws.find(q, o || {});
            out[`${q} ${JSON.stringify(o || {})}`] = JSON.stringify({
                rows: [...r],
                total: r.total,
                offset: r.offset,
                next: r.next,
            });
        }
        const stream = {};
        for (const q of PROBES) {
            await ws.find(q, {});
            stream[q] = ws.store.symbolStream();
        }
        return { out, stream };
    } finally {
        await m.close();
        await db.close();
    }
}

describe('find on a reopened store (streamed symbols)', () => {
    it('answers alike with and without the okdb text filter, and reports which path ran', async (t) => {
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
        assert.deepEqual(filtered.out, unfiltered.out);
        assert.match(filtered.out['TextModel {}'], /createTextModel/);
        assert.match(filtered.out['οδος {}'], /straße/); // a doc match, non-ASCII lowercasing
        assert.match(filtered.out['k {}'], /\u212Aelvin/); // U+212A lowercases to an ASCII k
        assert.match(filtered.out['nothing_like_this {}'], /"rows":\[\]/);

        // which path ran
        const all = unfiltered.stream.TextModel.rows; // every stored symbol
        assert.ok(all > 5, `rows ${all}`);
        for (const q of PROBES) {
            assert.equal(unfiltered.stream[q].filtered, false, `OKCODE_RANGE_MATCH=0: ${q}`);
            assert.equal(unfiltered.stream[q].rows, all);
        }
        const has = filtered.stream.TextModel.rangeMatch;
        if (process.env.OKCODE_FST_REQUIRE_RANGE_MATCH === '1')
            assert.equal(has, true, 'this okdb must filter range reads by text');
        if (has) {
            assert.equal(filtered.stream.TextModel.filtered, true);
            assert.ok(filtered.stream.TextModel.rows < all, `okdb sent ${filtered.stream.TextModel.rows} of ${all}`);
            // a non-ASCII query is matched here on every row
            assert.equal(filtered.stream['οδος'].filtered, false);
            assert.equal(filtered.stream['οδος'].rows, all);
            t.diagnostic(`okdb filters by text: TextModel read ${filtered.stream.TextModel.rows} of ${all} rows`);
        } else {
            for (const q of PROBES) {
                assert.equal(filtered.stream[q].filtered, false);
                assert.equal(filtered.stream[q].rows, all);
            }
            t.diagnostic('the installed okdb has no rangeMatch: only the fallback path (every row read) was checked');
        }
    });

    it('on an okdb build with rangeMatch (OKCODE_TEST_OKDB_ADDON)', (t) => {
        const addon = process.env.OKCODE_TEST_OKDB_ADDON;
        if (process.env.OKCODE_FST_CHILD === '1') return t.skip('child run');
        if (!addon) {
            t.diagnostic(
                'SKIPPED: set OKCODE_TEST_OKDB_ADDON to an okdb native addon with rangeMatch to test the filtered path',
            );
            return t.skip('OKCODE_TEST_OKDB_ADDON not set');
        }
        assert.ok(fs.existsSync(addon), `OKCODE_TEST_OKDB_ADDON: ${addon}`);
        const env = {
            ...process.env,
            OKDB_NATIVE_BINARY: addon,
            OKCODE_FST_CHILD: '1',
            OKCODE_FST_REQUIRE_RANGE_MATCH: '1',
        };
        delete env.NODE_TEST_CONTEXT; // a run of its own, reporting to stdout
        const r = spawnSync(process.execPath, ['--test', '--test-force-exit', '--test-reporter=spec', __filename], {
            env,
            encoding: 'utf8',
            timeout: 240000,
        });
        assert.equal(r.status, 0, `child run failed:\n${r.stdout}\n${r.stderr}`);
        assert.match(r.stdout, /okdb filters by text/);
        t.diagnostic((r.stdout.match(/okdb filters by text[^\n]*/) || [''])[0]);
    });
});
