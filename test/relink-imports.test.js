'use strict';
// Files that appear, go, move or change what they define: the link table an open keeps up to date must equal
// one built from scratch (callers, importers, refs labels and value references are all read from it), also
// when the relink is killed part way.
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const { rmShm } = require('./helpers/shm');
const path = require('path');
const { spawn } = require('child_process');
const { tmpRoot } = require('./fixtures/code-fixture');

const CHILD = path.join(__dirname, 'fixtures/sync-child.js');
const dirs = [];
after(() => dirs.forEach((d) => { fs.rmSync(d, { recursive: true, force: true }); rmShm(d); }));
function child(root, dir, kill) {
    return new Promise((resolve, reject) => {
        const e = { ...process.env, OKCODE_TEST_SYNC_CHUNK: '2' };
        delete e.OKCODE_TEST_KILL_SYNC;
        if (kill) e.OKCODE_TEST_KILL_SYNC = String(kill);
        const p = spawn(process.execPath, [CHILD, root, dir], { env: e, stdio: ['ignore', 'pipe', 'pipe'], timeout: 60000, killSignal: 'SIGKILL' });
        let out = '';
        let err = '';
        p.stdout.on('data', (d) => (out += d));
        p.stderr.on('data', (d) => (err += d));
        p.on('exit', (code, signal) => {
            if (signal === 'SIGKILL') return resolve(null);
            const m = /^ROWS (.*)$/m.exec(out);
            // name-only sites of a name nothing defines are not stored at all (calls.rs, `defined`): whether one
            // is depends on every file, and is not kept up to date (see the report): left out here
            const keep = (r) => !(JSON.parse(r).kind === 'call' && JSON.parse(r).status === 'ambiguous');
            return m ? resolve(JSON.parse(m[1]).filter(keep)) : reject(new Error(`child ${code}: ${err.slice(-600)}`));
        });
    });
}

// Importers whose targets do not exist at first; the steps add, remove, move and edit what they import.
const BASE = {
    'src/app.ts': "import { util, other } from './lib/util';\nimport { h } from './lib';\nimport x from '@/alias/thing';\nexport function app() { util(); other(); h(); x(); on(util); }\n",
    'src/es.ts': "import { util } from './lib/util.js';\nexport function es() { util(); }\n",
    'src/c.js': "const { util } = require('./lib/util');\nfunction c() { util(); }\nmodule.exports = { c };\n",
    'tsconfig.json': '{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["src/*"] } } }\n',
    'py/use.py': 'from pkg.mod import target\nfrom pkg import sub\nimport pkg.other as o\n\ndef use():\n    target()\n    sub.run()\n    o.go()\n    apply(target)\n',
    'py/rel/__init__.py': '',
    'py/rel/a.py': 'from .b import f\n\ndef a():\n    f()\n',
    'php/main.php': "<?php\nrequire __DIR__ . '/inc/lib.php';\nrequire 'inc/two.php';\nfunction main() {\n  php_lib();\n}\n",
};
const STEPS = [
    ['src/lib/util.ts', 'export function util() {}\n'],
    ['src/lib/util.ts', 'export function util() {}\nexport function other() {}\n'],
    ['src/lib/index.ts', 'export function h() {}\n'],
    ['src/alias/thing.ts', 'export default function thing() {}\n'],
    ['src/lib.ts', 'export function h() {}\n'],
    ['src/lib/util.ts', null],
    ['src/lib/util/index.js', 'function util() {}\nmodule.exports = { util };\n'],
    ['py/pkg/__init__.py', ''],
    ['py/pkg/mod.py', 'def target():\n    pass\n'],
    ['py/pkg/sub.py', 'def run():\n    pass\n'],
    ['py/pkg/other.py', 'def go():\n    pass\n'],
    ['py/rel/b.py', 'def f():\n    pass\n'],
    ['py/pkg/mod.py', 'def other():\n    pass\n'],
    ['py/pkg/sub/__init__.py', 'def run():\n    pass\n'],
    ['py/pkg/sub.py', null],
    ['php/inc/lib.php', '<?php\nfunction php_lib() {}\n'],
    ['php/inc/two.php', '<?php\n'],
    ['src/Lib.ts', 'export function h() {}\n'],
    ['src/lib.ts', null],
    ['py/pkg/__init__.py', null],
    ['php/inc/lib.php', null],
    ['tsconfig.json', '{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["src/alias/*"] } } }\n'],
];
const MOVE = (from, to) => ['mv', from, to];
const EXTRA = [MOVE('src/lib/index.ts', 'src/lib/index2.ts'), MOVE('py/rel/b.py', 'py/rel/b2.py'), MOVE('src/alias/thing.ts', 'src/alias/Thing.ts')];

function apply(root, step) {
    if (step[0] === 'mv') {
        const [, a, b] = step;
        if (!fs.existsSync(path.join(root, a))) return;
        fs.mkdirSync(path.dirname(path.join(root, b)), { recursive: true });
        fs.renameSync(path.join(root, a), path.join(root, b));
        return;
    }
    const [rel, text] = step;
    const p = path.join(root, rel);
    if (text === null) fs.rmSync(p, { force: true });
    else {
        fs.mkdirSync(path.dirname(p), { recursive: true });
        fs.writeFileSync(p, text);
    }
}
function area(name) {
    const { base } = tmpRoot(name);
    dirs.push(base);
    fs.mkdirSync(base, { recursive: true });
    return base;
}
async function fresh(base, root, n) {
    const copy = path.join(base, `f${n}`);
    fs.rmSync(copy, { recursive: true, force: true });
    fs.cpSync(root, copy, { recursive: true });
    const db = path.join(base, `fdb${n}`);
    fs.rmSync(db, { recursive: true, force: true });
    const rows = await child(copy, db);
    // rows name files by path: the copy's own root does not appear
    return rows;
}
const put = (root, files) => {
    for (const [rel, text] of Object.entries(files)) apply(root, [rel, text]);
};
let seed = 7;
const rnd = (n) => ((seed = (seed * 1103515245 + 12345) & 0x7fffffff) % n);

