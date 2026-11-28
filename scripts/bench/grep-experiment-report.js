#!/usr/bin/env node
'use strict';
// Summarise grep-experiment.js outputs: p50/p95/max per config per corpus, soundness vs config A,
// and a per-kind breakdown for the last config.
//   node scripts/bench/grep-experiment-report.js DIR   (files named CORPUS-CONFIG.json)
const fs = require('fs');
const path = require('path');
const dir = process.argv[2];
const runs = fs.readdirSync(dir).filter((f) => f.endsWith('.json')).map((f) => JSON.parse(fs.readFileSync(path.join(dir, f), 'utf8')));
const pct = (xs, p) => { const s = [...xs].sort((a, b) => a - b); return s[Math.min(s.length - 1, Math.ceil(p * s.length) - 1)]; };
const f1 = (x) => (x == null ? '-' : x.toFixed(1));
for (const corpus of [...new Set(runs.map((r) => r.corpus))]) {
    const cs = runs.filter((r) => r.corpus === corpus).sort((a, b) => a.config.localeCompare(b.config));
    console.log(`\n## ${corpus}\n`);
    console.log('| config | index ms | p50 | p95 | max | trigram |');
    console.log('|---|---|---|---|---|---|');
    for (const r of cs) {
        const ms = r.rows.map((x) => x.ms);
        const tg = r.trigram && r.trigram.docs != null ? `${r.trigram.docs} docs, ${(r.trigram.memoryBytes / 2 ** 20).toFixed(1)} MiB, build ${r.trigram.buildMs.toFixed(0)} ms` : '';
        console.log(`| ${r.config} | ${r.indexMs} | ${f1(pct(ms, 0.5))} | ${f1(pct(ms, 0.95))} | ${f1(Math.max(...ms))} | ${tg} |`);
    }
    const A = cs.find((r) => r.config === 'A');
    for (const r of cs) {
        if (!A || r === A) continue;
        r.rows.forEach((x, i) => {
            const a = A.rows[i];
            if (JSON.stringify(a.total) !== JSON.stringify(x.total) || JSON.stringify(a.hits) !== JSON.stringify(x.hits)) {
                console.log(`MISMATCH ${corpus} ${r.config} ${JSON.stringify(x.pattern)} ${JSON.stringify(x.opts)}: A ${JSON.stringify(a.total)} vs ${JSON.stringify(x.total)}`);
            }
        });
    }
    console.log('\n| query | ' + cs.map((r) => r.config).join(' | ') + ' | D via | D cand | D calls | D bytes | D read ms | D match ms |');
    console.log('|---|' + cs.map(() => '---|').join('') + '---|---|---|---|---|---|');
    const D = cs[cs.length - 1];
    D.rows.forEach((x, i) => {
        const calls = Object.entries(x.calls).map(([k, v]) => `${k}:${v.calls}`).join(' ');
        console.log(`| ${x.kind} \`${x.pattern.replace(/\|/g, '\\|')}\`${x.opts.caseSensitive ? ' cs=' + x.opts.caseSensitive : ''} | ${cs.map((r) => f1(r.rows[i].ms)).join(' | ')} | ${x.via} | ${x.candidates} | ${calls} | ${x.bytesMatched ?? '-'} | ${f1(x.readMs)} | ${f1(x.matchMs)} |`);
    });
}
