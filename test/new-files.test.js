'use strict';
// New, renamed, moved and deleted files are seen without a sync (docs/DESIGN.md §6): after every random
// step a long-lived workspace must say what a workspace opened that moment says.

const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawn } = require('child_process');
const OKDB = require('@kedem/okdb');
const { openWorkspace } = require('../lib/workspace');
const { openStore } = require('../lib/store');
const { localFs, shell } = require('../lib/access');
const { tmpRoot } = require('./fixtures/code-fixture');

const bases = [];
const dbs = [];
after(async () => {
    for (const d of dbs) await d.close().catch(() => {});
    for (const b of bases) {
        spawnSyncQuiet('chmod', ['-R', 'u+rwX', b]);
        fs.rmSync(b, { recursive: true, force: true });
    }
});
const spawnSyncQuiet = (c, a) => require('child_process').spawnSync(c, a, { stdio: 'ignore' });
function dir(name) {
    const { base, root } = tmpRoot(name);
    bases.push(base);
    fs.mkdirSync(root, { recursive: true });
    return root;
}
const put = (root, rel, text) => {
    fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
    fs.writeFileSync(path.join(root, rel), text);
};
const L = shell.localRunner('bash');
const bb = ['/usr/bin/busybox', '/bin/busybox'].find((p) => fs.existsSync(p));
let bbDir = null;
function busyboxPath(which) {
    const d = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-bb-'));
    bases.push(d);
    for (const a of which) fs.symlinkSync(bb, path.join(d, a));
    return d;
}
const FACADES = [
    ['localFs', (root) => localFs(root)],
    ['bash', (root) => shell({ root, run: L })],
    ['bash, no files0', (root) => shell({ root, run: (s, i) => L(s.replaceAll('find -L -files0-from', 'false'), i) })],
    ['bash, no GNU find', (root) => {
        bbDir ||= busyboxPath(['find', 'stat', 'base64', 'sha1sum', 'head', 'xargs', 'dirname']);
        return shell({ root, run: (s, i) => L(`PATH=${bbDir}:$PATH\n${s}`, i) });
    }, !bb && 'no busybox'],
    ['bash, GNU stat only', (root) => {
        const d = busyboxPath(['find']);
        return shell({ root, run: (s, i) => L(`PATH=${d}:$PATH\n${s}`, i) });
    }, !bb && 'no busybox'],
];
const OPT = { freshnessWindowMs: 0 };
const snapshot = async (ws) => {
    const r = await ws.files({ limit: 5000 });
    return r.files.map((f) => `${f.file} ${f.size} ${f.hash}`).sort();
};
const grepped = async (ws, p) => (await ws.grep(p, { output: 'files', maxFiles: 5000 })).files.map((f) => `${f.file} ${f.count}`).sort();

function rng(seed) {
    let x = seed;
    return (n) => {
        x = (Math.imul(x, 1103515245) + 12345) & 0x7fffffff;
        return (x >>> 8) % n;
    };
}

