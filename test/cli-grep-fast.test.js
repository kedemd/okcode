'use strict';
// The CLI's store-less grep (crates/okcode-cli/src/fastgrep.rs) answers exactly as the indexed grep: the same JSON but
// for the fields that say how (via, candidates, indexed, elapsedMs, timing), the same text, with every flag that shapes
// the answer (caps, paging, totals, context, globs, paths, output modes); and the same per-file counts as rg. It reads
// the files as they are on disk (a file changed, created or deleted just before is seen), and the `at` of a hit is the
// one `edit --at` accepts.
const { describe, it, before, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawnSync } = require('child_process');
const crypto = require('crypto');
const { rmShm } = require('./helpers/shm');

const BIN = process.env.OKCODE_CLI_BIN || path.join(__dirname, '..', 'native', 'linux-x64-gnu', 'okcode');
const RG = [process.env.OKCODE_RG].find((p) => p && fs.existsSync(p))
    || (spawnSync('rg', ['--version']).status === 0 ? 'rg' : null);
const HOW = ['via', 'candidates', 'indexed', 'elapsedMs', 'timing'];

let base;
let root;
const write = (rel, text) => {
    fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
    fs.writeFileSync(path.join(root, rel), text);
};
before(() => {
    if (!fs.existsSync(BIN)) return;
    base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-fastgrep-'));
    root = path.join(base, 'src');
    for (let i = 0; i < 120; i++) {
        write(`pkg/m${i % 6}/mod_${i}.py`, `import os\n\n\ndef handler_${i}(request):\n    """Handle request ${i}. TODO: cache"""\n    return request.GET.get("q_${i % 7}") or os.sep\n\n\nclass Err${i}Error(Exception):\n    pass\n`);
        write(`web/c${i % 4}/comp_${i}.js`, `// component ${i}\nexport function render_${i}(props) {\n  return props.items.map((x) => x * ${i}); // TODO(${i % 3})\n}\n`);
    }
    write('many.txt', Array.from({ length: 400 }, (_, i) => `line ${i} needle Needle NEEDLE`).join('\n') + '\n');
    write('crlf.py', 'def crlf_one():\r\n    return "needle"\r\n');
    write('unicode.md', '# Überschrift\n\nnaïve needle café — ſecret Kelvin K\n');
    write('.env', 'SECRET=needle\n');
    write('ignored/skip.py', 'needle = 1\n');
    write('.gitignore', 'ignored/\n*.log\n');
    write('debug.log', 'needle in a log\n');
    write('.hidden/x.py', 'needle = 2\n');
    write('blob.bin', Buffer.from([0, 1, 2, 110, 101, 101, 100, 108, 101, 0]));
    write('data.json', '{"needle": true}\n');
    write('node_modules/lib/a.js', 'const needle = 1;\n');
    // the indexed store exists (the store path is today's grep)
    const r = spawnSync(BIN, ['sync', '--root', root], { encoding: 'utf8', timeout: 120000 });
    assert.equal(r.status, 0, r.stderr);
});
after(() => { if (base) { fs.rmSync(base, { recursive: true, force: true }); rmShm(base); } });

const cli = (args, fast) => spawnSync(BIN, ['grep', ...args, '--root', root], { encoding: 'utf8', timeout: 60000, env: { ...process.env, OKCODE_GREP_FAST: fast ? '1' : '0' } });
const json = (args, fast) => {
    const r = cli([...args, '--json'], fast);
    const d = JSON.parse(r.stdout || 'null');
    if (d && typeof d === 'object') for (const k of HOW) delete d[k];
    return [r.status, d];
};

const CASES = [
    ['needle'],
    ['needle', '--case-sensitive'],
    ['NEEDLE', '--smart-case'],
    ['needle', '--max', '5'],
    ['needle', '--max', '50', '--max-per-file', '3'],
    ['needle', '--limit', '2'],
    ['needle', '--max', '20', '--page', '3'],
    ['needle', '--max', '20', '--offset', '37'],
    ['needle', '--output', 'files'],
    ['needle', '--output', 'matches'],
    ['handler_1', '--context', '2'],
    ['handler_1', '--before', '1', '--after', '3'],
    ['TODO', '--glob', '*.js'],
    ['TODO', '--path', 'pkg/m1'],
    ['def handler_\\d+\\(', '--regex'],
    ['class Err\\d+Error|render_1[0-9]', '--regex', '--case-sensitive'],
    ['crlf_one'],
    ['café'],
    ['secret'],
    ['zz_nothing_zz'],
    ['(', '--regex'],
    ['needle', '--path', 'node_modules/lib'],
    ['needle', '--path', 'node_modules/lib/a.js'],
    ['needle', '--fts', 'nonsense'],
    ['needle', '--trigram', 'maybe'],
];

