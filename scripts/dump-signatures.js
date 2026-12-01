#!/usr/bin/env node
'use strict';
// node scripts/dump-signatures.js <root> <out.jsonl>
// Every stored symbol of the workspace at <root> (its CLI store, <root>/.okcode, workspace "default"; index
// it first with `okcode sync --root <root>`) as one JSON line { file, kind, name, path, signature }: the input
// of the signature-cleanup differential test (OKCODE_SIG_CORPUS, crates/okcode-core/src/render/sig.rs).
// Reads the store only; nothing in <root> is run.
const fs = require('fs');
const path = require('path');
const okcode = require('../lib/okcode');

async function main() {
    const [root, out] = process.argv.slice(2);
    if (!root || !out) throw new Error('usage: dump-signatures.js <root> <out.jsonl>');
    const oc = await okcode.open({ path: path.join(path.resolve(root), '.okcode') });
    try {
        // the CLI's workspace, opened over the same root (an indexed store: nothing is re-read that did not change)
        const ws = (await oc.workspace('default')) || (await oc.addWorkspace('default', { access: okcode.access.localFs(path.resolve(root)) }));
        const fd = fs.openSync(out, 'w');
        let files = 0;
        let symbols = 0;
        for (let offset = 0; ; ) {
            const page = await ws.files({ limit: 5000, offset });
            for (const f of page.files) {
                if (!f.symbols) continue;
                const s = await ws.symbols(f.file, { limit: 100000 });
                files++;
                for (const x of s.symbols || []) {
                    if (!x.signature) continue;
                    symbols++;
                    fs.writeSync(fd, `${JSON.stringify({ file: f.file, kind: x.kind, name: x.name, path: x.path || x.name, signature: x.signature })}\n`);
                }
            }
            if (!page.truncated || page.next == null) break;
            offset = page.next;
        }
        fs.closeSync(fd);
        console.log(`${root}: ${symbols} signatures from ${files} files -> ${out}`);
    } finally {
        await oc.close();
    }
}
main().catch((e) => {
    console.error(e.message || e);
    process.exit(1);
});