// One random change to the tree. Returns what it did, for the failure message.
// `aged`: .gitignore gets an old mtime, so it is settled at once and the checks stay incremental.
function step(root, r, i, aged) {
    const dirs = ['.'];
    const files = [];
    const walk = (d) => {
        let es = [];
        try {
            es = fs.readdirSync(path.join(root, d), { withFileTypes: true });
        } catch {}
        for (const e of es) {
            const p = path.join(d, e.name);
            if (e.isDirectory()) {
                dirs.push(p);
                walk(p);
            } else files.push(p);
        }
    };
    walk('.');
    const D = () => dirs[r(dirs.length)];
    const F = () => files[r(files.length)] || 'none';
    const at = (p) => path.join(root, p);
    const name = () => ['a', 'b', 'sub', 'dist', 'node_modules', '.cache', '.github', 'ign', 'x y', 'new\nline', '-dash', 'é'][r(12)];
    // Every text is of its own length: a same-size edit within a second is beyond whole-second mtimes.
    const text = () => `const token_${i} = 'alpha ${'z'.repeat(i * 41 + r(40))}';\n`;
    const k = r(22);
    const go = {
        0: () => { const p = path.join(D(), `n${i}.js`); fs.writeFileSync(at(p), text()); return `create ${p}`; },
        1: () => { const p = path.join(D(), name(), name(), `deep${i}.js`); put(root, p, text()); return `create deep ${p}`; },
        2: () => { const p = F(); fs.appendFileSync(at(p), text()); return `edit ${p}`; },
        3: () => { const p = F(); fs.unlinkSync(at(p)); return `delete ${p}`; },
        4: () => { const [a, b] = [F(), path.join(D(), `r${i}.js`)]; fs.renameSync(at(a), at(b)); return `rename ${a} ${b}`; },
        5: () => { const [a, b] = [D(), path.join(D(), `m${i}`)]; fs.renameSync(at(a), at(b)); return `move dir ${a} ${b}`; },
        6: () => { const a = D(); if (a === '.') throw 0; fs.rmSync(at(a), { recursive: true }); return `rm -r ${a}`; },
        7: () => { const t = ['ign/', '*.log', 'n1*', '', '/sub', 'b/', 'deep*.js\nign'][r(7)]; fs.writeFileSync(at('.gitignore'), `${t}\n# ${i}\n`); if (aged) fs.utimesSync(at('.gitignore'), 1.2e9 + i, 1.2e9 + i); return `.gitignore ${t}`; },
        8: () => { fs.rmSync(at('.gitignore'), { force: true }); return 'rm .gitignore'; },
        9: () => { const p = path.join(D(), `link${i}`); fs.symlinkSync(path.relative(path.dirname(at(p)), at(D())) || '.', at(p)); return `symlink dir ${p}`; },
        10: () => { const p = path.join(D(), `flink${i}.js`); fs.symlinkSync(at(F()), at(p)); return `symlink file ${p}`; },
        11: () => { const a = D(); if (a === '.') throw 0; fs.rmSync(at(a), { recursive: true }); fs.writeFileSync(at(a), text()); return `dir to file ${a}`; },
        12: () => { const a = F(); fs.unlinkSync(at(a)); put(root, path.join(a, 'in.js'), text()); return `file to dir ${a}`; },
        13: () => { const [a, b] = [D(), D()]; if (a === '.' || b === '.' || a === b || a.startsWith(b) || b.startsWith(a)) throw 0; const t = at(`swap${i}`); fs.renameSync(at(a), t); fs.renameSync(at(b), at(a)); fs.renameSync(t, at(b)); return `swap ${a} ${b}`; },
        14: () => { const [a, b] = [D(), path.join(D(), `cp${i}`)]; if (a === '.' || b.startsWith(a)) throw 0; spawnSyncQuiet('cp', ['-a', '--', at(a), at(b)]); return `cp -a ${a} ${b}`; },
        15: () => { const a = D(); const st = fs.statSync(at(a)); const p = path.join(a, `back${i}.js`); fs.writeFileSync(at(p), text()); fs.utimesSync(at(a), st.atime, st.mtime); return `create ${p}, dir mtime put back`; },
        16: () => { const a = D(); fs.utimesSync(at(a), 4e9, 4e9); fs.writeFileSync(at(path.join(a, `fut${i}.js`)), text()); return `future ${a}`; },
        17: () => { const a = D(); if (a === '.') throw 0; fs.chmodSync(at(a), 0); return `chmod 0 ${a}`; },
        18: () => { for (const a of dirs) fs.chmodSync(at(a), 0o755); return 'chmod back'; },
        19: () => { const a = D(); const p = path.join(a, `tmp${i}.js`); fs.writeFileSync(at(p), text()); fs.unlinkSync(at(p)); return `create and delete ${p}`; },
        20: () => { const a = D(); if (a === '.') throw 0; const t = at(`away${i}`); fs.renameSync(at(a), t); fs.symlinkSync(t, at(a)); return `dir ${a} to symlink`; },
        21: () => { const p = path.join(D(), 'logo.png'); fs.writeFileSync(at(p), Buffer.alloc(4 + i, i)); return `binary ${p}`; },
    }[k];
    try {
        return go();
    } catch {
        return `(nothing: ${k})`;
    }
}

