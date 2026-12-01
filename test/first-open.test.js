'use strict';
// The first open of a store / workspace: envs are created at once (no wait for a registry row nobody is writing),
// by any number of processes together, and reads never create one.
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawn, spawnSync } = require('child_process');
const OKDB = require('@kedem/okdb');
const oc = require('../lib/okcode');
const { rmShm } = require('./helpers/shm');

const ROUNDS = Number(process.env.OKCODE_FIRST_OPEN_ROUNDS || 3);
const PROCS = 8;
const dirs = [];
const kids = new Set();
after(() => {
    for (const k of kids) k.kill('SIGKILL');
    for (const d of dirs) { fs.rmSync(d, { recursive: true, force: true }); rmShm(d); }
});
function fixture() {
    const base = fs.mkdtempSync(path.join(os.tmpdir(), 'okcode-first-'));
    dirs.push(base);
    const root = path.join(base, 'src');
    fs.mkdirSync(root);
    for (let i = 0; i < 12; i++) fs.writeFileSync(path.join(root, `f${i}.js`), `export function first_${i}() { return ${i}; }\n`);
    return { base, root, store: path.join(base, 'okdb') };
}
const CHILD = `
    const OKDB = require(${JSON.stringify(require.resolve('@kedem/okdb'))});
    const oc = require(${JSON.stringify(require.resolve('../lib/okcode'))});
    const [mode, root, store, at, ...ids] = process.argv.slice(1);
    setTimeout(async () => {
        try {
            let db = null;
            if (mode === 'host') { db = new OKDB(store, { auth: { open: true } }); await db.open(); }
            const m = await oc.open(db ? { db, log: {} } : { path: store, log: {} });
            const out = {};
            for (const id of ids) {
                const ws = await m.addWorkspace(id, { access: oc.access.localFs(root) });
                await ws.refresh({ force: true });
                await ws.flush();
                out[id] = (await ws.files({})).total;
            }
            await m.close();
            if (db) await db.close();
            console.log('DONE ' + JSON.stringify(out));
            process.exit(0);
        } catch (e) { console.log('FAIL ' + (e.code || '') + ' ' + e.stack); process.exit(1); }
    }, Math.max(0, at - Date.now()));`;
function child(mode, c, at, ids) {
    // OKDB_PROCESSOR_CATCHUP_MS: a full-text processor's lease moves between these processes, and the holder learns of the
    // others' writes from okdb's UDP multicast bus. Where there is no multicast route (an offline network namespace, a
    // container without network) every such poke is lost and a flush waits for the holder's idle catch-up, 15 s by default:
    // the 15 / 30 / 45 s rounds this test used to show (okdb item, see the commit). What is tested here is the creation race.
    const k = spawn(process.execPath, ['-e', CHILD, mode, c.root, c.store, String(at), ...ids], { stdio: ['ignore', 'pipe', 'ignore'], env: { ...process.env, OKDB_PROCESSOR_CATCHUP_MS: '500' } });
    kids.add(k);
    let out = '';
    k.stdout.on('data', (d) => { out += d; });
    const timer = setTimeout(() => k.kill('SIGKILL'), 60000);
    const done = new Promise((r) => k.on('exit', (code, sig) => { clearTimeout(timer); kids.delete(k); r({ code, sig, log: out, out: (out.match(/^(DONE|FAIL)[^]*/m) || [out])[0] }); }));
    return { k, done };
}
// What the store holds afterwards, read by a fresh process' worth of instance.
async function check(c, ids, what) {
    const db = new OKDB(c.store, { auth: { open: true } });
    await db.open();
    try {
        const m = await oc.open({ db, log: {} });
        for (const id of ids) {
            const ws = await m.addWorkspace(id, { access: oc.access.localFs(c.root) });
            await ws.refresh({ force: true });
            await ws.flush();
            assert.equal((await ws.files({})).total, 12, `${what}: ${id} files`);
            assert.equal((await ws.find('first_7')).filter((x) => x.name === 'first_7').length, 1, `${what}: ${id} symbol`);
        }
        const w = (await m.workspaces()).map((x) => x.id).sort();
        assert.deepEqual(w, [...ids].sort(), what);
        const envs = fs.readdirSync(c.store).filter((f) => f.startsWith('okcode') && !f.endsWith('.links.lock')).sort();
        assert.deepEqual(envs, ['okcode', ...ids.map((i) => `okcode_${i}`)].sort(), `${what}: one env each`);
        await m.close();
    } finally { await db.close(); }
}

