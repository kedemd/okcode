'use strict';
// refs memory follows the page, not the hits: on a synthetic repo, the native process's own anonymous
// memory (OKCODE_TRACE_REFS, read from /proc) at 10k+ hits stays within 20 MB of 100 hits.
// Needs the standalone CLI (OKCODE_CLI_BIN) on Linux; skipped otherwise.

const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');
const { tmpRoot } = require('./fixtures/code-fixture');

const BIN = process.env.OKCODE_CLI_BIN;
const skip = !BIN || process.platform !== 'linux';

describe('refs memory', { skip }, () => {
    const bases = [];
    after(() => bases.forEach((b) => fs.rmSync(b, { recursive: true, force: true })));

    function repo(files, usesPerFile) {
        const { base, root } = tmpRoot('refsmem');
        bases.push(base);
        fs.mkdirSync(path.join(root, 'src'), { recursive: true });
        fs.writeFileSync(path.join(root, 'src/def.ts'), 'export function useIt(n: number) { return n; }\n');
        const body = "import { useIt } from './def';\n" + 'export const v = [\n' + '  useIt(1),\n'.repeat(usesPerFile) + '];\n';
        for (let i = 0; i < files; i++) fs.writeFileSync(path.join(root, `src/u${i}.ts`), body);
        return { root, store: path.join(base, 'store') };
    }
    function anonAfterRefs({ root, store }) {
        const env = { ...process.env, OKCODE_TRACE_REFS: '1' };
        const common = ['--root', root, '--store', store, '--id', 'mem'];
        const s = spawnSync(BIN, ['sync', '--no-wait', ...common], { env, encoding: 'utf8' });
        assert.equal(s.status, 0, s.stderr);
        spawnSync(BIN, ['callers', 'useIt', ...common], { env, encoding: 'utf8' }); // the link table
        const r = spawnSync(BIN, ['refs', 'useIt', ...common], { env, encoding: 'utf8' });
        assert.equal(r.status, 0, r.stderr);
        const at = (phase) => Number((r.stderr.match(new RegExp(`TRACE refs ${phase}[^\\n]*RssAnon=(\\d+)KB`)) || [])[1]);
        const hits = Number((r.stderr.match(/scanned \((\d+) hits/) || [])[1]);
        return { start: at('start'), page: at('page'), hits };
    }

    it('10k+ hits costs within 20 MB of 100 hits', () => {
        const small = anonAfterRefs(repo(10, 10));
        const large = anonAfterRefs(repo(400, 30));
        assert.ok(small.hits >= 100 && large.hits >= 10000, `${small.hits} / ${large.hits}`);
        const grew = (x) => x.page - x.start;
        const diffMb = (grew(large) - grew(small)) / 1024;
        assert.ok(diffMb < 20, `refs grew ${grew(small)} KB at ${small.hits} hits, ${grew(large)} KB at ${large.hits} hits (+${diffMb.toFixed(1)} MB)`);
    });
});
