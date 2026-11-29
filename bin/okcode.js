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
        if (isFile(process.env.OKCODE_CLI_BINARY)) return { file: process.env.OKCODE_CLI_BINARY };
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
    // another libc fails to start, and that is reported as an unsupported platform.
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

function spawnFailure(file, e) {
    if (e.code === 'ENOENT' && isFile(file)) {
        // the file is there: its ELF loader is not (musl)
        const { platformKey, SUPPORTED, missing } = require('../lib/native/platform');
        const key = platformKey();
        if (!SUPPORTED.includes(key)) return missing('CLI binary', key, [file]);
    }
    const err = new Error(`okcode: cannot run ${file}: ${e.message}`);
    err.code = 'OKCODE_NO_NATIVE';
    return err;
}

function main() {
    const { file, error } = findBinary();
    if (error) return fail(error);
    const env = { ...process.env };
    if (!env.OKDB_NATIVE_BINARY) {
        const okdb = okdbAddon();
        if (okdb) env.OKDB_NATIVE_BINARY = okdb;
    }
    delete env.OKCODE_LAUNCHER_PID;
    const args = process.argv.slice(2);
    // execve aborts the process when the kernel refuses the file, so ask first what can be asked.
    let runnable = true;
    try {
        fs.accessSync(file, fs.constants.X_OK);
    } catch (e) {
        return fail(spawnFailure(file, e));
    }
    if (process.platform === 'linux') runnable = elfLoaderPresent(file);
    if (runnable && typeof process.execve === 'function' && process.env.OKCODE_LAUNCHER_SPAWN !== '1') {
        try {
            process.execve(file, [file, ...args], env);
        } catch {
            /* refused here (worker, permission model, unsupported): run it as a child */
        }
    }
    runChild(file, args, env);
}

// Whether the program interpreter an ELF file names exists (true when it names none or the file is not read).
function elfLoaderPresent(file) {
    try {
        const fd = fs.openSync(file, 'r');
        try {
            const h = Buffer.alloc(4096);
            const n = fs.readSync(fd, h, 0, h.length, 0);
            if (n < 64 || h.readUInt32BE(0) !== 0x7f454c46 || h[4] !== 2 || h[5] !== 1) return false;
            const off = Number(h.readBigUInt64LE(32));
            const size = h.readUInt16LE(54);
            const count = h.readUInt16LE(56);
            for (let i = 0; i < count && off + (i + 1) * size <= n; i++) {
                const p = off + i * size;
                if (h.readUInt32LE(p) !== 3) continue; // PT_INTERP
                const b = Buffer.alloc(Number(h.readBigUInt64LE(p + 32)));
                fs.readSync(fd, b, 0, b.length, Number(h.readBigUInt64LE(p + 8)));
                return fs.existsSync(b.toString('latin1').replace(/\0.*$/, ''));
            }
            return true;
        } finally {
            fs.closeSync(fd);
        }
    } catch {
        return false;
    }
}

function runChild(file, args, env) {
    const { spawn } = require('child_process');
    const child = spawn(file, args, { stdio: 'inherit', shell: false, env: { ...env, OKCODE_LAUNCHER_PID: String(process.pid) } });
    const signals = ['SIGINT', 'SIGTERM', 'SIGHUP', 'SIGQUIT', 'SIGUSR2'];
    const forward = (s) => child.kill(s);
    for (const s of signals) process.on(s, forward);
    child.on('error', (e) => fail(spawnFailure(file, e)));
    child.on('exit', (code, signal) => {
        for (const s of signals) process.removeListener(s, forward);
        if (signal) {
            // end the way the CLI did, so the caller sees the same status
            process.kill(process.pid, signal);
            setTimeout(() => process.exit(1), 1000);
        } else {
            process.exitCode = code;
        }
    });
}

main();
