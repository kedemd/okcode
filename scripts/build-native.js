#!/usr/bin/env node
'use strict';
// npm run build:native — okcode's addon and CLI binary for THIS machine, built with cargo into native/<key>/, for working in a
// checkout. (What ships is built by scripts/release/build.js against an old glibc.)
const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');
const { ROOT, platformKey } = require('../lib/native/platform');

const target = path.resolve(ROOT, process.env.CARGO_TARGET_DIR || 'target');
const r = spawnSync('cargo', ['build', '--locked', '--release', '-p', 'okcode-node', '-p', 'okcode-cli', ...process.argv.slice(2)], { cwd: ROOT, stdio: 'inherit', env: { ...process.env, CARGO_TARGET_DIR: target } });
if (r.error) {
    console.error(r.error.code === 'ENOENT' ? 'cargo is not installed: https://rustup.rs' : r.error.message);
    process.exit(1);
}
if (r.status !== 0) process.exit(r.status || 1);
const out = path.join(ROOT, 'native', platformKey());
fs.mkdirSync(out, { recursive: true });
const lib = { linux: 'libokcode_node.so', darwin: 'libokcode_node.dylib', win32: 'okcode_node.dll' }[process.platform];
const exe = process.platform === 'win32' ? '.exe' : '';
for (const [from, to] of [[lib, 'okcode.node'], [`okcode${exe}`, `okcode${exe}`]]) {
    // replaced by rename: a process that has the old file loaded keeps it
    const tmp = path.join(out, `.${to}.${process.pid}`);
    fs.copyFileSync(path.join(target, 'release', from), tmp);
    fs.chmodSync(tmp, 0o755);
    fs.renameSync(tmp, path.join(out, to));
}
console.log(`built ${out}`);
