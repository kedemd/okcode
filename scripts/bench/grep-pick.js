#!/usr/bin/env node
'use strict';
// Sample identifiers from a corpus with their file frequency (helper for grep-experiment queries).
//   node scripts/bench/grep-pick.js DIR EXT[,EXT]
const fs = require('fs');
const path = require('path');
const root = path.resolve(process.argv[2]);
const exts = (process.argv[3] || '.js').split(',');
const SKIP = new Set(['node_modules', '.git', 'vendor', 'dist', 'out', 'build']);
const files = [];
(function walk(d) {
    for (const e of fs.readdirSync(d, { withFileTypes: true })) {
        if (e.name.startsWith('.') || SKIP.has(e.name)) continue;
        const p = path.join(d, e.name);
        if (e.isDirectory()) walk(p);
        else if (exts.some((x) => e.name.endsWith(x))) files.push(p);
    }
})(root);
const df = new Map();
let nonAscii = new Map();
for (const f of files) {
    const t = fs.readFileSync(f, 'utf8');
    for (const w of new Set(t.match(/[A-Za-z_][A-Za-z0-9_]{5,}/g) || [])) df.set(w, (df.get(w) || 0) + 1);
    for (const w of new Set(t.match(/[^\x00-\x7f]{2,}/g) || [])) nonAscii.set(w, (nonAscii.get(w) || 0) + 1);
}
const all = [...df].filter(([w]) => /[a-z]/.test(w) && /[A-Z_]/.test(w.slice(1)));
const pick = (lo, hi, n) => all.filter(([, c]) => c >= lo && c <= hi).sort(() => Math.random() - 0.5).slice(0, n);
console.log('files', files.length);
console.log('rare (1-3)', pick(1, 3, 12));
console.log('mid (10-60)', pick(10, 60, 12));
console.log('common (300+)', pick(300, 1e9, 8));
console.log('nonascii', [...nonAscii].sort((a, b) => b[1] - a[1]).slice(0, 8));
