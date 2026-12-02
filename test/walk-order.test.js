'use strict';
// The index a fresh walk builds is in path order, as the one a later process loads from the store: answers that keep
// the index's order (refs, importers) do not depend on the order the filesystem lists a directory in, nor on whether
// this process walked the tree or loaded it. (The files are created out of path order: tmpfs lists a directory newest
// first, ext4 in hash order — neither is path order here.)

const { describe, it, before, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');
const { tmpRoot } = require('./fixtures/code-fixture');

const BIN = path.join(__dirname, '..', 'bin', 'okcode.js');
const CLI = process.env.OKCODE_CLI_BIN ? [process.env.OKCODE_CLI_BIN] : [process.execPath, BIN];
const NAMES = ['m', 'c', 'x', 'a', 'q', 'f', 'z', 'b', 'k', 'd'];

describe('walk order: a fresh index answers as a stored one', () => {
    let base;
    let root;
    before(() => {
        ({ base, root } = tmpRoot('walk-order'));
        fs.mkdirSync(path.join(root, 'lib'), { recursive: true });
        fs.writeFileSync(path.join(root, 'lib', 'util.ts'), 'export function helper(x: number) {\n  return x + 1;\n}\n');
        for (const dir of ['app', 'pkg']) {
            fs.mkdirSync(path.join(root, dir), { recursive: true });
            for (const n of NAMES) fs.writeFileSync(path.join(root, dir, `${n}.ts`), `import { helper } from '../lib/util';\nexport const ${n} = helper(1);\n`);
        }
    });
    after(() => fs.rmSync(base, { recursive: true, force: true }));

    for (const args of [['refs', 'helper'], ['importers', 'lib/util.ts']]) {
        it(`${args[0]}: the first answer (fresh walk) is the second (loaded from the store)`, () => {
            const store = path.join(base, `store-${args[0]}`);
            const cli = () => {
                const r = spawnSync(CLI[0], [...CLI.slice(1), ...args, '--root', root, '--store', store, '--id', 'w'], { encoding: 'utf8', timeout: 60000, env: { ...process.env, OKCODE_VERBOSE: '' } });
                assert.equal(r.status, 0, r.stderr + r.stdout);
                return r.stdout;
            };
            const fresh = cli();
            assert.equal(fresh, cli());
            // and in path order (app/ then pkg/, each a..z)
            const sorted = [...NAMES].sort().map((n) => `${n}.ts`);
            assert.deepEqual(fresh.match(/\b[a-z]\.ts\b/g), [...sorted, ...sorted], fresh);
        });
    }
});