describe('a long-lived workspace agrees with one just opened, after every step', () => {
    for (const [name, make, skip] of FACADES) {
        it(name, { skip: skip || false, timeout: 600_000 }, async () => {
            for (let seed = 1; seed <= (name === 'localFs' ? 8 : 2); seed++) {
                const root = dir('nf');
                for (let i = 0; i < 25; i++) put(root, `${['', 'a/', 'a/b/', 'c/', 'c/d/e/'][i % 5]}f${i}.js`, `const token_f${i} = 'alpha';\n`);
                fs.mkdirSync(path.join(root, 'empty/deeper'), { recursive: true });
                const ws = await openWorkspace({ id: 'x', access: make(root), options: OPT });
                await ws.refresh();
                const r = rng(seed * 7919);
                const log = [];
                for (let i = 0; i < (name === 'localFs' ? 120 : 45); i++) {
                    for (let k = 1 + r(3); k > 0; k--) log.push(step(root, r, i, seed % 2 === 1));
                    const truth = await openWorkspace({ id: 't', access: localFs(root), options: OPT });
                    await truth.refresh();
                    const verb = r(3);
                    const why = () => `${name} seed ${seed} step ${i}: ${log.slice(-6).join(' | ')}`;
                    if (verb === 0) assert.deepEqual(await grepped(ws, 'alpha'), await grepped(truth, 'alpha'), why());
                    assert.deepEqual(await snapshot(ws), await snapshot(truth), why());
                    if (verb === 1) assert.deepEqual((await ws.glob('**/*.js', {})).files.map((f) => f.file ?? f), (await truth.glob('**/*.js', {})).files.map((f) => f.file ?? f), why());
                }
                spawnSyncQuiet('chmod', ['-R', 'u+rwX', root]);
            }
        });
    }
});

describe('same-tick changes', () => {
    for (const [name, make, skip] of FACADES) {
        it(name, { skip: skip || false }, async () => {
            const root = dir('tick');
            put(root, 'd/first.js', 'x_alpha');
            const ws = await openWorkspace({ id: 'x', access: make(root), options: OPT });
            await ws.refresh();
            const n = name === 'localFs' ? 400 : 25;
            for (let i = 0; i < n; i++) {
                fs.writeFileSync(path.join(root, 'd', `t${i}.js`), `tick_${i}_`);
                assert.equal((await ws.grep(`tick_${i}_`, {})).total.files, 1, `${i}`);
            }
        });
    }
    it('a directory settles, and then costs no listing', async () => {
        const root = dir('settle');
        put(root, 'd/first.js', 'x_alpha');
        const c = counting(localFs(root));
        const ws = await openWorkspace({ id: 'x', access: c.access, options: OPT });
        await ws.refresh();
        await ws.grep('alpha');
        const early = c.n.listDirs;
        assert.ok(early >= 2, 'young directories are listed again');
        await new Promise((r) => setTimeout(r, 2700));
        await ws.grep('alpha');
        const settled = c.n.listDirs;
        for (let i = 0; i < 5; i++) await ws.grep('alpha');
        assert.equal(c.n.listDirs, settled);
        fs.writeFileSync(path.join(root, 'd/second.js'), 'x_alpha');
        assert.equal((await ws.grep('alpha')).total.files, 2);
    });
});

// A facade of its own (no shipped tag) that counts, can be slowed and can fail.
function counting(inner) {
    const n = { statTree: 0, listDirs: 0, stat: 0, list: 0, read: 0 };
    const s = { fail: null, delay: 0 };
    const access = { ...inner };
    for (const m of Object.keys(n)) {
        access[m] = async (...a) => {
            n[m]++;
            if (s.delay) await new Promise((r) => setTimeout(r, s.delay));
            if (s.fail && s.fail(m)) {
                const f = s.fail(m);
                if (f === 'null') return null;
                if (f === 'empty') return m === 'statTree' ? { files: new Map(), dirs: new Map() } : { files: [], dirs: [] };
                throw new Error('unreachable');
            }
            return inner[m](...a);
        };
    }
    return { access, n, s };
}

async function stored(access, base) {
    const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
    await db.open();
    dbs.push(db);
    return { db, ws: await openWorkspace({ id: 'x', access, store: await openStore({ db, id: 'x', access }), options: OPT }) };
}