describe('relinking imports', () => {
    it('in order, each step equals a fresh build', async () => {
        const base = area('rel1');
        const root = path.join(base, 'root');
        put(root, BASE);
        const db = path.join(base, 'db');
        await child(root, db);
        for (const [i, step] of [...STEPS, ...EXTRA].entries()) {
            apply(root, step);
            assert.deepEqual(await child(root, db), await fresh(base, root, i), `step ${i}: ${step.slice(0, 2).join(' ')}`);
        }
    });
    it('in random order, several at a time, killed part way', async () => {
        const base = area('rel2');
        const root = path.join(base, 'root');
        put(root, BASE);
        const db = path.join(base, 'db');
        await child(root, db);
        const all = [...STEPS, ...EXTRA];
        for (let i = 0; i < 30; i++) {
            for (let k = 1 + rnd(3); k > 0; k--) apply(root, all[rnd(all.length)]);
            if (i % 3 === 1) await child(root, db, 1 + rnd(6));
            assert.deepEqual(await child(root, db), await fresh(base, root, i), `round ${i}`);
        }
    });
    it('the answers say so too', async () => {
        const base = area('rel3');
        const root = path.join(base, 'root');
        put(root, BASE);
        const OKDB = require('@kedem/okdb');
        const { openWorkspace } = require('../lib/workspace');
        const { openStore } = require('../lib/store');
        const { localFs } = require('../lib/access');
        const access = localFs(root);
        const db = new OKDB(path.join(base, 'db'), { auth: { open: true } });
        await db.open();
        const st = await openStore({ db, id: 'w', access });
        const ws = await openWorkspace({ id: 'w', access, store: st });
        await ws.refresh();
        apply(root, STEPS[0]);
        await ws.refresh({ force: true });
        const r = await ws.callers('util');
        assert.deepEqual(r.callers.map((c) => c.caller).sort(), ['src/app.ts#app', 'src/c.js#c', 'src/es.ts#es']);
        assert.deepEqual(r.valueReferences.list.map((v) => v.from), ['src/app.ts#app']);
        assert.deepEqual((await ws.importers('src/lib/util.ts')).importers.map((i) => i.file).sort(), ['src/app.ts', 'src/c.js', 'src/es.ts']);
        assert.ok((await ws.refs('util')).some((h) => h.file === 'src/app.ts' && h.label === 'imported'));
        apply(root, ['src/lib/util.ts', null]);
        await ws.refresh({ force: true });
        assert.deepEqual((await ws.importers('src/app.ts')).importers, []);
        assert.equal((await ws.callers('util')).ok, false);
        await ws.close();
        await db.close();
    });
});

describe('relinking imports, cost', () => {
    // what each relink resolved, as the sync reports it (time on a shared machine is not a measure)
    const counts = (n, lang) =>
        new Promise((resolve, reject) => {
            const base = area('relcost');
            const p = spawn(process.execPath, [path.join(__dirname, 'fixtures/relink-cost-child.js'), base, String(n), lang || 'ts'], { env: { ...process.env, OKCODE_TRACE_SYNC: '1' }, timeout: 300000, killSignal: 'SIGKILL' });
            let err = '';
            let out = '';
            p.stderr.on('data', (d) => (err += d));
            p.stdout.on('data', (d) => (out += d));
            p.on('exit', (code) => {
                if (code !== 0) return reject(new Error(`${code} ${out} ${err.slice(-400)}`));
                const parts = err.split('MARK\n').slice(1);
                resolve(parts.map((x) => [...x.matchAll(/calls_sync (\d+) files/g)].reduce((a, m) => a + Number(m[1]), 0)));
            });
        });
    it('follows the importers, not the size of the workspace', async () => {
        const a = await counts(300);
        const b = await counts(1200);
        assert.deepEqual(a, b);
        assert.ok(Math.max(...b) <= 21, JSON.stringify(b));
    });
    it('PHP: follows the callers of the name, not the size of the workspace', async () => {
        const a = await counts(300, 'php');
        const b = await counts(1200, 'php');
        assert.deepEqual(a, b);
        assert.ok(Math.max(...b) <= 21, JSON.stringify(b));
    });
});

