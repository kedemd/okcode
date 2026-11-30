'use strict';
// PHP call binding over a real store: the unique-name tier (apart from resolved callers, at any depth), relinking
// of callers in unchanged files when definitions come and go, overrides, and the name-only group.
const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const OKDB = require('@kedem/okdb');
const { openWorkspace } = require('../lib/workspace');
const { openStore } = require('../lib/store');
const { localFs } = require('../lib/access');
const { tmpRoot } = require('./fixtures/code-fixture');

const FILES = {
    'inc/uniq.php': '<?php\nfunction wp_uniq() {\n  return 1;\n}\n',
    'inc/plug.php': "<?php\nif ( ! function_exists( 'plug' ) ) :\n  function plug() {\n    wp_uniq();\n  }\nendif;\n",
    'app/page.php': '<?php\nfunction page() {\n  return wp_uniq();\n}\nfunction outer() {\n  page();\n}\nfunction late() {\n  added_later();\n}\n',
    'app/far.php': '<?php\nfunction far() {\n  outer();\n}\n',
    'app/svc.php':
        '<?php\nclass Base {\n  public function step() {}\n  final public function fin() {}\n}\nclass Svc extends Base {\n  public function run() {\n    $this->step();\n    $this->fin();\n    self::stat();\n  }\n  public static function stat() {}\n}\nclass Sub extends Svc {\n  public function step() {}\n}\n',
    'app/use.php': '<?php\nfunction u($x) {\n  Svc::stat();\n  $x->step();\n  dup();\n}\nfunction u2($x) {\n  u($x);\n}\n',
    'd1.php': '<?php\nfunction dup() {\n  return 1;\n}\n',
    'd2.php': '<?php\nfunction dup() {\n  dup_helper();\n}\n',
};