it('every verb sees a new, a renamed and a deleted file; find sees outside edits to files it did not name', async () => {
    const root = dir('verbs');
    put(root, 'a.js', 'function oldName() { return helper(); }\nmodule.exports = { oldName };\n');
    put(root, 'b.js', "const { oldName } = require('./a');\nfunction user() { return oldName(); }\nmodule.exports = { user };\n");
    const { ws } = await stored(localFs(root), path.dirname(root));
    await ws.refresh();
    put(root, 'sub/new.js', "const { oldName } = require('../a');\nfunction brandNew() { return oldName(); }\nmodule.exports = { brandNew };\n");
    assert.equal((await ws.readFile('sub/new.js')).ok, true);
    const names = (r) => (Array.isArray(r) ? r : r.results || r.hits || r.items || []).map((h) => `${h.file}:${h.name}`);
    assert.ok(names(await ws.find('brandNew')).includes('sub/new.js:brandNew'));
    assert.ok(JSON.stringify(await ws.outline('sub/new.js')).includes('brandNew'));
    assert.ok(JSON.stringify(await ws.callers('oldName')).includes('sub/new.js'));
    assert.ok((await ws.glob('**/new.js', {})).total === 1);
    assert.ok(JSON.stringify(await ws.files({})).includes('sub/new.js'));
    assert.equal((await ws.grep('brandNew()', {})).total.files, 1);
    // an edit elsewhere gives a name find did not know
    put(root, 'b.js', 'function editedOutside() { return 1; }\nmodule.exports = { editedOutside };\n');
    assert.ok(names(await ws.find('editedOutside')).includes('b.js:editedOutside'));
    assert.ok(!JSON.stringify(await ws.callers('oldName')).includes('"b.js"'));
    fs.renameSync(path.join(root, 'sub'), path.join(root, 'moved'));
    assert.deepEqual(names(await ws.find('brandNew')).filter((x) => x.endsWith(':brandNew')), ['moved/new.js:brandNew']);
    assert.equal((await ws.readFile('sub/new.js')).ok, false);
    fs.rmSync(path.join(root, 'moved'), { recursive: true });
    assert.ok(!names(await ws.find('brandNew')).some((x) => x.endsWith(':brandNew')));
    await ws.close();
});

it('find pays once per window; grep always looks; a read of a missing file looks at once', async () => {
    const root = dir('window');
    put(root, 'a.js', 'function one() {}\n');
    const c = counting(localFs(root));
    const ws = await openWorkspace({ id: 'x', access: c.access, options: { freshnessWindowMs: 1500 } });
    await ws.refresh();
    await ws.find('one');
    c.n.statTree = 0;
    for (let i = 0; i < 10; i++) await ws.find('one');
    assert.equal(c.n.statTree, 0);
    await ws.grep('one');
    await ws.grep('one');
    assert.equal(c.n.statTree, 2);
    put(root, 'late.js', 'function late() {}\n');
    assert.equal((await ws.readFile('late.js')).ok, true);
    await new Promise((r) => setTimeout(r, 1600));
    put(root, 'later.js', 'function later() {}\n');
    assert.ok(JSON.stringify(await ws.find('later')).includes('later.js'));
});

it('concurrent calls share a check, never one that began before they did', async () => {
    const root = dir('conc');
    for (let i = 0; i < 30; i++) put(root, `d${i % 4}/f${i}.js`, `alpha ${i}`);
    // (bash: its transport has threads of its own; more than three calls at once through a JS wrapper of
    // localFs fill libuv's pool and wait for each other, whatever they do.)
    const c = counting(shell({ root, run: L }));
    const ws = await openWorkspace({ id: 'x', access: c.access, options: OPT });
    await ws.refresh();
    assert.equal(c.n.list, 0);
    c.n.statTree = 0;
    c.s.delay = 60;
    const first = Array.from({ length: 4 }, () => ws.grep('alpha'));
    await new Promise((r) => setTimeout(r, 30)); // the first check is under way
    put(root, 'd0/during.js', 'alpha during');
    const r = await ws.grep('alpha during');
    assert.equal(r.total.files, 1);
    await Promise.all(first);
    assert.ok(c.n.statTree <= 4, `${c.n.statTree} checks for 5 calls`);
    // writers and readers at once: every grep sees all that was there when it began
    c.s.delay = 0;
    for (let i = 0; i < 60; i++) {
        put(root, `w${i % 7}/n${i}.js`, 'gamma');
        const got = await Promise.all([ws.grep('gamma', { maxFiles: 1000 }), ws.find('gamma'), ws.files({}), ws.grep('gamma', { maxFiles: 1000 })]);
        assert.equal(got[0].total.files, i + 1);
        assert.equal(got[3].total.files, i + 1);
    }
});