// The reviewer's cases: each is a workspace, a change, and the questions whose answers must equal a fresh build's.
const GO = { 'cmd/main.go': 'package main\nimport "ex.com/m/p"\nfunc main() { p.A() }\n', 'p/a.go': 'package p\nfunc A() {}\n', 'v/p/a.go': 'package p\nfunc A() {}\n' };
const GOQ = [['importers', 'p/a.go'], ['importers', 'v/p/a.go'], ['callers', 'A']];
const CASES = {
    gomod_appears: [GO, { 'go.mod': 'module ex.com/m\n' }, GOQ],
    gomod_goes: [{ ...GO, 'go.mod': 'module ex.com/m\n' }, { 'go.mod': null }, GOQ],
    gomod_edited: [{ ...GO, 'go.mod': 'module ex.com/other\n' }, { 'go.mod': 'module ex.com/m\n' }, GOQ],
    gomod_renamed_away: [{ ...GO, 'go.mod': 'module ex.com/m\n' }, { 'go.mod': 'module ex.com/other\n' }, GOQ],
    gomod_moved: [{ ...GO, 'go.mod': 'module ex.com/m\n' }, { 'go.mod': null, 'v/go.mod': 'module ex.com/m\n' }, GOQ],
    gomod_nested: [{ ...GO, 'go.mod': 'module ex.com/m\n' }, { 'v/p/go.mod': 'module ex.com/m/p\n' }, GOQ],
    py_first_segment_appears: [{ 'use.py': 'from newpkg.mod import f\nimport lone\n\ndef u():\n    f()\n    lone.g()\n', 'proj/setup.py': '' }, { 'proj/newpkg/mod.py': 'def f():\n    pass\n', 'proj/lone.py': 'def g():\n    pass\n' }, [['callers', 'f'], ['callers', 'g'], ['importers', 'proj/newpkg/mod.py']]],
    go_root_package: [{ 'go.mod': 'module ex.com/m\n', 'cmd/main.go': 'package main\nimport "ex.com/m"\nfunc main() { m.Root() }\n' }, { 'root.go': 'package m\nfunc Root() {}\n' }, [['importers', 'root.go'], ['callers', 'Root']]],
    py_parent_package: [{ 'p/q/a.py': 'from .. import x\n\ndef a():\n    x()\n', 'p/q/__init__.py': '' }, { 'p/__init__.py': 'def x():\n    pass\n' }, [['importers', 'p/__init__.py'], ['callers', 'x']]],
    tsconfig_star_inside: [{ 'tsconfig.json': '{ "compilerOptions": { "baseUrl": ".", "paths": { "@org/*": ["libs/*/src/index.ts"], "~/*": ["pkgs/*/src"] } } }\n', 'app.ts': "import { m } from '@org/one';\nimport { n } from '~/two';\nexport function app() { m(); n(); }\n" }, { 'libs/one/src/index.ts': 'export function m() {}\n', 'pkgs/two/src/index.ts': 'export function n() {}\n' }, [['callers', 'm'], ['callers', 'n'], ['importers', 'libs/one/src/index.ts'], ['importers', 'pkgs/two/src/index.ts']]],
    rust_mod_appears: [{ 'src/lib.rs': 'mod util;\nuse crate::util::f;\npub fn g() { f(); }\n', 'src/z.rs': 'use crate::util::f;\npub fn z() { f(); }\n' }, { 'src/util.rs': 'pub fn f() {}\n' }, [['importers', 'src/util.rs'], ['callers', 'f']]],
    rust_mod_line_added: [{ 'src/lib.rs': 'mod util;\n', 'src/util.rs': 'pub fn f() {}\n', 'src/z.rs': 'use crate::util::f;\npub fn z() { f(); }\n', 'src/z/deep.rs': 'use crate::util::f;\npub fn deep() { f(); }\n' }, { 'src/lib.rs': 'mod util;\nmod z;\n', 'src/z.rs': 'mod deep;\nuse crate::util::f;\npub fn z() { f(); }\n' }, [['importers', 'src/util.rs'], ['callers', 'f']]],
    java_type_appears: [{ 'a/Use.java': 'package a;\nimport b.Thing;\nimport c.*;\nclass Use {\n  void u() { Thing.go(); }\n}\n' }, { 'b/Thing.java': 'package b;\npublic class Thing {\n  static void go() {}\n}\n', 'c/Other.java': 'package c;\npublic class Other {}\n' }, [['importers', 'b/Thing.java'], ['importers', 'c/Other.java'], ['callers', 'Thing.go']]],
    c_include_dir_appears: [{ 'main.c': '#include <lib/x.h>\nint main() { return 0; }\n' }, { 'inc/include/y.h': 'int y(void);\n', 'inc/include/lib/x.h': 'int x(void);\n' }, [['importers', 'inc/include/lib/x.h']]],
    reexport_switch: [{ 'a.ts': 'export function foo() {}\n', 'b.ts': 'export function foo() {}\n', 'index.ts': "export { foo } from './a';\n", 'app.ts': "import { foo } from './index';\nexport function app() { foo(); }\n" }, { 'index.ts': "export { foo } from './b';\n" }, [['callers', 'a.ts#foo'], ['callers', 'b.ts#foo']]],
    reexport_hop_gain: [{ 'm.ts': 'export function bar() {}\n', 'index.ts': "export * from './m';\n", 'app.ts': "import { foo } from './index';\nexport function app() { foo(); }\n" }, { 'm.ts': 'export function bar() {}\nexport function foo() {}\n' }, [['callers', 'm.ts#foo']]],
    reexport_target_appears: [{ 'index.ts': "export * from './m';\n", 'app.ts': "import { foo } from './index';\nexport function app() { foo(); }\n" }, { 'm.ts': 'export function foo() {}\n' }, [['callers', 'm.ts#foo'], ['importers', 'm.ts']]],
    reexport_named_appears: [{ 'index.ts': "export { foo } from './m';\n", 'app.ts': "import { foo } from './index';\nexport function app() { foo(); }\n" }, { 'm.ts': 'export function foo() {}\n' }, [['callers', 'm.ts#foo']]],
    ts_exact_alias: [{ 'tsconfig.json': '{ "compilerOptions": { "baseUrl": ".", "paths": { "@utils": ["src/helpers/impl.ts"] } } }\n', 'src/app.ts': "import { u } from '@utils';\nexport function app() { u(); }\n" }, { 'src/helpers/impl.ts': 'export function u() {}\n' }, [['callers', 'u'], ['importers', 'src/helpers/impl.ts']]],
    tsconfig_nested_new: [{ 'tsconfig.json': '{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["a/*"] } } }\n', 'a/m.ts': 'export function m() {}\n', 'sub/b/m.ts': 'export function m() {}\n', 'sub/app.ts': "import { m } from '@/m';\nexport function app() { m(); }\n" }, { 'sub/tsconfig.json': '{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["b/*"] } } }\n' }, [['callers', 'a/m.ts#m'], ['callers', 'sub/b/m.ts#m']]],
    tsconfig_extends_base_edit: [{ 'tsconfig.json': '{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["a/*"] } } }\n', 'sub/tsconfig.json': '{ "extends": "../tsconfig.json" }\n', 'a/m.ts': 'export function m() {}\n', 'b/m.ts': 'export function m() {}\n', 'sub/app.ts': "import { m } from '@/m';\nexport function app() { m(); }\n" }, { 'tsconfig.json': '{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["b/*"] } } }\n' }, [['callers', 'a/m.ts#m'], ['callers', 'b/m.ts#m']]],
    tsconfig_base_deleted: [{ 'cfg/tsconfig.json': '{ "compilerOptions": { "baseUrl": "..", "paths": { "@/*": ["a/*"] } } }\n', 'sub/tsconfig.json': '{ "extends": "../cfg/tsconfig.json" }\n', 'a/m.ts': 'export function m() {}\n', 'sub/app.ts': "import { m } from '@/m';\nexport function app() { m(); }\n" }, { 'cfg/tsconfig.json': null }, [['callers', 'a/m.ts#m'], ['importers', 'a/m.ts']]],
    tsconfig_ext_chain: [{ 'base/tsconfig.json': '{ "compilerOptions": { "baseUrl": "..", "paths": { "@/*": ["a/*"] } } }\n', 'mid/tsconfig.json': '{ "extends": "../base/tsconfig.json" }\n', 'sub/tsconfig.json': '{ "extends": "../mid/tsconfig.json" }\n', 'a/m.ts': 'export function m() {}\n', 'b/m.ts': 'export function m() {}\n', 'sub/app.ts': "import { m } from '@/m';\nexport function app() { m(); }\n", 'mid/app2.ts': "import { m } from '@/m';\nexport function app2() { m(); }\n" }, { 'base/tsconfig.json': '{ "compilerOptions": { "baseUrl": "..", "paths": { "@/*": ["b/*"] } } }\n' }, [['callers', 'a/m.ts#m'], ['callers', 'b/m.ts#m']]],
    py_root_change: [{ 'pkg/sub/__init__.py': '', 'pkg/sub/mod.py': 'def f():\n    pass\n', 'use.py': 'from sub.mod import f\n\ndef u():\n    f()\n' }, { 'pkg/__init__.py': '' }, [['callers', 'f'], ['importers', 'pkg/sub/mod.py']]],
    py_init_reexport: [{ 'pkg/__init__.py': 'from .a import f\n', 'pkg/a.py': 'def f():\n    pass\n', 'pkg/b.py': 'def f():\n    pass\n', 'use.py': 'from pkg import f\n\ndef u():\n    f()\n' }, { 'pkg/__init__.py': 'from .b import f\n' }, [['callers', 'pkg/a.py#f'], ['callers', 'pkg/b.py#f']]],
    php_dir_above: [{ 'a/b.php': "<?php\nrequire 'inc/x.php';\nfunction t() {\n  xf();\n}\n", 'a/inc/x.php': '<?php\nfunction xf() {}\n' }, { 'inc/x.php': '<?php\nfunction yf() {}\n' }, [['callers', 'xf'], ['importers', 'a/inc/x.php']]],
    php_second_def: [{ 'a.php': '<?php\nfunction pf() {}\n', 'b.php': '<?php\nfunction t() {\n  pf();\n}\n' }, { 'c.php': '<?php\nfunction pf() {}\n' }, [['callers', 'a.php#pf']]],
    c_include: [{ 'main.c': '#include "foo.h"\nint main() { foo(); return 0; }\n' }, { 'foo.h': 'int foo(void);\n' }, [['importers', 'foo.h']]],
    go_pkg_file: [{ 'go.mod': 'module ex.com/m\n', 'p/a.go': 'package p\nfunc A() {}\n', 'main.go': 'package main\nimport "ex.com/m/p"\nfunc main() { p.A(); p.B() }\n' }, { 'p/b.go': 'package p\nfunc B() {}\n' }, [['callers', 'B'], ['importers', 'p/b.go']]],
    depth2: [{ 'x.ts': 'export function X() {}\n', 'p.ts': "import { u } from './util';\nexport function P() { u(); }\n" }, { 'util.ts': "import { X } from './x';\nexport function u() { X(); }\n" }, [['callers', 'X', { depth: 2 }], ['impact', { diff: '--- a/x.ts\n+++ b/x.ts\n@@ -1 +1 @@\n-x\n+export function X() {}\n', depth: 3 }]]],
    shadow: [{ 'lib/index.ts': 'export function h() {}\n', 'app.ts': "import { h } from './lib';\nexport function app() { h(); }\n" }, { 'lib.ts': 'export function h2() {}\n' }, [['importers', 'lib/index.ts'], ['callers', 'lib/index.ts#h']]],
    tsconfig_paths: [{ 'tsconfig.json': '{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["a/*"] } } }\n', 'a/m.ts': 'export function m() {}\n', 'b/m.ts': 'export function m() {}\n', 'app.ts': "import { m } from '@/m';\nexport function app() { m(); }\n" }, { 'tsconfig.json': '{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["b/*"] } } }\n' }, [['callers', 'b/m.ts#m'], ['callers', 'a/m.ts#m'], ['importers', 'b/m.ts']]],
};