describe('PHP calls', () => {
    const cleanups = [];
    after(async () => {
        for (const c of cleanups) await c().catch(() => {});
    });
    async function setup(files = FILES) {
        const { base, root } = tmpRoot('php');
        const put = (rel, text) => {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        };
        for (const [rel, text] of Object.entries(files)) put(rel, text);
        const access = localFs(root);
        const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
        await db.open();
        const st = await openStore({ db, id: 'php', access });
        const ws = await openWorkspace({ id: 'php', access, store: st });
        await ws.refresh();
        cleanups.push(async () => {
            await ws.close();
            await db.close();
            fs.rmSync(base, { recursive: true, force: true });
        });
        return { ws, root, put, rm: (rel) => fs.rmSync(path.join(root, rel)) };
    }
    const names = (g) => g.callers.map((c) => `${c.caller} ${c.depth} ${c.via}`).sort();

    it('a unique function: its own group, followed at depth, never in the resolved list or its counts', async () => {
        const { ws } = await setup();
        const r = await ws.callers('wp_uniq');
        assert.deepEqual([r.total, r.direct, r.sites, r.callers.length], [0, 0, 0, 0]);
        assert.deepEqual(names(r.uniqueName), ['app/page.php#page 1 unique-name', 'inc/plug.php#plug 1 unique-name']);
        assert.equal(r.nameOnly, undefined);
        const d = await ws.callers('wp_uniq', { depth: 3 });
        assert.equal(d.total, 0);
        // page ← outer is a resolved call, but the chain holds a unique-name one
        assert.deepEqual(names(d.uniqueName), ['app/far.php#far 3 unique-name', 'app/page.php#outer 2 local', 'app/page.php#page 1 unique-name', 'inc/plug.php#plug 1 unique-name']);
        const p = await ws.callers('page', { depth: 2 });
        assert.deepEqual(names(p), ['app/page.php#outer 1 local']);
        assert.deepEqual(names(p.uniqueName), ['app/far.php#far 2 unique-name']);
        assert.deepEqual((await ws.callers('wp_uniq', { depth: 3, limit: 1 })).uniqueName.capped, true);
        const diff = '--- a/inc/uniq.php\n+++ b/inc/uniq.php\n@@ -2 +2 @@\n-x\n+function wp_uniq() {\n';
        const i = await ws.impact({ diff, depth: 1 });
        assert.deepEqual(i.impacted, []);
        assert.deepEqual(i.uniqueName.impacted.map((x) => x.caller), ['app/page.php#page', 'inc/plug.php#plug']);
        const c = await ws.callees('app/page.php#page');
        assert.deepEqual([c.resolved, c.uniqueName, c.callees[0].status, c.callees[0].target], [0, 1, 'unique-name', 'inc/uniq.php#wp_uniq']);
    });

    it('callers in unchanged files relink when a second definition comes and goes', async () => {
        const { ws, put, rm } = await setup();
        const bound = async (q = 'inc/uniq.php#wp_uniq') => (await ws.callers(q)).uniqueName?.callers.map((c) => c.caller).sort();
        assert.deepEqual(await bound(), ['app/page.php#page', 'inc/plug.php#plug']);
        put('lib/copy.php', '<?php\nif ($x) {\n  function WP_Uniq() {}\n}\n');
        await ws.refresh({ force: true });
        assert.deepEqual(await bound(), [], 'two definitions (any case): nothing is certain');
        rm('lib/copy.php');
        await ws.refresh({ force: true });
        assert.deepEqual(await bound(), ['app/page.php#page', 'inc/plug.php#plug']);
        // the only one goes, and comes back elsewhere
        rm('inc/uniq.php');
        await ws.refresh({ force: true });
        assert.equal((await ws.callers('wp_uniq')).ok, false);
        put('lib/uniq.php', FILES['inc/uniq.php']);
        await ws.refresh({ force: true });
        assert.deepEqual(await bound('wp_uniq'), ['app/page.php#page', 'inc/plug.php#plug']);
        // a function that did not exist when its caller was indexed
        put('lib/late.php', '<?php\nfunction added_later() {}\n');
        await ws.refresh({ force: true });
        assert.deepEqual(await bound('added_later'), ['app/page.php#late']);
        // one that becomes conditional
        put('lib/late.php', "<?php\nif (!function_exists('added_later')) {\n  function added_later() {}\n}\n");
        await ws.refresh({ force: true });
        assert.deepEqual((await ws.callers('added_later')).uniqueName.callers.map((c) => c.via), ['unique-name-guarded']);
        rm('d2.php');
        await ws.refresh({ force: true });
        assert.deepEqual(await bound('dup'), ['app/use.php#u']);
    });

    it('methods: the class and its parents, overrides listed; a class edited elsewhere relinks', async () => {
        const { ws, put } = await setup();
        const s = await ws.callers('Base.step');
        assert.deepEqual(names(s), ['app/svc.php#Svc.run 1 this']);
        assert.deepEqual(s.overrides, ['app/svc.php#Sub.step']);
        assert.equal(s.ambiguous.sites, 1, '$x->step()');
        assert.deepEqual(names(await ws.callers('Base.fin')), ['app/svc.php#Svc.run 1 this']);
        const st = await ws.callers('Svc.stat');
        assert.deepEqual(names(st), ['app/svc.php#Svc.run 1 self']);
        assert.deepEqual(names(st.uniqueName), ['app/use.php#u 1 unique-name']);
        // a second Svc anywhere: the call from outside binds to neither
        put('old/svc.php', '<?php\nclass Svc {\n  static function stat() {}\n}\n');
        await ws.refresh({ force: true });
        assert.deepEqual((await ws.callers('app/svc.php#Svc.stat')).uniqueName.callers, []);
        // parents in another file
        put('far/k.php', '<?php\nclass K extends Mid {\n  function t() {\n    $this->deep();\n  }\n}\n');
        put('far/mid.php', '<?php\nclass Mid extends Top {\n}\n');
        put('far/top.php', '<?php\nclass Top {\n  function deep() {}\n}\n');
        await ws.refresh({ force: true });
        assert.deepEqual(names((await ws.callers('Top.deep')).uniqueName), ['far/k.php#K.t 1 unique-name']);
        put('far/mid.php', '<?php\nclass Mid extends Top {\n  function deep() {}\n}\n');
        await ws.sync();
        assert.deepEqual((await ws.callers('Top.deep')).uniqueName.callers, []);
        assert.deepEqual(names((await ws.callers('Mid.deep')).uniqueName), ['far/k.php#K.t 1 unique-name']);
        assert.deepEqual((await ws.subtypes('Top', { depth: 3 })).uniqueName.map((x) => x.type), ['far/mid.php#Mid', 'far/k.php#K']);
        assert.deepEqual((await ws.subtypes('Base', { depth: 3 })).subtypes.map((x) => x.type), ['app/svc.php#Svc', 'app/svc.php#Sub']);
    });

    it('include-ambiguous lists and follows name-only callers from the first hop, apart, and ends on cycles', async () => {
        const { ws } = await setup({ ...FILES, 'cyc.php': '<?php\nfunction dup_a() {\n  dup();\n  dup_b();\n}\nfunction dup_b() {\n  dup_a();\n}\n' });
        const q = { depth: 3, includeAmbiguous: true };
        const r = await ws.callers('d1.php#dup', q);
        assert.equal(r.total, 0);
        assert.deepEqual(r.uniqueName.callers, []);
        assert.deepEqual(names(r.nameOnly), ['app/use.php#u 1 name-only', 'app/use.php#u2 2 local', 'cyc.php#dup_a 1 name-only', 'cyc.php#dup_b 2 local']);
        assert.equal((await ws.callers('d1.php#dup', { ...q, limit: 2 })).nameOnly.capped, true);
        // a method's name-only sites have a receiver, a function's have none
        const s = await ws.callers('Base.step', { includeAmbiguous: true });
        assert.deepEqual(names(s.nameOnly), ['app/use.php#u 1 name-only']);
        assert.deepEqual(names((await ws.callers('wp_uniq', q)).nameOnly), []);
    });
});