describe('a check that fails is never "nothing changed"', () => {
    for (const [what, fail] of [
        ['statTree rejects', (m) => m === 'statTree'],
        ['statTree answers null', (m) => m === 'statTree' && 'null'],
        ['statTree answers nothing', (m) => m === 'statTree' && 'empty'],
        ['listDirs rejects', (m) => m === 'listDirs'],
        ['listDirs answers null', (m) => m === 'listDirs' && 'null'],
        ['reads fail', (m) => m === 'read'],
    ]) {
        it(what, async () => {
            const root = dir('fail');
            for (let i = 0; i < 10; i++) put(root, `d${i % 3}/f${i}.js`, `alpha ${i}`);
            const c = counting(localFs(root));
            const { ws } = await stored(c.access, path.dirname(root)); // with a store, grep trusts a good check
            await ws.refresh();
            await ws.flush();
            await ws.grep('alpha'); // texts cached: a check that wrongly said "fine" would serve them
            put(root, 'd1/new.js', 'alpha new');
            put(root, 'd1/f1.js', 'beta instead');
            fs.unlinkSync(path.join(root, 'd2/f2.js'));
            c.s.fail = fail;
            const during = await ws.grep('alpha', { maxFiles: 100 }).catch(() => null);
            // An edit to a known file is found by the stat path, as before the check existed.
            if (during && !fail('read')) assert.ok(!during.files.some((f) => ['d1/f1.js', 'd2/f2.js'].includes(f.file)), what);
            c.s.fail = null;
            const then = (await ws.grep('alpha', { maxFiles: 100 })).files.map((f) => f.file).sort();
            assert.deepEqual(then, fs.readdirSync(root).flatMap((d) => fs.readdirSync(path.join(root, d)).map((f) => `${d}/${f}`)).filter((f) => fs.readFileSync(path.join(root, f), 'utf8').includes('alpha')).sort());
        });
    }
    it('a listing cut on the way (bash)', async () => {
        const root = dir('cut');
        for (let i = 0; i < 200; i++) put(root, `d${i % 20}/f${i}.js`, 'alpha');
        let cut = 0;
        const run = async (s, i) => {
            const o = await L(s, i);
            if (!cut) return o;
            return cut === 1 ? o.slice(0, o.length >> 1) : cut === 2 ? '' : Promise.reject(new Error('gone'));
        };
        const ws = await openWorkspace({ id: 'x', access: shell({ root, run }), options: OPT });
        await ws.refresh();
        for (cut of [1, 2, 3]) {
            put(root, `d3/new${cut}.js`, 'alpha');
            const was = cut;
            await ws.grep('alpha').catch(() => {});
            await ws.files({});
            cut = 0;
            assert.equal((await ws.grep('alpha', { maxFiles: 1000 })).total.files, 200 + was);
        }
    });
    it('the root itself gone, and back', async () => {
        const root = dir('gone');
        put(root, 'a.js', 'alpha');
        for (const make of [localFs, (r) => shell({ root: r, run: L })]) {
            const ws = await openWorkspace({ id: 'x', access: make(root), options: OPT });
            await ws.refresh();
            fs.renameSync(root, `${root}-away`);
            await ws.files({});
            assert.equal((await ws.files({})).total, 1, 'kept');
            fs.renameSync(`${root}-away`, root);
            assert.equal((await ws.grep('alpha')).total.files, 1);
        }
    });
});

it('facades without it, and wrappers of the shipped ones, behave as before', async () => {
    const root = dir('plain');
    put(root, 'a.js', 'alpha');
    const inner = localFs(root);
    const { statTree, listDirs, ...without } = inner;
    for (const access of [
        { ...without, kind: 'own' },
        { ...inner, stat: (...a) => inner.stat(...a) },
        { ...inner, list: (...a) => inner.list(...a) },
    ]) {
        const ws = await openWorkspace({ id: 'x', access, options: OPT });
        await ws.refresh();
        put(root, 'later.js', 'alpha');
        assert.equal((await ws.grep('alpha')).total.files, 1);
        await ws.sync();
        assert.equal((await ws.grep('alpha')).total.files, 2);
        fs.unlinkSync(path.join(root, 'later.js'));
    }
    const off = await openWorkspace({ id: 'x', access: inner, options: { trackNewFiles: false } });
    await off.refresh();
    put(root, 'later.js', 'alpha');
    assert.equal((await off.grep('alpha')).total.files, 1);
});

it('a git-ignored tree is neither recorded nor listed', async () => {
    const root = dir('ign');
    put(root, '.gitignore', 'out/\n');
    put(root, 'a.js', 'alpha');
    for (let i = 0; i < 50; i++) put(root, `out/d${i}/x.js`, 'alpha');
    const c = counting(localFs(root));
    const dirs = [];
    const inner = c.access.statTree;
    c.access.statTree = (p, d) => (dirs.push(d), inner(p, d));
    const ws = await openWorkspace({ id: 'x', access: c.access, options: OPT });
    await ws.refresh();
    await ws.grep('alpha');
    assert.deepEqual(dirs.filter((d) => d.length).at(-1), ['']);
    put(root, '.gitignore', '#\n');
    assert.equal((await ws.grep('alpha', { maxFiles: 100 })).total.files, 51);
});

