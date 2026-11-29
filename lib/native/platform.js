'use strict';
// Where okcode's native files are (the addon okcode.node and the CLI binary okcode, native/<key>/ in the package) and
// what to say when one is missing. Loads nothing native.
const fs = require('fs');
const path = require('path');

const ROOT = path.join(__dirname, '..', '..');
const SUPPORTED = ['linux-x64-gnu'];

function platformKey() {
    if (process.platform !== 'linux') return `${process.platform}-${process.arch}`;
    let musl = false;
    try {
        musl = !(process.report && process.report.getReport().header.glibcVersionRuntime);
    } catch {}
    return `linux-${process.arch}-${musl ? 'musl' : 'gnu'}`;
}

// A git checkout carries the Rust sources; the published package does not.
const isCheckout = (root = ROOT) => fs.existsSync(path.join(root, 'Cargo.toml')) && fs.existsSync(path.join(root, 'crates'));

// The error for a missing native file. `what`: 'native addon' | 'CLI binary'.
function missing(what, key, tried, root = ROOT) {
    const supported = SUPPORTED.includes(key);
    const from = tried.length ? ` (tried ${tried.join(', ')})` : '';
    const envs = what === 'CLI binary' ? 'OKCODE_CLI_BINARY' : 'OKCODE_NATIVE_BINARY';
    let message;
    if (isCheckout(root)) {
        message =
            `okcode: this is a source checkout (${root}) and its ${what} for ${key} is not built${from}. ` +
            'Build it here with `npm run build:native` (needs Rust: https://rustup.rs), ' +
            `or install the published package instead: npm install @kedem/okcode${supported ? '' : ` (it supports ${SUPPORTED.join(', ')} only)`}. ` +
            `${envs} can point at an existing one.`;
    } else if (supported) {
        message = `okcode: its ${what} for ${key} is missing${from}; reinstall @kedem/okcode`;
    } else {
        message =
            `okcode: ${key} is not supported yet — okcode ${require(path.join(root, 'package.json')).version} ships a ${what} ` +
            `for ${SUPPORTED.join(', ')} only (${envs} can point at one built for another platform)`;
    }
    const e = new Error(message);
    e.code = supported ? 'OKCODE_NO_NATIVE' : 'OKCODE_UNSUPPORTED_PLATFORM';
    return e;
}

module.exports = { ROOT, SUPPORTED, platformKey, isCheckout, missing };