describe('PHP relinking cost', () => {
    it('follows the name, not the size of the workspace', async () => {
        const time = async (n) => {
            const { base, root } = tmpRoot('phprelink');
            fs.mkdirSync(root, { recursive: true });
            for (let i = 0; i < n; i++) fs.writeFileSync(path.join(root, `f${i}.php`), `<?php\nfunction f${i}() {\n  f${(i + 1) % n}();\n  shared_${i % 50}();\n}\n`);
            fs.writeFileSync(path.join(root, 'def.php'), '<?php\nfunction target_fn() {}\n');
            for (let i = 0; i < 20; i++) fs.writeFileSync(path.join(root, `c${i}.php`), `<?php\nfunction c${i}() {\n  target_fn();\n}\n`);
            const access = localFs(root);
            let reads = 0;
            const counted = { ...access, kind: 'x', root: null, list: (o) => access.list(o), stat: (p, o) => access.stat(p, o), read: (p) => ((reads += p.length), access.read(p)) };
            const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
            await db.open();
            const st = await openStore({ db, id: 'r', access: counted });
            const ws = await openWorkspace({ id: 'r', access: counted, store: st });
            await ws.refresh();
            assert.equal((await ws.callers('target_fn')).uniqueName.total, 20);
            let best = Infinity;
            let read = 0;
            for (let k = 0; k < 4; k++) {
                fs.writeFileSync(path.join(root, 'other.php'), '<?php\nfunction target_fn() {}\n');
                await ws.refresh({ force: true });
                reads = 0;
                const t = process.hrtime.bigint();
                assert.equal((await ws.callers('def.php#target_fn')).uniqueName.total, 0);
                best = Math.min(best, Number(process.hrtime.bigint() - t) / 1e6);
                read = reads;
                fs.rmSync(path.join(root, 'other.php'));
                await ws.refresh({ force: true });
                assert.equal((await ws.callers('target_fn')).uniqueName.total, 20);
            }
            await ws.close();
            await db.close();
            fs.rmSync(base, { recursive: true, force: true });
            return { best, read };
        };
        const a = await time(300);
        const b = await time(1200);
        assert.ok(b.read <= 2, `re-read ${b.read} files`);
        assert.ok(b.best < a.best * 3 + 20, `x4 files: ${a.best.toFixed(1)} → ${b.best.toFixed(1)} ms`);
    });
});