it('reopen, and kill -9 in the middle of it all: what is on disk is what is found', async () => {
    const root = dir('kill');
    const base = path.dirname(root);
    for (let i = 0; i < 60; i++) put(root, `d${i % 6}/f${i}.js`, `const alpha_${i} = 1;\n`);
    const code = `
        const OKDB = require(${JSON.stringify(require.resolve('@kedem/okdb'))});
        const { openWorkspace } = require(${JSON.stringify(require.resolve('../lib/workspace'))});
        const { openStore } = require(${JSON.stringify(require.resolve('../lib/store'))});
        const { localFs } = require(${JSON.stringify(require.resolve('../lib/access'))});
        const fs = require('fs');
        (async () => {
            const db = new OKDB(${JSON.stringify(path.join(base, 'okdb'))}, { auth: { open: true } });
            await db.open();
            const access = localFs(${JSON.stringify(root)});
            const ws = await openWorkspace({ id: 'x', access, store: await openStore({ db, id: 'x', access }), options: { freshnessWindowMs: 0 } });
            await ws.refresh();
            process.stdout.write('ready\\n');
            for (let i = 0; ; i++) {
                fs.mkdirSync(${JSON.stringify(root)} + '/k' + (i % 9), { recursive: true });
                fs.writeFileSync(${JSON.stringify(root)} + '/k' + (i % 9) + '/n' + (i % 40) + '.js', 'const alpha_k' + i + ' = 1;');
                if (i % 5 === 4) fs.rmSync(${JSON.stringify(root)} + '/k' + (i % 9), { recursive: true });
                await ws.grep('alpha');
                process.stdout.write('.');
            }
        })().catch((e) => { console.error(e); process.exit(1); });`;
    for (let round = 0; round < 4; round++) {
        const p = spawn(process.execPath, ['-e', code], { stdio: ['ignore', 'pipe', 'ignore'] });
        await new Promise((res, rej) => {
            let n = 0;
            p.stdout.on('data', (d) => {
                n += String(d).split('.').length - 1;
                if (n > 12 + round * 7) p.kill('SIGKILL');
            });
            p.on('close', (c, sig) => (sig === 'SIGKILL' ? res() : rej(new Error(`child exit ${c}`))));
        });
        put(root, `while-closed-${round}/x.js`, 'const alpha_closed = 1;\n');
    }
    const { db, ws } = await stored(localFs(root), base);
    const truth = await openWorkspace({ id: 't', access: localFs(root) });
    await truth.refresh();
    await ws.refresh();
    assert.deepEqual(await grepped(ws, 'alpha'), await grepped(truth, 'alpha'));
    put(root, 'after.js', 'const alpha_after = 1;\n');
    assert.ok((await grepped(ws, 'alpha_after')).length === 1);
    await ws.close();
    void db;
});

