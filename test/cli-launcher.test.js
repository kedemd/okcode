'use strict';
// bin/okcode.js is a launcher: which binary and which okdb it picks (npm hoisted, nested, global, pnpm, linked checkout),
// that arguments, stdio, exit codes and signals pass through (execve, and the child-process fallback), and what it says
// when there is nothing to run. Plus: every entry point lists the same commands.

const { describe, it, before, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawn, spawnSync } = require('child_process');

const REPO = path.join(__dirname, '..');
const KEY = 'linux-x64-gnu';
const BINARY = process.env.OKCODE_CLI_BIN || path.join(REPO, 'native', KEY, 'okcode');
const OKDB_NODE = process.env.OKDB_NATIVE_BINARY || require('@kedem/okdb').nativeBinaryPath;
const skip = process.platform !== 'linux' || process.arch !== 'x64' || !fs.existsSync(BINARY) ? `no standalone binary (${BINARY})` : false;

const clean = (extra = {}) => {
    const e = { ...process.env, ...extra };
    for (const k of ['OKCODE_CLI_BINARY', 'OKCODE_NATIVE_BINARY', 'OKDB_NATIVE_BINARY', 'OKCODE_LAUNCHER_SPAWN', 'NODE_OPTIONS', 'NODE_PATH']) if (!(k in extra)) delete e[k];
    return e;
};
const MODES = [['execve', {}], ['child process', { OKCODE_LAUNCHER_SPAWN: '1' }]];