// What an answer says, without what differs between two workspaces by construction (timings, paths of roots).
function said(r) {
    if (!r || r.ok === false) return 'none';
    const keep = (xs, f) => (xs || []).map(f).sort();
    return JSON.stringify({
        callers: keep(r.callers, (c) => `${c.caller}@${c.depth}`),
        unique: keep(r.uniqueName && r.uniqueName.callers, (c) => `${c.caller}@${c.depth}`),
        values: keep(r.valueReferences && r.valueReferences.list, (v) => v.from),
        importers: keep(r.importers, (i) => `${i.file}:${i.line}`),
        callees: keep(r.callees, (c) => `${c.name}>${c.target}`),
        impacted: keep(r.impacted, (c) => c.caller),
        types: keep(r.subtypes || r.supertypes, (t) => t.type),
        refs: Array.isArray(r) ? r.map((h) => `${h.file}:${h.line}:${h.label}`).sort() : undefined,
        stale: r.stale,
    });
}
async function openWs(root, dir) {
    const OKDB = require('@kedem/okdb');
    const { openWorkspace } = require('../lib/workspace');
    const { openStore } = require('../lib/store');
    const { localFs } = require('../lib/access');
    const access = localFs(root);
    const db = new OKDB(dir, { auth: { open: true } });
    await db.open();
    const st = await openStore({ db, id: 'w', access });
    const ws = await openWorkspace({ id: 'w', access, store: st });
    await ws.refresh();
    return { ws, close: async () => { await ws.close(); await db.close(); } };
}
const ask = (ws, [m, a, o]) => (m === 'impact' ? ws.impact(a) : ws[m](a, o || {}));
function withEnv(vars, f) {
    const prev = {};
    for (const k of Object.keys(vars)) {
        prev[k] = process.env[k];
        if (vars[k] === undefined) delete process.env[k];
        else process.env[k] = vars[k];
    }
    return f().finally(() => {
        for (const [k, v] of Object.entries(prev)) {
            if (v === undefined) delete process.env[k];
            else process.env[k] = v;
        }
    });
}
async function freshAnswers(base, root, qs, tag) {
    const copy = path.join(base, `fresh-${tag}`);
    fs.rmSync(copy, { recursive: true, force: true });
    fs.cpSync(root, copy, { recursive: true });
    const f = await openWs(copy, path.join(base, `freshdb-${tag}`));
    const out = [];
    for (const q of qs) out.push(said(await ask(f.ws, q)));
    await f.close();
    return out;
}