describe('one round trip per grep, and okcode\'s own writes', () => {
    for (const [name, make] of [['localFs', (r) => localFs(r)], ['bash', (r) => shell({ root: r, run: L })]]) {
        it(`${name}: a grep makes one check and no stat of its own (narrowed or not, scoped or not)`, async () => {
            const root = dir('rt');
            for (let i = 0; i < 300; i++) put(root, `d${i % 6}/f${i}.js`, `const alpha_${i} = 1;\n`);
            const c = counting(make(root));
            const { ws } = await stored(c.access, path.dirname(root));
            await ws.refresh();
            await ws.flush();
            await new Promise((r) => setTimeout(r, 2700)); // young directories are listed until they settle
            await ws.grep('settle');
            for (const [p, o] of [['alpha_7', {}], ['^const [a-z]+_[0-9]+', { regex: true }], ['alpha_7', { paths: ['d1'] }], ['^const', { regex: true, paths: ['d1', 'd2/f2.js'] }]]) {
                await ws.grep(p, o);
                for (const k of Object.keys(c.n)) c.n[k] = 0;
                const r = await ws.grep(p, o);
                assert.ok(r.total.files > 0);
                assert.equal(c.n.statTree, 1, `${p} ${JSON.stringify(o)}`);
                assert.equal(c.n.stat, 0, `${p} ${JSON.stringify(o)}: ${JSON.stringify(c.n)}`);
                assert.equal(c.n.list + c.n.listDirs + c.n.read, 0, JSON.stringify(c.n));
            }
            // glob, and a lookup whose own check began after it arrived
            for (const k of Object.keys(c.n)) c.n[k] = 0;
            await ws.glob('d1/*.js', {});
            await ws.find('alpha_9');
            assert.equal(c.n.stat, 0, JSON.stringify(c.n));
            await ws.close();
        });
    }

    it('a scoped grep stats only its scope (and the directories above it), and sees the scope appear and move', async () => {
        const root = dir('scope');
        for (let i = 0; i < 40; i++) put(root, `a/b${i % 4}/f${i}.js`, 'alpha');
        for (let i = 0; i < 40; i++) put(root, `z/y${i % 4}/f${i}.js`, 'alpha');
        const c = counting(localFs(root));
        const seen = [];
        const st = c.access.statTree;
        c.access.statTree = (p, d) => (seen.push([p, d]), st(p, d));
        const ws = await openWorkspace({ id: 'x', access: c.access, options: OPT });
        await ws.refresh();
        await ws.grep('alpha', { paths: ['a/b1'] });
        const [p, d] = seen.at(-1);
        assert.deepEqual(p.filter((x) => x !== '.gitignore').every((x) => x.startsWith('a/b1/')), true);
        assert.equal(p.length, 11);
        assert.deepEqual([...d].sort(), ['', 'a', 'a/b1']);
        const n = async (o) => (await ws.grep('alpha', { maxFiles: 1000, ...o })).total.files;
        put(root, 'a/new/x.js', 'alpha');
        assert.equal(await n({ paths: ['a/new'] }), 1, 'the scope appeared');
        fs.renameSync(path.join(root, 'a/new'), path.join(root, 'a/moved'));
        assert.equal(await n({ paths: ['a/new'] }), 0, 'the scope moved away');
        assert.equal(await n({ paths: ['a/moved'] }), 1, 'and is found where it went');
        put(root, 'z/y1/outside.js', 'alpha');
        assert.equal(await n({ glob: '*.js', paths: ['a'] }), 41);
        assert.equal(await n({}), 82, 'outside the scope: seen by the next whole check');
        assert.equal((await ws.glob('z/y1/*.js', {})).total, 11);
        // a scoped check is never taken for a whole one (the open walk is a whole check: it ages out of the window first)
        const w = await openWorkspace({ id: 'w', access: localFs(root), options: { freshnessWindowMs: 400 } });
        await w.refresh();
        await new Promise((r) => setTimeout(r, 600));
        await w.grep('alpha', { paths: ['a'] });
        put(root, 'z/later.js', 'function laterOutside() {}');
        assert.ok(JSON.stringify(await w.find('laterOutside')).includes('z/later.js'));
    });

    it('the open walk is a whole check: a lookup right after it stats nothing more', async () => {
        const root = dir('walkcheck');
        for (let i = 0; i < 20; i++) put(root, `d${i % 3}/f${i}.js`, `function f${i}() {}\n`);
        const c = counting(localFs(root));
        let trees = 0;
        const st = c.access.statTree;
        c.access.statTree = (p, d) => (trees++, st(p, d));
        const ws = await openWorkspace({ id: 'x', access: c.access, options: { freshnessWindowMs: 60000 } });
        await ws.refresh();
        const before = trees;
        assert.ok(JSON.stringify(await ws.find('f7')).includes('d1/f7.js'));
        assert.equal(trees, before, 'no check of its own within the window');
        // grep still checks every time
        await ws.grep('function', {});
        assert.ok(trees > before);
    });

    it('a write through the workspace makes the next lookup check again, within the window', async () => {
        const root = dir('own');
        put(root, 'a.js', 'function a() { return 1; }\nmodule.exports = { a };\n');
        const inner = localFs(root);
        // an exec that also leaves a file behind (a code generator run by a check)
        const access = { ...inner, exec: async (cmd) => (fs.writeFileSync(path.join(root, 'generated.js'), 'function generatedByExec() {}\n'), inner.exec(cmd)) };
        const ws = await openWorkspace({ id: 'x', access, options: { freshnessWindowMs: 60000 } });
        await ws.refresh();
        await ws.find('a');
        await ws.syntaxCheck('a.js');
        assert.ok(JSON.stringify(await ws.find('generatedByExec')).includes('generated.js'), 'exec');
        const r = await ws.read('a');
        put(root, 'side.js', 'function sideOfEdit() {}\n'); // within the window, beside an own edit
        assert.ok((await ws.edit('a', 'function a() { return 2; }', { at: r.at })).ok);
        assert.ok(JSON.stringify(await ws.find('sideOfEdit')).includes('side.js'), 'commit');
    });
});

