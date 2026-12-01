'use strict';
// Differential: every command through bin/okcode.js and through the standalone binary, each on its own
// copy of one workspace: stdout, stderr, exit code and what is left on disk must be the same.
//   OKCODE_CLI_BIN    the standalone binary (default: native/<key>/okcode; skipped when there is none)
//   OKCODE_DIFF_JS    the JS entry point (default: bin/okcode.js)
//   OKCODE_DIFF_REPORT=FILE  write every difference there as JSON lines (known ones included)
// Only what legitimately differs per run is normalised: the workspace's path, operation ids, durations.
// A difference that is accepted is listed in KNOWN with its reason; a KNOWN entry that no longer differs fails.

const { describe, it, before, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const { rmShm } = require('./helpers/shm');
const http = require('http');
const os = require('os');
const path = require('path');
const { spawn } = require('child_process');
const { writeFixture } = require('./fixtures/code-fixture');

const JS = process.env.OKCODE_DIFF_JS || path.join(__dirname, '..', 'bin', 'okcode.js');
const RS = process.env.OKCODE_CLI_BIN || path.join(__dirname, '..', 'native', 'linux-x64-gnu', 'okcode');
const skip = fs.existsSync(RS) ? false : `no standalone binary (${RS})`;
const OKDB_NODE = process.env.OKDB_NATIVE_BINARY || require('@kedem/okdb').nativeBinaryPath;
const OKDB_IN_PACKAGE = path.join(__dirname, '..', 'node_modules', '@kedem', 'okdb', 'native', 'linux-x64-gnu', 'okdb-node.linux-x64-gnu.node');

// Only against an earlier JS CLI (OKCODE_DIFF_JS); bin/okcode.js starts the binary and has none.
const KNOWN = process.env.OKCODE_DIFF_JS
    ? {
          'bad embedder config JSON': 'the JSON parser words its own syntax error',
          'edit-batch bad JSON': 'the JSON parser words its own syntax error',
          'embedder config missing': 'the OS error is worded by Node / by Rust',
          'read-at lib/math.js': 'the old error was an internal one',
          'read-at lib/math.js --json': 'the old error was an internal one',
          'license missing file': 'the OS error is worded by Node / by Rust',
      }
    : {};

const CLEAN = { ...process.env, OKCODE_VERBOSE: '', OKDB_LICENSE_FILE: '', NODE_OPTIONS: '' };

// One run in its own process group, killed as a group on timeout.
function run(side, args, o) {
    const [cmd, pre] = side === 'js' ? [process.execPath, [JS]] : [RS, []];
    return runCmd(cmd, [...pre, ...args], { ...o, side });
}
function runCmd(cmd, args, { cwd, side, env = {}, input = null, timeout = 60000, signal = null, after: delay = 0 } = {}) {
    const e = { ...CLEAN, ...(OKDB_NODE && process.env.OKDB_NATIVE_BINARY !== undefined ? {} : side === 'rs' && OKDB_NODE ? { OKDB_NATIVE_BINARY: OKDB_NODE } : {}), ...env };
    for (const k of Object.keys(e)) if (e[k] === undefined) delete e[k];
    return new Promise((resolve) => {
        const p = spawn(cmd, args, { cwd, env: e, detached: true, stdio: ['pipe', 'pipe', 'pipe'] });
        let stdout = '';
        let stderr = '';
        let timedOut = false;
        const kill = (s) => {
            try {
                process.kill(-p.pid, s);
            } catch {}
        };
        const t = setTimeout(() => ((timedOut = true), kill('SIGKILL')), timeout);
        p.stdout.on('data', (d) => (stdout += d));
        p.stderr.on('data', (d) => {
            stderr += d;
        });
        p.stdin.on('error', () => {});
        p.stdin.end(input || '');
        if (signal) setTimeout(() => p.kill(signal), delay);
        p.on('error', (err) => resolve({ code: null, signal: null, stdout, stderr: String(err), timedOut }));
        p.on('close', (code, sig) => {
            clearTimeout(t);
            kill('SIGKILL'); // nothing of the group outlives its run
            resolve({ code, signal: sig, stdout, stderr, timedOut });
        });
    });
}

describe('bin/okcode.js and the standalone binary are the same CLI', { skip }, () => {
    let base;
    const W = {}; // side -> { base, root, store, scratch }
    const differences = [];
    const seen = new Set();
    let server;
    let port;
    let embedCalls = 0;

    before(async () => {
        base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-diff-'));
        for (const side of ['js', 'rs']) {
            const b = path.join(base, side);
            const w = (W[side] = { base: b, root: path.join(b, 'proj'), store: path.join(b, 'store'), scratch: path.join(b, 'scratch') });
            writeFixture(w.root);
            const put = (rel, text) => {
                fs.mkdirSync(path.dirname(path.join(w.root, rel)), { recursive: true });
                fs.writeFileSync(path.join(w.root, rel), text);
            };
            put('graph/a.js', "const { b } = require('./b');\nfunction a() { return b(); }\nclass Base { m() { return 1; } }\nclass Sub extends Base { m() { return a(); } }\nmodule.exports = { a, Base, Sub };\n");
            put('graph/b.js', 'function b() { return 1; }\nmodule.exports = { b };\n');
            put('graph/c.test.js', "const { a } = require('./a');\nfunction testA() { return a(); }\n");
            put('graph/README.md', '# Graph\n\nCall `Sub` here.\n');
            put('graph/broken.js', 'function ( {\n');
            fs.mkdirSync(w.scratch, { recursive: true });
            // the same mtimes on both sides
            const t = new Date(1760000000000);
            const walk = (d) => {
                for (const n of fs.readdirSync(d, { withFileTypes: true })) {
                    const p = path.join(d, n.name);
                    if (n.isDirectory()) walk(p);
                    else fs.utimesSync(p, t, t);
                }
            };
            walk(w.root);
        }
        server = http.createServer((req, res) => {
            embedCalls++;
            let body = '';
            req.on('data', (d) => (body += d));
            req.on('end', () => {
                let j = {};
                try {
                    j = JSON.parse(body || '{}');
                } catch {}
                const texts = [].concat(j.input || j.prompt || 'x');
                const vec = (t) => [1, String(t).length % 7, /add/.test(t) ? 5 : 0, 1];
                res.setHeader('content-type', 'application/json');
                res.end(
                    JSON.stringify(
                        { embeddings: texts.map(vec), embedding: vec(texts[0]) },
                    ),
                );
            });
        });
        await new Promise((r) => server.listen(0, '127.0.0.1', r));
        port = server.address().port;
    });
    after(() => {
        if (server) {
            server.closeAllConnections();
            server.close();
        }
        if (process.env.OKCODE_DIFF_REPORT) fs.writeFileSync(process.env.OKCODE_DIFF_REPORT, differences.map((d) => JSON.stringify(d) + '\n').join(''));
        fs.rmSync(base, { recursive: true, force: true });
        rmShm(base);
    });

    const norm = (side, s) =>
        String(s)
            .replace(/\x1b\[[0-9;]*m/g, '')
            .split(W[side].base).join('<BASE>')
            .replace(/operation=\S+/g, 'operation=<ID>')
            .replace(/"(operationId|id)": "[0-9a-f]{8,}[-0-9a-f]*"/g, '"$1": "<ID>"')
            .replace(/\(\d+(\.\d+)?ms\)/g, '(<MS>)')
            .replace(/"(\w*[mM]s|lastSync|mtime|mtimeMs|syncedAt|createdAt|created|added|lastScanAt)": [\d.]+/g, '"$1": "<N>"')
            .replace(/\b(\w*[mM]s|lastSync|mtime|created|createdAt|added|lastScanAt): [\d.]+/g, '$1: <N>')
            .replace(/\d{4}-\d\d-\d\dT[\d:.]+Z/g, '<TIME>')
            .replace(/127\.0\.0\.1:\d+/g, '127.0.0.1:<PORT>');
    const shape = (side, r) => ({ code: r.code, signal: r.signal, timedOut: r.timedOut, stdout: norm(side, r.stdout), stderr: norm(side, r.stderr) });

    // `args` is a list or (w, side) => list; `opts` the run options, or (w, side) => options.
    async function same(name, args, opts = {}, view = (x) => x) {
        seen.add(name);
        const got = {};
        for (const side of ['js', 'rs']) {
            const w = W[side];
            const o = typeof opts === 'function' ? opts(w, side) : opts;
            const a = typeof args === 'function' ? args(w, side) : args;
            got[side] = view(shape(side, await run(side, a, { cwd: w.scratch, ...o })), w);
        }
        let diff = null;
        try {
            assert.deepEqual(got.rs, got.js);
        } catch (e) {
            diff = e;
        }
        if (diff) differences.push({ name, known: KNOWN[name] || null, js: got.js, rs: got.rs });
        if (KNOWN[name]) {
            assert.ok(diff, `KNOWN difference "${name}" is gone: remove it`);
            assert.equal(got.rs.code, got.js.code, `${name}: exit codes`);
            return got;
        }
        if (diff) throw diff;
        return got;
    }
    const ws = (...a) => (w) => [...a, '--root', w.root, '--id', 'fx', '--store', w.store];
    const tmp = (w, name, text) => {
        const f = path.join(w.scratch, name);
        fs.writeFileSync(f, text);
        return f;
    };

    it('help', async () => {
        await same('no args', []);
        await same('--help', ['--help']);
        await same('-h', ['-h']);
        await same('help', ['help']);
        await same('help bogus', ['help', 'bogus']);
        await same('bogus', ['bogus']);
        await same('bogus --help', ['bogus', '--help']);
        await same('leading flag', ['--json']);
        const topics = ['structure', 'find', 'refs', 'callers', 'callees', 'subtypes', 'supertypes', 'impact', 'docs', 'importers', 'coverage', 'grep', 'glob', 'outline', 'read', 'read-at', 'packages', 'ask', 'edit', 'edit-batch', 'write', 'check', 'status', 'sync', 'reset', 'embedders', 'workspaces', 'remove-workspace', 'stats'];
        const bad = [];
        for (const t of topics) for (const a of [['help', t], [t, '--help'], [t, '-h']]) await same(a.join(' '), a).catch(() => bad.push(a.join(' ')));
        assert.deepEqual(bad, []);
    });

    const LOOK = [
        ['structure'], ['structure', '--dir', 'lib/'], ['find', 'add'], ['find', 'add', '--kind', 'function'], ['find', 'a', '--limit', '1'], ['find', 'zzz'], ['find'],
        ['refs', 'add'], ['refs', 'add', '--limit', '1'], ['refs', 'ad', '--substring'], ['refs', 'zzz'], ['refs'],
        ['callers', 'a'], ['callers', 'a', '--depth', '3'], ['callers', 'zzz'], ['callers'], ['callees', 'a'], ['callees'],
        ['subtypes', 'Base'], ['subtypes', 'Base.m'], ['subtypes'], ['supertypes', 'Sub'], ['supertypes', 'zzz'], ['docs', 'Sub'], ['docs', 'graph/a.js'], ['docs'], ['impact'], ['impact', 'a'], ['impact', 'm'], ['impact', 'zzz'], ['impact', 'a', '--since', 'HEAD'], ['impact', 'a', 'b'],
        ['importers', 'graph/b.js'], ['importers', 'lib/math.js'], ['importers', 'nope.js'], ['importers'],
        ['coverage'], ['coverage', '--lang', 'javascript', '--limit', '1'],
        ['grep', 'add'], ['grep', '^function \\w+', '--regex', '--glob', 'lib/*.js', '--glob', '!factory.js', '--context', '1'], ['grep', 'ADD', '--case-sensitive'], ['grep', 'Add', '--smart-case'],
        ['grep', 'ad+', '--regex', '--output', 'matches'], ['grep', 'add', '--output', 'files'], ['grep', 'add', '--max', '1', '--page', '2'], ['grep', '(', '--regex'], ['grep', 'zzz'], ['grep'],
        ['grep', 'add', '--path=lib', '--max-per-file', '1'], ['grep', 'é'], ['grep', '—…é', '--before', '1', '--after', '1'],
        ['glob', 'lib/*.js,!lib/unicode.js'], ['glob', '*.mjs'], ['glob', '*', '--limit', '2'], ['glob'], ['outline', 'lib/factory.js'], ['outline', 'nope.js'], ['outline'],
        ['read', 'add'], ['read', 'lib/math.js'], ['read', 'lib/math.js:9-9'], ['read', 'zzz'], ['read', 'm'], ['read', 'lib/unicode.js'], ['read'],
        ['read-at', 'lib/math.js', '5', '7'], ['read-at', 'lib/math.js', '5'], ['read-at', 'lib/math.js', '5', '7', '--at', 'BAD'], ['read-at', 'lib/math.js'], ['read-at'],
        ['packages'], ['packages', 'widget'], ['packages', 'nope'], ['packages', '--refresh'], ['ask', 'how', 'are', 'numbers'], ['ask'], ['check', 'lib/math.js'], ['check', 'graph/broken.js'], ['check'], ['stats'],
    ];
    for (const a of LOOK) {
        it(a.join(' '), async () => {
            await same(a.join(' '), ws(...a));
        });
        it(`${a.join(' ')} --json`, async () => {
            await same(`${a.join(' ')} --json`, ws(...a, '--json'));
        });
    }

    it('management', async () => {
        for (const a of [['status'], ['status', '--all'], ['sync'], ['sync', '--force'], ['sync', '--no-wait'], ['workspaces'], ['embedders'], ['reset'], ['reset', '--scope', 'bogus'], ['reset', '--scope', 'fts'], ['reset', '--scope', 'vectors'], ['reset', '--scope', 'all'], ['remove-workspace'], ['remove-workspace', 'nope']]) {
            // the store's size on disk and its free-page count are a run's own
            const view = (r) => ({ ...r, stdout: r.stdout.replace(/("?(?:bytes|size|diskBytes|clock|seq|cursor|head)"?: )[\d.]+/g, '$1<N>') });
            await same(a.join(' '), ws(...a), {}, view);
            await same(`${a.join(' ')} --json`, ws(...a, '--json'), {}, view);
        }
    });

    it('edits', async () => {
        const at = {};
        for (const side of ['js', 'rs']) {
            const w = W[side];
            at[side] = JSON.parse((await run(side, ws('read', 'lib/math.js', '--json')(w), { cwd: w.scratch })).stdout).at;
        }
        assert.equal(at.rs, at.js);
        const H = at.js;
        const body = (w) => tmp(w, 'b.txt', 'const scale = (v, by) => by * v;\n');
        const disk = (r, w) => ({ ...r, disk: fs.readFileSync(path.join(w.root, 'lib/math.js'), 'utf8') });
        await same('edit no --at', (w) => ws('edit', 'scale', '--file', body(w))(w));
        await same('edit no file', ws('edit', 'scale'));
        await same('edit missing body', ws('edit', 'scale', '--file', 'nope.txt', '--at', H));
        await same('edit', (w) => ws('edit', 'scale', '--file', body(w), '--at', H)(w), {}, disk);
        await same('edit stale', (w) => ws('edit', 'scale', '--file', body(w), '--at', H)(w), {}, disk);
        await same('edit stale --json', (w) => ws('edit', 'scale', '--file', body(w), '--at', H, '--json')(w), {}, disk);
        await same('edit-batch none', ws('edit-batch'));
        await same('edit-batch bad JSON', (w) => ws('edit-batch', '--batch', tmp(w, 'bad.json', '{'))(w));
        await same('edit-batch no at', (w) => ws('edit-batch', '--json', tmp(w, 'noat.json', '{"edits":[]}'))(w));
        await same('write neither', (w) => ws('write', 'lib/n.js', '--file', body(w))(w));
        await same('write both', (w) => ws('write', 'lib/n.js', '--file', body(w), '--create', '--at', 'x')(w));
        await same('write --create', (w) => ws('write', 'lib/n.js', '--file', body(w), '--create')(w));
        await same('write again', (w) => ws('write', 'lib/n.js', '--file', body(w), '--create')(w));
        await same('write broken', (w) => ws('write', 'lib/x.js', '--file', tmp(w, 'x.txt', 'const ='), '--create')(w));
        await same('edit body from stdin path', ws('write', 'lib/s.js', '--file', '/dev/stdin', '--create'), { input: 'const s = 1;\n' });
    });

    it('flags and roots', async () => {
        await same('root not a dir', (w) => ['find', 'x', '--root', path.join(w.base, 'nope'), '--store', w.store]);
        await same('root is a file', (w) => ['find', 'x', '--root', path.join(w.root, 'package.json'), '--store', w.store]);
        await same('bad fts', (w) => ['find', 'x', '--root', w.root, '--store', w.store, '--fts', 'bogus']);
        await same('fts symbols', (w) => ['find', 'add', '--root', w.root, '--store', path.join(w.base, 'st-sym'), '--fts', 'symbols', '--json']);
        await same('--store= form, default id', (w) => ['find', 'add', `--root=${w.root}`, `--store=${path.join(w.base, 'st-eq')}`]);
        await same('default id listed', (w) => ['workspaces', '--json', `--store=${path.join(w.base, 'st-eq')}`]);
        await same('in-folder store', ['find', 'add'], (w) => ({ cwd: w.root }), (r, w) => ({ ...r, gi: fs.readFileSync(path.join(w.root, '.gitignore'), 'utf8'), st: fs.existsSync(path.join(w.root, '.okcode')) }));
        await same('root is a symlink', (w) => {
            const l = path.join(w.base, 'link');
            if (!fs.existsSync(l)) fs.symlinkSync(w.root, l);
            return ['find', 'add', '--root', l, '--store', path.join(w.base, 'st-link')];
        });
        await same('store is a file', (w) => ['find', 'x', '--root', w.root, '--store', tmp(w, 'afile', '')]);
        await same('bad id', (w) => ['find', 'x', '--root', w.root, '--store', w.store, '--id', 'a/b c']);
        await same('OKCODE_VERBOSE keeps stdout parseable', ws('find', 'add', '--json'), { env: { OKCODE_VERBOSE: '1' } }, (r) => ({ code: r.code, out: JSON.parse(r.stdout) }));
        await same('empty argument', ws('find', ''));
        await same('stdin is ignored', ws('find', 'add'), { input: 'noise\n'.repeat(1000) });
    });

    it('licenses', async () => {
        await same('license bare', (w) => ['workspaces', '--store', w.store, '--license']);
        await same('license missing file', (w) => ['workspaces', '--store', w.store, '--license', path.join(w.base, 'nope.lic')]);
        await same('license garbage', (w) => ['workspaces', '--store', w.store, '--license', tmp(w, 'bad.lic', 'not a license\n')]);
        await same('OKDB_LICENSE_FILE missing', (w) => ['workspaces', '--store', w.store], (w) => ({ env: { OKDB_LICENSE_FILE: path.join(w.base, 'nope.lic') } }));
        await same('OKDB_LICENSE_FILE garbage', (w) => ['workspaces', '--store', w.store], (w) => ({ env: { OKDB_LICENSE_FILE: path.join(w.scratch, 'bad.lic') } }));
    });

    it('embedders', async () => {
        const cfg = (w, name, o) => tmp(w, name, JSON.stringify(o));
        await same('embedder config missing', (w) => ['embedders', '--store', path.join(w.base, 'st-e'), '--embedder-config', path.join(w.base, 'nope.json')]);
        await same('bad embedder config JSON', (w) => ['embedders', '--store', path.join(w.base, 'st-e'), '--embedder-config', tmp(w, 'bad.json', '{')]);
        await same('unknown embedder type', (w) => ['embedders', '--store', path.join(w.base, 'st-u'), '--embedder-config', cfg(w, 'u.json', { embedders: { x: { type: 'bogus', model: 'm' } }, active: 'x' })]);
        await same('active not a profile', (w) => ['embedders', '--store', path.join(w.base, 'st-n'), '--embedder-config', cfg(w, 'n.json', { embedders: {}, active: 'ghost' })]);
        // ollama only: its url is ours (asserted). Never a provider whose default endpoint is on the internet.
        for (const type of ['ollama']) {
            const c = (w) => cfg(w, `${type}.json`, { embedders: { p: { type, model: 'm', dims: 4, url: `http://127.0.0.1:${port}` } }, active: 'p' });
            const st = (w) => path.join(w.base, `st-${type}`);
            const a = (...x) => (w) => [...x, '--root', w.root, '--id', 'fx', '--store', st(w), '--embedder-config', c(w)];
            await same(`${type} embedders`, a('embedders', '--json'));
            await same(`${type} sync`, a('sync'), { timeout: 90000 }, (r) => ({ code: r.code, out: r.stdout.split('\n').filter((l) => !/^#/.test(l)) }));
            await same(`${type} status`, a('status', '--json'), {}, (r) => ({ code: r.code, e: JSON.parse(r.stdout || '{}').workspaces?.[0]?.embedders?.map(({ name, done, pending, failed }) => ({ name, done, pending, failed })) })).then((g) => assert.ok(g.rs.e && g.rs.e[0] && g.rs.e[0].done > 0 && g.rs.e[0].pending === 0, JSON.stringify(g.rs)));
            await same(`${type} ask`, a('ask', 'how are numbers added', '--json'), {}, (r) => ({ code: r.code, err: r.stderr, files: r.code === 0 ? JSON.parse(r.stdout).hits?.map?.((h) => h.file) ?? JSON.parse(r.stdout).map?.((h) => h.file) : r.stdout })).then((g) => assert.equal(g.rs.code, 0, JSON.stringify(g.rs)));
            assert.ok(embedCalls > 0, 'the fake server was asked');
            await same(`${type} ask without the config (persisted profile)`, (w) => ['ask', 'how are numbers added', '--root', w.root, '--id', 'fx', '--store', st(w), '--embedder', 'p'], {}, (r) => ({ code: r.code, first: r.stdout.split('\n')[0] }));
        }
    });

    it('a reader that goes away, and signals', async () => {
        for (const side of ['js', 'rs']) {
            fs.mkdirSync(path.join(W[side].root, 'big'), { recursive: true });
            fs.writeFileSync(path.join(W[side].root, 'big/big.txt'), 'needle in a line of text\n'.repeat(20000));
        }
        // through a real shell pipe (a pipe Node makes for a child is a socket)
        for (const [name, script] of [
            ['reader gone at once', 'set -o pipefail; "${CLI[@]}" read big/big.txt "${WS[@]}" 2>/dev/null | true; echo "code $?"'],
            ['reader takes one line', 'set -o pipefail; "${CLI[@]}" read big/big.txt "${WS[@]}" 2>/dev/null | head -1; echo "code $?"'],
            ['stdin as the body file', 'echo "const p = 1;" | "${CLI[@]}" write lib/pipe.js --file /dev/stdin --create "${WS[@]}" >/dev/null 2>&1; echo "code $?"'],
            ['a full disk', '"${CLI[@]}" find add "${WS[@]}" >/dev/full 2>/dev/null; echo "code $?"'],
            ['an argument that is not UTF-8', '"${CLI[@]}" find $\'\\xff\\xfe\' "${WS[@]}"; echo "code $?"'],
            ['stdout closed', '"${CLI[@]}" find add "${WS[@]}" >&- 2>/dev/null; echo "code $?"'],
        ]) {
            seen.add(name);
            const got = {};
            for (const side of ['js', 'rs']) {
                const q = (l) => l.map((x) => `'${x}'`).join(' ');
                const cli = side === 'js' ? [process.execPath, JS] : [RS];
                const f = tmp(W[side], 'pipe.sh', `CLI=(${q(cli)})\nWS=(${q(ws()(W[side]))})\n${script}\n`);
                got[side] = await runCmd('bash', [f], { cwd: W[side].scratch, side });
                got[side] = shape(side, got[side]);
                // head may be gone before or after the last write: 0 and 1 are both right, anything else is not
                if (name === 'reader takes one line') got[side].stdout = got[side].stdout.replace(/code [01]\n$/, 'code 0|1\n');
            }
            if (JSON.stringify(got.js) !== JSON.stringify(got.rs)) differences.push({ name, known: null, ...got });
            assert.doesNotMatch(got.rs.stdout + got.rs.stderr, /panicked|code 101/, name);
            assert.deepEqual(got.rs, got.js, name);
        }
        for (const s of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
            // `check` on a FIFO-less target would end too soon: a sync against an embedder that never answers stays
            const hang = http.createServer(() => {});
            await new Promise((r) => hang.listen(0, '127.0.0.1', r));
            const p2 = hang.address().port;
            try {
                await same(`${s} during sync`, (w) => ['sync', '--root', w.root, '--id', 'fx', '--store', path.join(w.base, `st-${s}`), '--embedder-config', tmp(w, 'h.json', JSON.stringify({ embedders: { h: { type: 'ollama', model: 'm', dims: 4, url: `http://127.0.0.1:${p2}` } }, active: 'h' }))], { signal: s, after: 4000, timeout: 30000 }, (r) => ({ code: r.code, signal: r.signal, timedOut: r.timedOut })).then((g) => assert.deepEqual(g.rs, { code: null, signal: s, timedOut: false }));
            } finally {
                hang.closeAllConnections();
                hang.close();
            }
        }
    });

    it('finding okdb', async () => {
        await same('OKDB_NATIVE_BINARY missing file', (w) => ['workspaces', '--store', path.join(w.base, 'st-nb')], { env: { OKDB_NATIVE_BINARY: '/nonexistent/okdb.node' } }, (r) => ({ code: r.code, named: r.stderr.includes('/nonexistent/okdb.node') }));
        await same('OKDB_NATIVE_BINARY empty is unset', (w) => ['workspaces', '--store', path.join(w.base, 'st-nb3')], (w, side) => ({ env: side === 'rs' ? {} : { OKDB_NATIVE_BINARY: '' } }));
        if (fs.existsSync(OKDB_IN_PACKAGE)) await same('OKDB_NATIVE_BINARY set', (w) => ['workspaces', '--store', path.join(w.base, 'st-nb2')], { env: { OKDB_NATIVE_BINARY: OKDB_IN_PACKAGE } });
    });

    it('KNOWN lists only cases that ran', () => {
        assert.deepEqual(Object.keys(KNOWN).filter((k) => !seen.has(k)), []);
    });
});
