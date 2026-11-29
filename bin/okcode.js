#!/usr/bin/env node
'use strict';
// okcode — the command npm links. It only starts the native CLI binary in the package (native/<key>/okcode), which IS the
// CLI: commands, help and output live there. The binary gets this process's arguments, environment, cwd and stdio as they are
// (no shell), and replaces this process where Node can do that (process.execve); elsewhere it runs as a child whose signals
// and exit code pass through.
//
// Which binary: $OKCODE_CLI_BINARY; else `okcode` beside $OKCODE_NATIVE_BINARY; else the bundled one.
// Which okdb: $OKDB_NATIVE_BINARY; else the @kedem/okdb Node resolves from this package (hoisted, nested, pnpm, linked);
// else the binary looks for itself (docs/NATIVE.md).

const fs = require('fs');
const path = require('path');

const ROOT = path.join(__dirname, '..');
const isFile = (f) => {
    try {
        return fs.statSync(f).isFile();
    } catch {
        return false;
    }
};

function fail(e) {
    process.stderr.write(`${e.code ? `${e.code}: ` : ''}${e.message}\n`);
    process.exitCode = 1;
}

function findBinary() {
    const tried = [];
    if (process.env.OKCODE_CLI_BINARY) {
        // an explicit choice is never silently replaced
        if (isFile(process.env.OKCODE_CLI_BINARY)) return { file: process.env.OKCODE_CLI_BINARY, explicit: true };
        const e = new Error(`okcode: OKCODE_CLI_BINARY points to a missing file: ${process.env.OKCODE_CLI_BINARY}`);
        e.code = 'OKCODE_NO_NATIVE';
        return { error: e };
    }
    if (process.env.OKCODE_NATIVE_BINARY && isFile(process.env.OKCODE_NATIVE_BINARY)) {
        const beside = path.join(path.dirname(process.env.OKCODE_NATIVE_BINARY), 'okcode');
        if (isFile(beside)) return { file: beside };
        tried.push(beside);
    }
    // The bundled key is known without asking which libc this is (process.report is slow): a binary for
    // another libc names a loader that is not here, and that is reported as an unsupported platform.
    if (process.platform === 'linux') {
        const bundled = path.join(ROOT, 'native', `linux-${process.arch}-gnu`, 'okcode');
        if (isFile(bundled)) return { file: bundled };
        tried.push(bundled);
    }
    const { platformKey, missing } = require('../lib/native/platform');
    const key = platformKey();
    const own = path.join(ROOT, 'native', key, 'okcode');
    if (isFile(own)) return { file: own };
    if (!tried.includes(own)) tried.push(own);
    return { error: missing('CLI binary', key, tried) };
}

// okdb's addon as Node resolves it from here.
function okdbAddon() {
    try {
        const dir = path.dirname(require.resolve('@kedem/okdb/package.json'));
        const key = `${process.platform}-${process.arch}${process.platform === 'linux' ? '-gnu' : ''}`;
        const file = path.join(dir, 'native', key, `okdb-node.${key}.node`);
        return isFile(file) ? file : null;
    } catch {
        return null;
    }
}

function noNative(message) {
    const e = new Error(`okcode: ${message}`);
    e.code = 'OKCODE_NO_NATIVE';
    return e;
}
const REINSTALL = 'reinstall @kedem/okcode (in a source checkout: npm run build:native)';

function spawnFailure(file, e) {
    if (e.code === 'ETXTBSY') return noNative(`${file} is being written (an install in progress?): try again`);
    if (e.code === 'EACCES') return noNative(`${file} is not executable here (its mode, or a noexec mount): chmod +x it or ${REINSTALL}`);
    return noNative(`cannot run ${file}: ${e.message}`);
}