it('a second check after a miss stats for itself: an edit in an unchanged folder is read', async () => {
    const root = dir('miss2');
    put(root, 'sub/a.js', 'function oldA() { return 1; }\n');
    const ws = await openWorkspace({ id: 'x', access: localFs(root), options: { freshnessWindowMs: 0 } });
    await ws.refresh();
    await ws.find('oldA');
    await new Promise((r) => setTimeout(r, 2700)); // settled: the folder's key will not move
    fs.writeFileSync(path.join(root, 'sub/a.js'), 'function newA() { return 22; }\n');
    // outline checks, misses the symbol, checks again (freshen_miss) and retries
    const o = await ws.outline('sub/a.js#newA');
    assert.ok(JSON.stringify(o).includes('newA'), JSON.stringify(o).slice(0, 300));
    assert.ok((await ws.readFile('sub/a.js')).body.includes('return 22'));
});

for (const [name, make] of [['localFs', (r) => localFs(r)], ['bash', (r) => shell({ root: r, run: L })]]) {
    it(`${name}: grep paths with a backslash are scoped as the matcher reads them`, async () => {
        const root = dir('bslash');
        put(root, 'src/sub/a.js', 'alpha_one\n');
        const ws = await openWorkspace({ id: 'x', access: make(root), options: OPT });
        await ws.refresh();
        await ws.grep('alpha', { paths: ['src\\sub'] });
        put(root, 'src/sub/b.js', 'alpha_two\n');
        fs.writeFileSync(path.join(root, 'src/sub/a.js'), 'changed_one\n');
        const r = await ws.grep('alpha', { paths: ['src\\sub'], maxFiles: 10 });
        assert.deepEqual(r.files.map((f) => f.file), ['src/sub/b.js']);
    });
}

// The reviewer's probes P1 and P2 (re-review of 030b032).
it('P1: a miss check re-reads what it saw moved, and find in the window sees it', async () => {
    const root = dir('p1');
    put(root, 'sub/a.js', 'function oldA() { return 1; }\n');
    put(root, 'b.js', 'function b() {}\n');
    const inner = localFs(root);
    let hook = null;
    const access = { ...inner, statTree: async (p, d) => { const r = await inner.statTree(p, d); if (hook) { const h = hook; hook = null; h(); } return r; } };
    const ws = await openWorkspace({ id: 'p1', access, options: { freshnessWindowMs: 1500 } });
    await ws.refresh();
    await ws.find('oldA');
    await new Promise((r) => setTimeout(r, 3000)); // settled, and out of the window
    await ws.grep('oldA');
    await ws.readFile('sub/a.js');
    await new Promise((r) => setTimeout(r, 1700));
    // changed right after the outline's own check: its miss check is the one that sees it
    hook = () => { put(root, 'sub/a.js', 'function brandNewA() { return 22222; }\n'); put(root, 'new.js', 'function fresh() {}\n'); };
    await ws.outline('new.js');
    assert.ok(JSON.stringify(await ws.find('brandNewA')).includes('a.js'), 'find within the window sees the edit the miss check saw');
    await ws.close();
});

for (const [name, mk] of [['localFs', (r) => localFs(r)], ['bash', (r) => shell({ root: r, run: L })]]) {
    it(`P2 ${name}: grep paths with a backslash`, async () => {
        const root = dir('p2');
        put(root, 'src/sub/x.js', 'alpha\n');
        put(root, 'other.js', 'alpha\n');
        const ws = await openWorkspace({ id: 'p2', access: mk(root), options: { freshnessWindowMs: 0 } });
        await ws.refresh();
        await new Promise((r) => setTimeout(r, 3000));
        await ws.grep('alpha', { paths: ['src\\sub'] });
        put(root, 'src/sub/x.js', 'beta beta\n');
        put(root, 'src/sub/y.js', 'beta\n');
        assert.equal((await ws.grep('beta', { paths: ['src\\sub'] })).total.files, 2);
        await ws.close();
    });
}