describe('the okcode launcher', { skip }, () => {
    let base;
    let proj;
    before(() => {
        base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-launch-'));
        proj = path.join(base, 'proj');
        fs.mkdirSync(proj);
        fs.writeFileSync(path.join(proj, 'a.js'), 'function add() { return 1; }\n');
    });
    after(() => fs.rmSync(base, { recursive: true, force: true }));

    // okcode as npm unpacks it: bin, lib/native, package.json, native/
    function putOkcode(dir, { native = true } = {}) {
        fs.mkdirSync(dir, { recursive: true });
        for (const d of ['bin', 'lib']) fs.cpSync(path.join(REPO, d), path.join(dir, d), { recursive: true });
        fs.copyFileSync(path.join(REPO, 'package.json'), path.join(dir, 'package.json'));
        if (native) {
            fs.mkdirSync(path.join(dir, 'native', KEY), { recursive: true });
            fs.copyFileSync(BINARY, path.join(dir, 'native', KEY, 'okcode'));
            fs.chmodSync(path.join(dir, 'native', KEY, 'okcode'), 0o755);
        }
        return path.join(dir, 'bin', 'okcode.js');
    }
    function putOkdb(dir) {
        fs.mkdirSync(path.join(dir, 'native', KEY), { recursive: true });
        fs.writeFileSync(path.join(dir, 'package.json'), '{"name":"@kedem/okdb","version":"3.3.1"}');
        fs.copyFileSync(OKDB_NODE, path.join(dir, 'native', KEY, `okdb-node.${KEY}.node`));
    }
    let n = 0;
    const exec = (cmd, args, env = {}) => spawnSync(cmd, args, { cwd: proj, encoding: 'utf8', timeout: 60000, killSignal: 'SIGKILL', env: clean(env) });
    const works = (bin, env) => {
        const r = exec(process.execPath, [bin, 'find', 'add', '--store', path.join(base, `st${++n}`)], env);
        assert.equal(r.status, 0, r.stderr);
        assert.match(r.stdout, /a\.js:1-1/);
    };

    for (const [mode, env] of MODES) {
        it(`finds okdb in npm, pnpm, global and linked layouts (${mode})`, () => {
            const L = path.join(base, `layouts-${mode.replace(/ /g, '')}`);
            // hoisted
            let nm = path.join(L, 'hoisted/node_modules');
            let bin = putOkcode(path.join(nm, '@kedem/okcode'));
            putOkdb(path.join(nm, '@kedem/okdb'));
            works(bin, env);
            // through node_modules/.bin, by its own #! line
            fs.mkdirSync(path.join(nm, '.bin'));
            fs.chmodSync(bin, 0o755);
            fs.symlinkSync('../@kedem/okcode/bin/okcode.js', path.join(nm, '.bin/okcode'));
            const viaBin = exec(path.join(nm, '.bin/okcode'), ['find', 'add', '--store', path.join(base, `st${++n}`)], env);
            assert.equal(viaBin.status, 0, viaBin.stderr);
            assert.match(viaBin.stdout, /a\.js:1-1/);
            // nested: the host has another okdb
            nm = path.join(L, 'nested/node_modules');
            bin = putOkcode(path.join(nm, '@kedem/okcode'));
            putOkdb(path.join(nm, '@kedem/okcode/node_modules/@kedem/okdb'));
            works(bin, env);
            // global: <prefix>/lib/node_modules, linked from <prefix>/bin
            nm = path.join(L, 'prefix/lib/node_modules');
            bin = putOkcode(path.join(nm, '@kedem/okcode'));
            putOkdb(path.join(nm, '@kedem/okcode/node_modules/@kedem/okdb'));
            fs.mkdirSync(path.join(L, 'prefix/bin'));
            fs.symlinkSync('../lib/node_modules/@kedem/okcode/bin/okcode.js', path.join(L, 'prefix/bin/okcode'));
            works(path.join(L, 'prefix/bin/okcode'), env);
            // pnpm: real packages in .pnpm, dependencies as symlinks beside them
            const P = path.join(L, 'pnpm/node_modules');
            putOkcode(path.join(P, '.pnpm/@kedem+okcode@1.1.0/node_modules/@kedem/okcode'));
            putOkdb(path.join(P, '.pnpm/@kedem+okdb@3.3.1/node_modules/@kedem/okdb'));
            fs.symlinkSync('../../../@kedem+okdb@3.3.1/node_modules/@kedem/okdb', path.join(P, '.pnpm/@kedem+okcode@1.1.0/node_modules/@kedem/okdb'));
            fs.mkdirSync(path.join(P, '@kedem'));
            fs.symlinkSync('../.pnpm/@kedem+okcode@1.1.0/node_modules/@kedem/okcode', path.join(P, '@kedem/okcode'));
            works(path.join(P, '@kedem/okcode/bin/okcode.js'), env);
            // okdb only on NODE_PATH: Node finds it, the binary alone would not
            bin = putOkcode(path.join(L, 'nodepath/okcode'));
            putOkdb(path.join(L, 'nodepath/elsewhere/@kedem/okdb'));
            works(bin, { ...env, NODE_PATH: path.join(L, 'nodepath/elsewhere') });
            // none at all
            bin = putOkcode(path.join(L, 'none/node_modules/@kedem/okcode'));
            const r = exec(process.execPath, [bin, 'find', 'add'], env);
            assert.equal(r.status, 1);
            assert.match(r.stderr, /^OKCODE_OKDB_NOT_FOUND: .*Tried: /);
            // $OKDB_NATIVE_BINARY decides when set; set to nothing it is unset
            works(bin, { ...env, OKDB_NATIVE_BINARY: OKDB_NODE });
            works(path.join(L, 'hoisted/node_modules/@kedem/okcode/bin/okcode.js'), { ...env, OKDB_NATIVE_BINARY: '' });
        });

        it(`passes arguments, environment, stdin, stdout, stderr and the exit code through (${mode})`, () => {
            const dir = path.join(base, `pass-${mode.replace(/ /g, '')}`);
            const bin = putOkcode(dir);
            const script = path.join(dir, 'fake');
            fs.writeFileSync(script, '#!/bin/sh\nfor a in "$@"; do printf "[%s]" "$a"; done\ncat\necho "env=$PROBE" >&2\nexit 37\n');
            fs.chmodSync(script, 0o755);
            const args = ['a b', '', '$(touch pwned)', '*', '"q"', "it's", '; exit 0', '--x=é', '\n'];
            const r = spawnSync(process.execPath, [bin, ...args], { cwd: dir, input: 'stdin\n', encoding: 'utf8', timeout: 20000, env: clean({ ...env, OKCODE_CLI_BINARY: script, PROBE: 'p q' }) });
            assert.equal(r.status, 37);
            assert.equal(r.stdout, args.map((a) => `[${a}]`).join('') + 'stdin\n');
            assert.equal(r.stderr, 'env=p q\n');
            assert.equal(fs.existsSync(path.join(dir, 'pwned')), false);
        });

        it(`dies by the signal it gets, and leaves nothing running (${mode})`, async () => {
            const bin = putOkcode(path.join(base, `sig-${mode.replace(/ /g, '')}`), { native: false });
            // a C-less long runner: the real binary reading a body from a FIFO that never opens
            const fifo = path.join(base, `fifo-${mode.replace(/ /g, '')}`);
            spawnSync('mkfifo', [fifo]);
            for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP', 'SIGQUIT', 'SIGKILL']) {
                const store = path.join(base, `st-sig-${++n}`);
                const p = spawn(process.execPath, [bin, 'write', 'x.js', '--create', '--file', fifo, '--store', store], { cwd: proj, detached: true, stdio: 'ignore', env: clean({ ...env, OKCODE_CLI_BINARY: BINARY, OKDB_NATIVE_BINARY: OKDB_NODE }) });
                const done = new Promise((res) => p.on('exit', (code, signal) => res({ code, signal })));
                const mine = () => {
                    const out = [];
                    for (const d of fs.readdirSync('/proc').filter((x) => /^\d+$/.test(x))) {
                        try {
                            const c = fs.readFileSync(`/proc/${d}/cmdline`, 'utf8');
                            if (c.includes(store) && c.startsWith(BINARY)) out.push(Number(d));
                        } catch {}
                    }
                    return out;
                };
                const until = async (f, what) => {
                    const end = Date.now() + 30000;
                    while (!f()) {
                        if (Date.now() > end) {
                            process.kill(-p.pid, 'SIGKILL');
                            assert.fail(`${sig}: ${what}`);
                        }
                        await new Promise((r) => setTimeout(r, 20));
                    }
                };
                await until(() => mine().length === 1 && fs.existsSync(store), 'the binary never started');
                if (mode === 'execve') assert.deepEqual(mine(), [p.pid], 'the process itself became the binary');
                await new Promise((r) => setTimeout(r, 300));
                process.kill(p.pid, sig); // the launcher only
                assert.deepEqual(await done, { code: null, signal: sig });
                await until(() => mine().length === 0, 'the binary outlived its launcher');
            }
        });
    }

    it('picks the binary: OKCODE_CLI_BINARY, beside OKCODE_NATIVE_BINARY, bundled', () => {
        const dir = path.join(base, 'pick');
        const bin = putOkcode(path.join(dir, 'pkg'));
        const fake = (d, word) => {
            fs.mkdirSync(d, { recursive: true });
            const f = path.join(d, 'okcode');
            fs.writeFileSync(f, `#!/bin/sh\necho ${word}\n`);
            fs.chmodSync(f, 0o755);
            return f;
        };
        const named = fake(path.join(dir, 'named'), 'named');
        fake(path.join(dir, 'beside'), 'beside');
        const addon = path.join(dir, 'beside/okcode.node');
        fs.writeFileSync(addon, '');
        const go = (env) => exec(process.execPath, [bin, '--help'], env);
        assert.equal(go({ OKCODE_CLI_BINARY: named, OKCODE_NATIVE_BINARY: addon }).stdout, 'named\n');
        assert.equal(go({ OKCODE_NATIVE_BINARY: addon }).stdout, 'beside\n');
        assert.match(go({}).stdout, /^okcode — /);
        assert.match(go({ OKCODE_NATIVE_BINARY: '/nonexistent/okcode.node' }).stdout, /^okcode — /, 'falls through');
        const gone = go({ OKCODE_CLI_BINARY: '/nonexistent/okcode' });
        assert.equal(gone.status, 1);
        assert.match(gone.stderr, /OKCODE_CLI_BINARY points to a missing file/);
        const plain = path.join(dir, 'plain');
        fs.writeFileSync(plain, 'x');
        const no = go({ OKCODE_CLI_BINARY: plain });
        assert.equal(no.status, 1);
        assert.match(no.stderr, /cannot run .*plain/);
    });

    it('says what is missing: package, unsupported platform, source checkout — CLI and library', () => {
        const pkg = path.join(base, 'missing-pkg');
        const bin = putOkcode(pkg, { native: false });
        let r = exec(process.execPath, [bin, 'find', 'x']);
        assert.equal(r.status, 1);
        assert.match(r.stderr, /^OKCODE_NO_NATIVE: okcode: its CLI binary for linux-x64-gnu is missing \(tried .*\); reinstall @kedem\/okcode\n$/);
        const lib = (dir) => exec(process.execPath, ['-e', `try { require(${JSON.stringify(path.join(dir, 'lib/native/native.js'))}) } catch (e) { console.log(e.code + ': ' + e.message) }`]).stdout;
        assert.match(lib(pkg), /^OKCODE_NO_NATIVE: okcode: its native addon for linux-x64-gnu is missing \(tried .*\); reinstall @kedem\/okcode/);

        const mac = path.join(base, 'mac.js');
        fs.writeFileSync(mac, "Object.defineProperty(process, 'platform', { value: 'darwin' }); Object.defineProperty(process, 'arch', { value: 'arm64' });\n");
        r = exec(process.execPath, ['-r', mac, bin, 'find', 'x']);
        assert.equal(r.status, 1);
        assert.match(r.stderr, /^OKCODE_UNSUPPORTED_PLATFORM: okcode: darwin-arm64 is not supported yet — okcode \S+ ships a CLI binary for linux-x64-gnu only \(OKCODE_CLI_BINARY can point/);

        fs.writeFileSync(path.join(pkg, 'Cargo.toml'), '[workspace]\n');
        fs.mkdirSync(path.join(pkg, 'crates'));
        r = exec(process.execPath, [bin, 'find', 'x']);
        assert.equal(r.status, 1);
        for (const [text, what] of [[r.stderr, 'CLI binary'], [lib(pkg), 'native addon']]) {
            assert.match(text, /^OKCODE_NO_NATIVE: okcode: this is a source checkout/);
            assert.ok(text.includes(what), text);
            assert.match(text, /npm run build:native/);
            assert.match(text, /npm install @kedem\/okcode/);
        }
        assert.ok(require('../package.json').scripts['build:native'], 'the command it names exists');
    });

    it('every entry point lists the same commands, and runs each', () => {
        const js = exec(process.execPath, [path.join(REPO, 'bin/okcode.js'), '--help'], { OKCODE_CLI_BINARY: BINARY }).stdout;
        assert.equal(js, exec(BINARY, ['--help']).stdout);
        const body = js.slice(js.indexOf('look up\n'));
        const commands = [...new Set([...body.matchAll(/^ {2}([a-z][a-z-]*)/gm)].map((m) => m[1]))];
        for (const c of ['callers', 'callees', 'subtypes', 'supertypes', 'impact', 'docs', 'coverage']) assert.ok(commands.includes(c), c);
        for (const c of commands) {
            assert.match(exec(BINARY, ['help', c]).stdout, new RegExp(`^okcode ${c}\\b`), `help ${c}`);
            // it is dispatched: whatever it answers, it is a known command
            const r = exec(BINARY, [c, '--root', proj, '--store', path.join(base, 'st-cmds')], { OKDB_NATIVE_BINARY: OKDB_NODE });
            assert.doesNotMatch(r.stderr, /unknown command/, c);
        }
        // README's CLI section names exactly these
        const readme = fs.readFileSync(path.join(REPO, 'README.md'), 'utf8');
        const section = readme.slice(readme.indexOf('\n## CLI'), readme.indexOf('\n## Docs'));
        const listed = [...section.matchAll(/^- (?:look up|edit|manage): (.*)$/gm)].flatMap((m) => [...m[1].matchAll(/`([a-z-]+)/g)].map((x) => x[1]));
        assert.deepEqual([...listed].sort(), [...commands].sort());
        // and the workspace API table names the verbs behind them
        const api = readme.slice(readme.indexOf('\n## API'), readme.indexOf('\n## CLI'));
        for (const m of ['callers', 'callees', 'subtypes', 'supertypes', 'impact', 'docs', 'coverage']) assert.ok(api.includes(`\`${m}(`), `README API: ${m}`);
        const { TOOLS } = require('../lib/tools');
        for (const t of TOOLS) assert.ok(api.includes(`\`${t}\``), `README tools: ${t}`);
    });
});