describe('every question settles what is pending', () => {
    // budget 0: a step resolves one file; one step runs on refresh and leaves the rest pending; no thread
    for (const [name, [start, change, qs]] of Object.entries(CASES)) {
        it(name, () =>
            withEnv({ OKCODE_TEST_SYNC_BUDGET: '0', OKCODE_TEST_SYNC_STEPS: '1', OKCODE_TEST_NO_BACKGROUND: undefined }, async () => {
                const base = area(`q-${name}`);
                const root = path.join(base, 'root');
                put(root, start);
                const w = await openWs(root, path.join(base, 'db'));
                await w.ws.callers('zz');
                put(root, change);
                await w.ws.refresh({ force: true });
                const got = [];
                for (const q of qs) got.push(said(await ask(w.ws, q)));
                await w.close();
                assert.deepEqual(got, await freshAnswers(base, root, qs, name));
            }),
        );
    }

    it('pending left by a killed process: every kind of question settles it first', async () => {
        const base = area('killq');
        const root = path.join(base, 'root');
        const files = {
            ...BASE,
            'src/k/base.ts': 'export class Base { run() {} }\n',
            'src/k/sub.ts': "import { Base } from '../lib/kbase';\nexport class Sub extends Base { run() { super.run(); } }\n",
            'docs/a.md': 'See `util` and [x](../src/lib/util.ts).\n',
        };
        put(root, files);
        const db = path.join(base, 'db');
        await child(root, db);
        put(root, { 'src/lib/util.ts': 'export function util() {}\n', 'src/lib/kbase.ts': "export { Base } from '../k/base';\n" });
        await withEnv({ OKCODE_TEST_SYNC_CHUNK: '1' }, () => child(root, db, 3));
        // it was killed with work outstanding
        {
            const OKDB = require('@kedem/okdb');
            const x = new OKDB(db, { auth: { open: true } });
            await x.open();
            const m = await x.env('okcode_w').get('linkfiles', '//sync');
            await x.close();
            assert.ok(m && m.hash !== 'ok', JSON.stringify(m));
        }
        const qs = [['callers', 'util'], ['callees', 'src/app.ts#app'], ['importers', 'src/lib/util.ts'], ['subtypes', 'Base'], ['supertypes', 'Sub'], ['docs', 'util'], ['refs', 'util'], ['impact', { diff: '--- a/src/lib/util.ts\n+++ b/src/lib/util.ts\n@@ -1 +1 @@\n-x\n+export function util() {}\n', depth: 2 }]];
        const want = await freshAnswers(base, root, qs, 'k');
        for (const [i, q] of qs.entries()) {
            // each kind of question first, on its own copy of the killed store
            const d = path.join(base, `db-${i}`);
            fs.cpSync(db, d, { recursive: true });
            const got = await withEnv({ OKCODE_TEST_NO_BACKGROUND: '1' }, async () => {
                const w = await openWs(root, d);
                const r = said(await ask(w.ws, q));
                await w.close();
                return r;
            });
            assert.deepEqual(got, want[i], `${q[0]} first`);
        }
    });

    it('a question during a background relink, and close() with work pending', () =>
        withEnv({ OKCODE_TEST_SYNC_BUDGET: '3', OKCODE_TEST_SYNC_STEPS: undefined, OKCODE_TEST_NO_BACKGROUND: undefined }, async () => {
            const base = area('bg');
            const root = path.join(base, 'root');
            const files = { 'o.ts': 'export function other() {}\n' };
            for (let i = 0; i < 150; i++) files[`c${i}.ts`] = `import { util } from './util';\nexport function c${i}() { util(); other(); }\nimport { other } from './o';\n`;
            put(root, files);
            const db = path.join(base, 'db');
            let pendingAtClose = null;
            let w = await openWs(root, db);
            await w.ws.callers('zz');
            // a question while the thread works: the whole answer
            put(root, { 'util.ts': 'export function util() {}\n' });
            await w.ws.refresh({ force: true });
            const r = await w.ws.callers('util');
            assert.equal(r.total, 150, 'during');
            assert.equal(r.stale, undefined);
            // close() while it works: returns, and leaves what it did not do pending
            put(root, { 'util.ts': null });
            await w.ws.refresh({ force: true });
            await w.close();
            {
                const OKDB = require('@kedem/okdb');
                const x = new OKDB(db, { auth: { open: true } });
                await x.open();
                const m = await x.env('okcode_w').get('linkfiles', '//sync');
                await x.close();
                // (a thread that finished before close is fine too; the store must say either)
                assert.ok(m && (m.hash === 'ok' || m.hash.startsWith('q:') || m.hash.startsWith('p:')), JSON.stringify(m));
                pendingAtClose = m.hash === 'ok' ? 0 : JSON.parse(m.hash.slice(2)).p?.length ?? -1;
            }
            // the next process answers as a fresh build does
            w = await openWs(root, db);
            const after = await w.ws.callers('other');
            assert.equal(after.total, 150, 'after reopen');
            assert.equal((await w.ws.callers('util')).ok, false);
            assert.equal((await w.ws.importers('o.ts')).total, 150);
            await w.close();
            assert.deepEqual(await child(root, db), await fresh(base, root, 'bg'));
            console.log(`# close() left ${pendingAtClose} file(s) pending`);
        }));
});

