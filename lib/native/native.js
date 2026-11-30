'use strict';
// Loads okcode's native addon (Rust). @kedem/okcode bundles it per supported platform under native/<key>/okcode.node
// (with the standalone CLI binary next to it, native/<key>/okcode). Order: $OKCODE_NATIVE_BINARY (any okcode .node
// file), else the bundled binary for this platform.
const fs = require('fs');
const path = require('path');
const { ROOT, platformKey, missing } = require('./platform');

function load() {
    const key = platformKey();
    const tried = [];
    const candidates = [];
    if (process.env.OKCODE_NATIVE_BINARY) candidates.push(process.env.OKCODE_NATIVE_BINARY);
    candidates.push(path.join(ROOT, 'native', key, 'okcode.node'));
    for (const file of candidates) {
        if (!fs.existsSync(file)) {
            tried.push(file);
            continue;
        }
        return require(file);
    }
    throw missing('native addon', key, tried);
}

module.exports = load();
module.exports.platformKey = platformKey;
