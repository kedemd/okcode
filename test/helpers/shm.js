'use strict';
// okdb keeps a store's shared state in /dev/shm, named after the store's path ('/' -> '-'). A process killed by a signal
// (the crash and signal tests do it on purpose) cannot remove its entries: a test removes those of its own directories.
const fs = require('fs');

function rmShm(dir) {
    if (!dir || !fs.existsSync('/dev/shm')) return;
    const prefix = dir.replace(/\//g, '-');
    for (const f of fs.readdirSync('/dev/shm')) {
        if (f.startsWith(prefix)) fs.rmSync(`/dev/shm/${f}`, { force: true });
    }
}

module.exports = { rmShm };