describe('the background relink: when it runs, and how it stops', () => {
    const OKDB = require('@kedem/okdb');
    const marker = async (x) => (await x.env('okcode_w').get('linkfiles', '//sync'))?.hash ?? null;
    const linked = async (x, rel) => !!(await x.env('okcode_w').get('linkfiles', rel));
    const many = (n) => {
        const files = { 'o.ts': 'export function other() {}\n' };
        for (let i = 0; i < n; i++) files[`c${i}.ts`] = `import { util } from './util';\nimport { other } from './o';\nexport function c${i}() { util(); other(); }\n`;
        return files;
    };
    // the workspace, and the okdb under it (to read the link table's own rows)
    async function open(root, dir) {
        const { openWorkspace } = require('../lib/workspace');
        const { openStore } = require('../lib/store');
        const { localFs } = require('../lib/access');
        const access = localFs(root);
        const db = new OKDB(dir, { auth: { open: true } });
        await db.open();
        const st = await openStore({ db, id: 'w', access });
        const ws = await openWorkspace({ id: 'w', access, store: st });
        await ws.refresh();
        return { ws, db };
    }
    const until = async (f, ms = 30000) => {
        for (const t0 = Date.now(); Date.now() - t0 < ms; ) {
            if (await f()) return true;
            await new Promise((r) => setTimeout(r, 25));
        }
        return false;
    };

    it('starts only after this process answered a call-graph question', () =>
        withEnv({ OKCODE_TEST_SYNC_BUDGET: '50', OKCODE_TEST_SYNC_STEPS: undefined, OKCODE_TEST_NO_BACKGROUND: undefined }, async () => {
            const base = area('bgstart');
            const root = path.join(base, 'root');
            put(root, many(20));
            await child(root, path.join(base, 'db'));
            const { ws, db } = await open(root, path.join(base, 'db'));
            put(root, { 'util.ts': 'export function util() {}\n' });
            await ws.refresh({ force: true });
            assert.equal(await until(() => linked(db, 'util.ts'), 1500), false, 'no question yet: nothing relinked');
            assert.equal((await ws.callers('util')).total, 20);
            put(root, { 'util2.ts': 'export function util2() {}\n' });
            await ws.refresh({ force: true });
            assert.equal(await until(() => linked(db, 'util2.ts')), true, 'after a question: kept up to date');
            await ws.close();
            await db.close();
        }));

    it('leaves a table without its own row to the first question', () =>
        withEnv({ OKCODE_TEST_SYNC_BUDGET: '50', OKCODE_TEST_SYNC_STEPS: undefined, OKCODE_TEST_NO_BACKGROUND: undefined }, async () => {
            const base = area('bgall');
            const root = path.join(base, 'root');
            put(root, many(120));
            const dir = path.join(base, 'db');
            let { ws, db } = await open(root, dir);
            await ws.callers('zz');
            // as an older okcode leaves it
            await db.env('okcode_w').remove('linkfiles', '//sync');
            put(root, { 'util.ts': 'export function util() {}\n' });
            await ws.refresh({ force: true });
            const t0 = Date.now();
            await ws.close();
            const closeMs = Date.now() - t0;
            assert.equal(await linked(db, 'util.ts'), false, 'the background did not take it on');
            assert.equal(await marker(db), null);
            await db.close();
            console.log(`# close() with an untrusted table: ${closeMs} ms`);
            ({ ws, db } = await open(root, dir));
            const got = said(await ws.callers('util'));
            await ws.close();
            await db.close();
            assert.deepEqual([got], await freshAnswers(base, root, [['callers', 'util']], 'all'));
        }));

    it('close() stops a step between chunks, and a question settling then gets a clear error', () =>
        withEnv({ OKCODE_TEST_SYNC_BUDGET: '1000', OKCODE_TEST_SYNC_CHUNK: '5', OKCODE_TEST_CHUNK_DELAY_MS: '100', OKCODE_TEST_SYNC_STEPS: undefined, OKCODE_TEST_NO_BACKGROUND: undefined }, async () => {
            const base = area('bgstop');
            const root = path.join(base, 'root');
            put(root, many(150));
            const dir = path.join(base, 'db');
            let { ws, db } = await open(root, dir);
            await ws.callers('zz');
            put(root, { 'util.ts': 'export function util() {}\n' });
            await ws.refresh({ force: true });
            // the step has listed its work (151 files, 31 chunks of 5) and is resolving it
            assert.ok(await until(async () => String(await marker(db)).startsWith('q:')));
            await new Promise((r) => setTimeout(r, 350));
            await ws.close();
            const m = await marker(db);
            const left = JSON.parse(m.slice(2)).p.length;
            const done = 151 - left;
            console.log(`# close() mid-step: ${done} file(s) resolved, ${left} left pending`);
            assert.ok(left > 0 && left < 151, m.slice(0, 80));
            assert.equal(done % 5, 0, 'stopped at a chunk boundary');
            assert.ok(done <= 5 * 12, `${done} resolved: it did not run on after close`);
            await db.close();
            // a question's own settle, stopped by close
            ({ ws, db } = await open(root, dir));
            put(root, { 'util.ts': null });
            await ws.refresh({ force: true });
            const q = ws.callers('other').then(() => 'answered', (e) => e.code);
            await new Promise((r) => setTimeout(r, 400));
            await ws.close();
            assert.equal(await q, 'OKCODE_CLOSED');
            await db.close();
            // the next process answers as a fresh build does
            assert.deepEqual(await withEnv({ OKCODE_TEST_CHUNK_DELAY_MS: undefined }, () => child(root, dir)), await fresh(base, root, 'stop'));
        }));
});