// What `file` is, from its headers: { script }, { loader } (an ELF for this machine and the interpreter it names) or
// { bad } (why it cannot be run). Nothing else is ever handed to the system: a file execvp cannot load is run by /bin/sh.
function inspect(file) {
    const fd = fs.openSync(file, 'r');
    try {
        const size = fs.fstatSync(fd).size;
        if (size === 0) return { bad: 'is empty' };
        const h = Buffer.alloc(64);
        const n = fs.readSync(fd, h, 0, 64, 0);
        if (n >= 2 && h.toString('latin1', 0, 2) === '#!') return { script: true };
        if (process.platform !== 'linux') return {};
        if (n < 4 || h.readUInt32BE(0) !== 0x7f454c46) return { bad: 'is not an executable (no ELF header)' };
        if (n < 64) return { bad: 'is truncated' };
        const machine = { x64: 62, arm64: 183 }[process.arch];
        const type = h.readUInt16LE(16);
        if (h[4] !== 2 || h[5] !== 1 || (machine && h.readUInt16LE(18) !== machine)) return { bad: `is not built for ${process.arch}` };
        if (type !== 2 && type !== 3) return { bad: 'is not an executable' };
        const off = Number(h.readBigUInt64LE(32));
        const entry = h.readUInt16LE(54);
        const count = h.readUInt16LE(56);
        // the section table is at the end of the file: the surest sign of a cut one
        const sections = Number(h.readBigUInt64LE(40));
        if (off + entry * count > size || (sections && sections + h.readUInt16LE(58) * h.readUInt16LE(60) > size)) return { bad: 'is truncated' };
        if (!count || entry < 56) return { bad: 'is not an executable' };
        const table = Buffer.alloc(entry * count);
        fs.readSync(fd, table, 0, table.length, off);
        let loader = null;
        for (let i = 0; i < count; i++) {
            const p = i * entry;
            const at = Number(table.readBigUInt64LE(p + 8));
            const len = Number(table.readBigUInt64LE(p + 32));
            const kind = table.readUInt32LE(p);
            if (kind === 1 && at + len > size) return { bad: 'is truncated' };
            if (kind !== 3) continue;
            if (len > 4096 || at + len > size) return { bad: 'is truncated' };
            const b = Buffer.alloc(len);
            fs.readSync(fd, b, 0, len, at);
            loader = b.toString('latin1').replace(/\0.*$/, '');
        }
        return { loader };
    } finally {
        fs.closeSync(fd);
    }
}

function main() {
    const { file: found, explicit, error } = findBinary();
    if (error) return fail(error);
    const file = path.resolve(found);
    let what;
    try {
        fs.accessSync(file, fs.constants.X_OK);
        what = inspect(file);
    } catch (e) {
        return fail(spawnFailure(file, e));
    }
    if (what.script && !explicit) what = { bad: 'is a script, not okcode\'s binary' };
    if (what.bad) return fail(noNative(`${file} ${what.bad}; ${explicit ? 'OKCODE_CLI_BINARY must name an okcode binary or a script' : REINSTALL}`));
    if (what.loader && !fs.existsSync(what.loader)) {
        // built for another libc (musl)
        const { platformKey, SUPPORTED, missing } = require('../lib/native/platform');
        const key = platformKey();
        return fail(SUPPORTED.includes(key) ? noNative(`cannot run ${file}: its loader ${what.loader} is missing`) : missing('CLI binary', key, [file]));
    }
    const env = { ...process.env };
    if (!env.OKDB_NATIVE_BINARY) {
        const okdb = okdbAddon();
        if (okdb) env.OKDB_NATIVE_BINARY = okdb;
    }
    delete env.OKCODE_LAUNCHER_PID;
    const args = process.argv.slice(2);
    if (process.env.OKCODE_LAUNCHER_SPAWN !== '1' && typeof process.execve === 'function' && !what.script && settled(file, args)) {
        try {
            process.execve(file, [file, ...args], env);
        } catch {
            /* refused here (worker, permission model, unsupported): run it as a child */
        }
    }
    runChild(file, args, env);
}

// A refused execve aborts Node, so it is used only where the kernel has no reason left to refuse: not for a file that
// changed in the last ten minutes (it may still be open for writing) nor near the argument size limit.
function settled(file, args) {
    const s = fs.statSync(file);
    if (Date.now() - Math.max(s.mtimeMs, s.ctimeMs) < 600000) return false;
    return args.reduce((n, a) => n + a.length * 3, 0) < 100000;
}

function runChild(file, args, env) {
    const { spawn } = require('child_process');
    let child;
    try {
        child = spawn(file, args, { stdio: 'inherit', shell: false, env: { ...env, OKCODE_LAUNCHER_PID: String(process.pid) } });
    } catch (e) {
        return fail(spawnFailure(file, e));
    }
    const signals = ['SIGINT', 'SIGTERM', 'SIGHUP', 'SIGQUIT', 'SIGUSR2'];
    // A terminal sends these to the child as well: passed on only if it has not ended by itself.
    const fromTerminal = new Set(['SIGINT', 'SIGQUIT', 'SIGHUP']);
    const alive = () => child.exitCode === null && child.signalCode === null;
    const forward = (s) => {
        if (!fromTerminal.has(s)) return child.kill(s);
        setTimeout(() => alive() && child.kill(s), 200);
    };
    for (const s of signals) process.on(s, forward);
    child.on('error', (e) => fail(spawnFailure(file, e)));
    child.on('exit', (code, signal) => {
        if (!signal) {
            process.exitCode = code;
            for (const s of signals) process.removeListener(s, forward);
            return;
        }
        // End the way the CLI did where that is safe to copy; a crash (SIGSEGV, SIGABRT…) is reported as 128+n, as a shell does.
        const status = 128 + (require('os').constants.signals[signal] || 0);
        if (!signals.includes(signal) && signal !== 'SIGKILL') process.exit(status);
        for (const s of signals) process.removeListener(s, forward);
        process.kill(process.pid, signal);
        setTimeout(() => process.exit(status), 500); // ignored here (nohup)
    });
}

main();