describe('first open', () => {
    it('never waits for a registry row (strace: no 25/50/75/100 ms sleeps)', (t) => {
        if (spawnSync('strace', ['-V']).status !== 0) return t.skip('no strace');
        for (const mode of ['path', 'host']) {
            const c = fixture();
            const log = path.join(c.base, 'trace');
            const r = spawnSync('strace', ['-f', '-o', log, '-e', 'trace=clock_nanosleep,nanosleep', process.execPath, '-e', CHILD, mode, c.root, c.store, '0', 'w1', 'w2'], { encoding: 'utf8', timeout: 120000 });
            if (/ptrace|not permitted/i.test(r.stderr)) return t.skip('strace may not trace here');
            assert.match(r.stdout, /DONE/, r.stdout);
            const sleeps = fs.readFileSync(log, 'utf8').split('\n').filter((l) => /nanosleep\(.*tv_sec=0, tv_nsec=(50|75|100)000000/.test(l));
            assert.deepEqual(sleeps, [], mode);
        }
    });

    for (const mode of ['path', 'host']) {
        it(`${PROCS} processes open a brand-new store together (${mode})`, { timeout: 600000 }, async () => {
            for (let r = 0; r < ROUNDS; r++) {
                const c = fixture();
                const at = Date.now() + 700;
                const all = await Promise.all(Array.from({ length: PROCS }, () => child(mode, c, at, ['w']).done));
                for (const x of all) assert.equal(x.out.trim(), 'DONE {"w":12}', `round ${r}: ${x.code} ${x.sig}`);
                await check(c, ['w'], `round ${r}`);
            }
        });
    }

    it(`${PROCS} processes add new workspaces to one store together`, { timeout: 600000 }, async () => {
        for (let r = 0; r < ROUNDS; r++) {
            const c = fixture();
            await check(c, ['w'], 'made');
            const at = Date.now() + 700;
            // default, okcode, w + these two = 5: the last one okdb's free tier allows is raced for too
            const all = await Promise.all(Array.from({ length: PROCS }, (_, i) => child(i % 2 ? 'host' : 'path', c, at, ['n0', 'n1']).done));
            for (const x of all) assert.equal(x.out.trim(), 'DONE {"n0":12,"n1":12}', `round ${r}: ${x.code} ${x.sig}`);
            await check(c, ['w', 'n0', 'n1'], `round ${r}`);
        }
    });

    it('kill -9 while creating, with others opening: the store comes up', { timeout: 600000 }, async () => {
        for (let r = 0; r < ROUNDS; r++) {
            const c = fixture();
            const at = Date.now() + 700;
            const victims = [0, 1, 2].map(() => child('path', c, at, ['w']));
            const kill = new Promise((res) => setTimeout(() => { for (const v of victims) v.k.kill('SIGKILL'); res(); }, at - Date.now() + 5 + ((r * 17) % 120)));
            const others = r % 2 ? [0, 1].map(() => child('host', c, at, ['w']).done) : [];
            await kill;
            await Promise.all(victims.map((v) => v.done));
            for (const x of await Promise.all(others)) assert.equal(x.out.trim(), 'DONE {"w":12}', `round ${r}: ${x.code} ${x.sig}`);
            const after = await child('path', c, 0, ['w']).done;
            assert.equal(after.out.trim(), 'DONE {"w":12}', `round ${r}`);
            await check(c, ['w'], `round ${r}`);
        }
    });

    it('reads never create an env; a removed workspace is gone and can be added again', async () => {
        const c = fixture();
        const db = new OKDB(c.store, { auth: { open: true } });
        await db.open();
        try {
            const m = await oc.open({ db, log: {} });
            const envs = () => fs.readdirSync(c.store).filter((f) => f.startsWith('okcode') && !f.endsWith('.links.lock')).sort();
            assert.deepEqual(envs(), ['okcode']);
            await m.status();
            await m.workspaces();
            await assert.rejects(Promise.resolve().then(() => m.status('nope')));
            await assert.rejects(Promise.resolve().then(() => m.reset('nope', { scope: 'all' })));
            await m.removeWorkspace('nope').catch(() => {});
            await m.removeOrphaned().catch(() => {});
            assert.deepEqual(envs(), ['okcode'], 'no read created one');
            // registered in okcode but its env is gone: status says so and does not recreate it
            await m.addWorkspace('w', { access: oc.access.localFs(c.root) });
            assert.deepEqual(envs(), ['okcode', 'okcode_w']);
            await m.close();
            await db.removeEnvironment('okcode_w');
            const m2 = await oc.open({ db, log: {} });
            assert.equal((await m2.status('w')).workspaces[0].missing, true);
            assert.deepEqual(envs(), ['okcode']);
            const ws = await m2.addWorkspace('w', { access: oc.access.localFs(c.root) });
            await ws.refresh({ force: true });
            assert.equal((await ws.files({})).total, 12);
            await m2.removeWorkspace('w');
            assert.deepEqual(envs(), ['okcode']);
            const again = await m2.addWorkspace('w', { access: oc.access.localFs(c.root) });
            await again.refresh({ force: true });
            assert.equal((await again.files({})).total, 12);
            await m2.close();
        } finally { await db.close(); }
    });
});