// Per language: the files a resolver could pick for a few importers, added and deleted at random; after each round
// the kept-up-to-date table must equal a fresh build's.
describe('relinking, fuzz per language', () => {
    const ts = (n) => `export function ${n}() {}\nexport default function d${n}() {}\n`;
    const LANGS = {
        typescript: {
            base: {
                'tsconfig.json': '{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["src/*", "alt/*"], "@org/*": ["libs/*/src/index.ts"], "~/*": ["pkgs/*/src"], "@one": ["one/impl.ts"] } } }\n',
                'src/app.ts': "import { f } from './lib';\nimport { g } from '@/lib/g';\nimport { h } from '@org/x';\nimport { k } from '~/x';\nimport { o } from '@one';\nimport { j } from './j.js';\nimport { b } from 'root';\nexport function app() { f(); g(); h(); k(); o(); j(); b(); on(f); }\n",
                'src/use.js': "const { f } = require('./lib');\nfunction use() { f(); }\nmodule.exports = { use };\n",
                'src/bar.ts': "export * from './lib';\nexport { g } from './lib/g';\n",
                'src/viabar.ts': "import { f, g } from './bar';\nexport function viabar() { f(); g(); }\n",
            },
            pool: { 'src/lib.ts': ts('f'), 'src/lib.js': 'export function f() {}\n', 'src/lib/index.ts': ts('f'), 'src/lib/index.js': 'export function f() {}\n', 'src/lib.d.ts': 'export declare function f(): void;\n', 'src/lib/g.ts': ts('g'), 'alt/lib/g.ts': ts('g'), 'alt/lib/g/index.ts': ts('g'), 'libs/x/src/index.ts': ts('h'), 'pkgs/x/src/index.ts': ts('k'), 'pkgs/x/src.ts': ts('k'), 'one/impl.ts': ts('o'), 'src/j.ts': ts('j'), 'src/j.js': 'export function j() {}\n', 'src/j.tsx': ts('j'), 'root.ts': ts('b'), 'root/index.ts': ts('b'), 'src/tsconfig.json': '{ "compilerOptions": { "baseUrl": "..", "paths": { "@/*": ["alt/*"] } } }\n' },
        },
        python: {
            base: { 'p/q/a.py': 'from .. import x\nfrom ..m import f\nfrom . import s\nfrom .s import t\nimport p.m as pm\nfrom w import z\nimport w.sub as ws\n\ndef a():\n    x()\n    f()\n    s.t()\n    t()\n    pm.f()\n    z()\n    ws.u()\n    apply(f)\n' },
            pool: { 'p/__init__.py': 'def x():\n    pass\n', 'p/q/__init__.py': 'def t():\n    pass\n', 'p/m.py': 'def f():\n    pass\n', 'p/m/__init__.py': 'def f():\n    pass\n', 'p/q/s.py': 'def t():\n    pass\n', 'p/q/s/__init__.py': 'def t():\n    pass\n', 'p/x.py': 'def y():\n    pass\n', 'w.py': 'def z():\n    pass\n', 'w/__init__.py': 'def z():\n    pass\n', 'w/sub.py': 'def u():\n    pass\n', 'lib/w/__init__.py': 'def z():\n    pass\n', 'lib/w/sub.py': 'def u():\n    pass\n', 'lib/setup.py': '', 'setup.py': '', 'far/pyproject.toml': '[project]\n', 'far/w.py': 'def z():\n    pass\n', 'src/w.py': 'def z():\n    pass\n' },
        },
        php: {
            base: {
                'composer.json': '{"autoload":{"psr-4":{"App\\\\":"src/","App\\\\Alt\\\\":"alt/"}}}\n',
                'a/m.php': "<?php\nuse App\\K;\nuse App\\Alt\\L;\nrequire 'inc/x.php';\nrequire __DIR__ . '/../lib/y.php';\nrequire_once 'z';\nfunction m() {\n  xf();\n  yf();\n  K::go();\n  L::go();\n}\n",
            },
            pool: { 'a/inc/x.php': '<?php\nfunction xf() {}\n', 'inc/x.php': '<?php\nfunction xg() {}\n', 'lib/y.php': '<?php\nfunction yf() {}\n', 'a/z.php': '<?php\n', 'z.php': '<?php\n', 'src/K.php': '<?php\nnamespace App;\nclass K {\n  static function go() {}\n}\n', 'alt/L.php': '<?php\nnamespace App\\Alt;\nclass L {\n  static function go() {}\n}\n', 'src/Alt/L.php': '<?php\nnamespace App\\Alt;\nclass L {\n  static function go() {}\n}\n', 'dup.php': '<?php\nfunction xf() {}\n' },
        },
        go: {
            base: { 'go.mod': 'module ex.com/m\n', 'cmd/main.go': 'package main\nimport "ex.com/m"\nimport "ex.com/m/p"\nimport q "ex.com/m/p/q"\nfunc main() { m.Root(); p.A(); p.B(); q.C() }\n' },
            pool: { 'go.mod': 'module ex.com/zz\n', 'cmd/go.mod': 'module ex.com/m\n', 'p/go.mod': 'module ex.com/m/p\n', 'cmd/p/a.go': 'package p\nfunc A() {}\n', 'root.go': 'package m\nfunc Root() {}\n', 'root2.go': 'package m\nfunc Other() {}\n', 'p/a.go': 'package p\nfunc A() {}\n', 'p/b.go': 'package p\nfunc B() {}\n', 'p/b_test.go': 'package p\nfunc T() {}\n', 'p/q/c.go': 'package q\nfunc C() {}\n' },
        },
        rust: {
            base: { 'src/lib.rs': 'mod util;\nmod a;\nuse crate::util::f;\npub fn g() { f(); }\n', 'src/z.rs': 'use crate::util::f;\npub fn z() { f(); }\n', 'src/a/b.rs': 'use super::h;\nuse crate::util::f;\npub fn bb() { h(); f(); }\n', 'src/a/b/c.rs': 'use crate::util::f;\nuse super::bb;\npub fn cc() { f(); bb(); }\n' },
            pool: { 'src/util.rs': 'pub fn f() {}\n', 'src/util/mod.rs': 'pub fn f() {}\n', 'src/a.rs': 'mod b;\npub fn h() {}\n', 'src/a/mod.rs': 'mod b;\npub fn h() {}\n', 'src/a/b.rs': 'mod c;\nuse super::h;\npub fn bb() { h(); }\n', 'src/main.rs': 'mod z;\nmod util;\nfn main() {}\n', 'src/lib.rs': 'mod util;\nmod z;\nuse crate::util::f;\npub fn g() { f(); }\n', 'x/src/lib.rs': 'mod y;\n', 'x/src/y.rs': 'use crate::w::k;\npub fn y() { k(); }\n', 'x/src/w.rs': 'pub fn k() {}\n' },
        },
        java: {
            base: { 'a/Use.java': 'package a;\nimport b.Thing;\nimport c.*;\nimport static b.Thing.go;\nclass Use extends Thing {\n  void u() { Thing.go(); go(); Other.run(); }\n}\n' },
            pool: { 'b/Thing.java': 'package b;\npublic class Thing {\n  static void go() {}\n}\n', 'b2/Thing.java': 'package b;\npublic class Thing {\n  static void go() {}\n}\n', 'c/Other.java': 'package c;\npublic class Other {\n  static void run() {}\n}\n', 'c/More.java': 'package c;\npublic class More {}\n', 'b/Extra.java': 'package b;\npublic class Extra {}\n' },
        },
        csharp: {
            base: { 'Use.cs': 'using A.B;\nusing X = C.D.Thing;\nclass Use : Base {\n  void U() { X.Go(); Other.Run(); }\n}\n' },
            pool: { 'ab.cs': 'namespace A.B {\n  public class Other { public static void Run() {} }\n}\n', 'ab2.cs': 'namespace A.B {\n  public class Base {}\n}\n', 'cd.cs': 'namespace C.D {\n  public class Thing { public static void Go() {} }\n}\n', 'cd2.cs': 'namespace C.D {\n  public class Thing { public static void Go() {} }\n}\n' },
        },
        c: {
            base: { 'src/main.c': '#include "foo.h"\n#include "sub/bar.h"\n#include <lib/x.h>\nint main() { foo(); return 0; }\n', 'src/app.cpp': '#include "foo.hpp"\n#include <y.h>\nint go() { return 0; }\n' },
            pool: { 'src/foo.h': 'int foo(void);\n', 'foo.h': 'int foo(void);\n', 'src/sub/bar.h': 'int bar(void);\n', 'sub/bar.h': 'int bar(void);\n', 'include/lib/x.h': 'int x(void);\n', 'include/y.h': 'int y(void);\n', 'a/include/y.h': 'int y(void);\n', 'a/include/lib/x.h': 'int x(void);\n', 'src/foo.hpp': 'int f();\n', 'foo.hpp': 'int f();\n' },
        },
    };
    const ROUNDS = Number(process.env.OKCODE_FUZZ_ROUNDS || 14);
    for (const [lang, { base: start, pool }] of Object.entries(LANGS)) {
        it(lang, async () => {
            let s = Number(process.env.OKCODE_FUZZ_SEED || 11);
            const r = (n) => Math.floor(((s = (s * 1103515245 + 12345) & 0x7fffffff) / 0x7fffffff) * n) % n;
            const base = area(`fuzz-${lang}`);
            const root = path.join(base, 'root');
            put(root, start);
            const db = path.join(base, 'db');
            await child(root, db);
            const rels = Object.keys(pool);
            const log = [];
            for (let i = 0; i < ROUNDS; i++) {
                const did = [];
                for (let k = 1 + r(2); k > 0; k--) {
                    const rel = rels[r(rels.length)];
                    const there = fs.existsSync(path.join(root, rel)) && fs.readFileSync(path.join(root, rel), 'utf8') === pool[rel];
                    apply(root, [rel, there ? (start[rel] ?? null) : pool[rel]]);
                    did.push(`${there ? '-' : '+'}${rel}`);
                }
                log.push(did.join(' '));
                assert.deepEqual(await child(root, db), await fresh(base, root, i), `${lang} round ${i}: ${log.join(' | ')}`);
            }
        });
    }
});