describe('CLI grep without the store', () => {
    it('answers as the indexed grep (JSON and text)', { timeout: 300000 }, (t) => {
        if (!fs.existsSync(BIN)) return t.skip(`no standalone binary (${BIN})`);
        for (const c of CASES) {
            assert.deepEqual(json(c, true), json(c, false), c.join(' '));
            const [a, b] = [cli(c, true), cli(c, false)];
            assert.deepEqual([a.status, a.stdout], [b.status, b.stdout], `text: ${c.join(' ')}`);
        }
    });

    it('is the store-less path whatever the size, and OKCODE_GREP_FAST=0 is not', (t) => {
        if (!fs.existsSync(BIN)) return t.skip(`no standalone binary (${BIN})`);
        assert.equal(JSON.parse(cli(['needle', '--json'], true).stdout).indexed, false);
        assert.equal(JSON.parse(cli(['needle', '--json'], false).stdout).indexed, true);
        // over the size limit with an indexed store: the store path; a limit above the tree's size: the scan
        const sized = (dir, max) => JSON.parse(spawnSync(BIN, ['grep', 'needle', '--json', '--root', dir], { encoding: 'utf8', timeout: 60000, env: { ...process.env, OKCODE_GREP_SCAN_MAX_BYTES: max } }).stdout);
        assert.equal(sized(root, '1000').indexed, true);
        assert.equal(sized(root, '100000000000').indexed, false);
        // over the limit without a store: scanned all the same, and no store is made
        const bare = path.join(base, 'bare');
        fs.mkdirSync(bare);
        fs.writeFileSync(path.join(bare, 'a.py'), 'needle = 1\n' + 'x = 2\n'.repeat(500));
        const b = sized(bare, '1000');
        assert.equal(b.indexed, false);
        assert.equal(b.total.lines, 1);
        assert.equal(fs.existsSync(path.join(bare, '.okcode')), false);
        // a store folder whose workspace was never indexed: scanned too
        fs.mkdirSync(path.join(bare, '.okcode'));
        assert.equal(sized(bare, '1000').indexed, false);
        // store flags: the store path (and its validation)
        assert.equal(JSON.parse(cli(['needle', '--json', '--trigram', 'auto'], true).stdout).indexed, true);
        assert.match(cli(['needle', '--fts', 'nonsense'], true).stderr, /--fts must be full or symbols/);
    });

    it('counts per file as rg', (t) => {
        if (!fs.existsSync(BIN)) return t.skip(`no standalone binary (${BIN})`);
        if (!RG) return t.skip('no rg');
        for (const [q, flags, rgFlags] of [['needle', [], ['-i', '-F']], ['TODO', ['--case-sensitive'], ['-F']], ['def handler_\\d+\\(', ['--regex', '--case-sensitive'], []]]) {
            for (const g of ['*.py', '*.js', '*.md', '*.txt']) {
                const ok = JSON.parse(cli([q, ...flags, '--glob', g, '--output', 'files', '--json'], true).stdout);
                const mine = Object.fromEntries((ok.files || []).map((f) => [f.file, f.count ?? f.matches ?? f.lines]));
                // (--hidden: okcode prunes only some dot directories, .git among them; node_modules is on its skip list)
                const r = spawnSync(RG, ['-c', '--hidden', '--no-require-git', ...rgFlags, '-g', g, '-g', '!node_modules/**', '-e', q, '.'], { cwd: root, encoding: 'utf8' });
                const theirs = Object.fromEntries(r.stdout.trim().split('\n').filter(Boolean).map((l) => { const i = l.lastIndexOf(':'); return [l.slice(0, i).replace(/^\.\//, ''), Number(l.slice(i + 1))]; }));
                assert.deepEqual(mine, theirs, `${q} ${g}`);
            }
        }
    });
});

describe('CLI grep without the store: freshness and at', () => {
    let fbase;
    let froot;
    const put = (rel, text) => {
        fs.mkdirSync(path.dirname(path.join(froot, rel)), { recursive: true });
        fs.writeFileSync(path.join(froot, rel), text);
    };
    const sha = (rel) => crypto.createHash('sha1').update(fs.readFileSync(path.join(froot, rel))).digest('hex').toUpperCase();
    const run = (args, env = {}) => spawnSync(BIN, [...args, '--root', froot], { encoding: 'utf8', timeout: 60000, env: { ...process.env, ...env } });
    const files = (q) => {
        const r = run(['grep', q, '--output', 'files', '--json']);
        assert.equal(r.status, 0, r.stderr);
        const d = JSON.parse(r.stdout);
        assert.equal(d.indexed, false);
        return Object.fromEntries(d.files.map((f) => [f.file, [f.count, f.at]]));
    };
    before(() => {
        if (!fs.existsSync(BIN)) return;
        fbase = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-fastgrep-fresh-'));
        froot = path.join(fbase, 'src');
        put('lib/a.js', 'export function alpha() {\n  return "zzfresh";\n}\n');
        put('lib/b.js', 'export const beta = 2;\n');
        const r = spawnSync(BIN, ['sync', '--root', froot], { encoding: 'utf8', timeout: 120000 });
        assert.equal(r.status, 0, r.stderr);
    });
    after(() => { if (fbase) { fs.rmSync(fbase, { recursive: true, force: true }); rmShm(fbase); } });

    it('sees a file changed, created or deleted just before it', (t) => {
        if (!fs.existsSync(BIN)) return t.skip(`no standalone binary (${BIN})`);
        assert.deepEqual(files('zzfresh'), { 'lib/a.js': [1, sha('lib/a.js')] });
        put('lib/b.js', 'export const beta = "zzfresh";\n// zzfresh again\n');
        put('lib/c.js', 'export const gamma = "zzfresh";\n');
        assert.deepEqual(files('zzfresh'), { 'lib/a.js': [1, sha('lib/a.js')], 'lib/b.js': [2, sha('lib/b.js')], 'lib/c.js': [1, sha('lib/c.js')] });
        fs.rmSync(path.join(froot, 'lib/a.js'));
        assert.deepEqual(files('zzfresh'), { 'lib/b.js': [2, sha('lib/b.js')], 'lib/c.js': [1, sha('lib/c.js')] });
        // the indexed grep agrees once it has caught up
        const ix = JSON.parse(run(['grep', 'zzfresh', '--output', 'files', '--json'], { OKCODE_GREP_FAST: '0' }).stdout);
        assert.deepEqual(Object.fromEntries(ix.files.map((f) => [f.file, [f.count, f.at]])), files('zzfresh'));
    });

    it('gives the at that edit --at accepts, and a stale one is refused', (t) => {
        if (!fs.existsSync(BIN)) return t.skip(`no standalone binary (${BIN})`);
        put('lib/d.js', 'export const delta = "zzedit";\n');
        const hit = JSON.parse(run(['grep', 'zzedit', '--json']).stdout);
        assert.equal(hit.indexed, false);
        const at = hit.files[0].at;
        assert.equal(at, sha('lib/d.js'));
        const body = path.join(fbase, 'body.txt');
        fs.writeFileSync(body, 'export const delta = "zzedited";\n');
        const ok = run(['edit', `lib/d.js:${hit.matches[0].line}-${hit.matches[0].line}`, '--file', body, '--at', at]);
        assert.equal(ok.status, 0, ok.stderr);
        assert.equal(fs.readFileSync(path.join(froot, 'lib/d.js'), 'utf8'), 'export const delta = "zzedited";\n');
        const stale = run(['edit', 'lib/d.js:1-1', '--file', body, '--at', at]);
        assert.equal(stale.status, 1);
        assert.match(stale.stderr, /REFUSED: the file changed/);
        assert.equal(files('zzedited')['lib/d.js'][1], sha('lib/d.js'));
    });
});