describe('waiting for another process', () => {
    it('gives up after a bounded wait with a retryable error naming the holder; the next try answers', () =>
        withEnv({ OKCODE_TEST_LOCK_WAIT_MS: '400', OKCODE_TEST_NO_BACKGROUND: '1' }, async () => {
            const base = area('lockwait');
            const root = path.join(base, 'root');
            put(root, { 'o.ts': 'export function other() {}\n', 'c.ts': "import { other } from './o';\nexport function c() { other(); }\n" });
            const dir = path.join(base, 'db');
            const w = await openWs(root, dir);
            const lock = path.join(dir, 'okcode_w.links.lock');
            const hold = spawn('flock', ['-o', '-x', lock, 'sh', '-c', `printf 'process 77: first build of the call graph' > '${lock}'; echo held; exec sleep 60`], { stdio: ['ignore', 'pipe', 'ignore'] });
            await new Promise((res) => hold.stdout.once('data', res));
            const t = Date.now();
            await assert.rejects(w.ws.callers('other'), (e) => e.code === 'OKCODE_BUSY' && /process 77: first build/.test(e.message) && /try again/.test(e.message));
            assert.ok(Date.now() - t >= 400);
            // questions that read no link rows do not wait
            assert.ok((await w.ws.find('other')).length > 0);
            const gone = new Promise((res) => hold.once('exit', res));
            hold.kill('SIGKILL');
            await gone;
            assert.equal((await w.ws.callers('other')).total, 1);
            // nothing to do: no lock is taken at all
            const hold2 = spawn('flock', ['-o', '-x', lock, 'sh', '-c', 'echo held; exec sleep 60'], { stdio: ['ignore', 'pipe', 'ignore'] });
            await new Promise((res) => hold2.stdout.once('data', res));
            assert.equal((await w.ws.callers('other')).total, 1);
            const gone2 = new Promise((res) => hold2.once('exit', res));
            hold2.kill('SIGKILL');
            await gone2;
            await w.close();
        }));
});
