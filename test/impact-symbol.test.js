'use strict';
// impact('symbol'): one definition's callers by level and the tests among them. A name several definitions share is
// never merged; aliased imports resolve; cycles end; depth and limit cut; name-only sites stay apart. The change form
// (impact({ since, diff })) is untouched.

const { describe, it, before, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');
const OKDB = require('@kedem/okdb');
const { openWorkspace } = require('../lib/workspace');
const { openStore } = require('../lib/store');
const { localFs } = require('../lib/access');
const { createTools } = require('../lib/tools');
const { tmpRoot } = require('./fixtures/code-fixture');

const BIN = path.join(__dirname, '..', 'bin', 'okcode.js');
const CLI = process.env.OKCODE_CLI_BIN ? [process.env.OKCODE_CLI_BIN] : [process.execPath, BIN];

const FILES = {
    'lib/util.ts': 'export function helper() { return 1; }\nexport class Repo {\n  save() { return 1; }\n}\nexport class SubRepo extends Repo {\n  save() { return 2; }\n}\nexport function alone() { return 0; }\n',
    // two `dup`s, and a method of the same name
    'a/dup.ts': 'export function dup() { return 1; }\n',
    'b/dup.ts': 'export function dup() { return 2; }\nexport class Box {\n  dup() { return 3; }\n}\n',
    'x/a/dup.ts': 'export function other() { return 4; }\n',
    'usea.ts': "import { dup } from './a/dup';\nexport function callsA() { return dup(); }\n",
    'useb.ts': "import { dup } from './b/dup';\nexport function callsB() { return dup(); }\n",
    // aliased imports, also through a re-export
    'alias.ts': "import { helper as h } from './lib/util';\nexport function viaAlias() { return h(); }\n",
    'index.ts': "export { helper } from './lib/util';\n",
    'alias2.ts': "import { helper as hh } from './index';\nexport function viaIndex() { return hh(); }\n",
    'mid.ts': "import { viaAlias } from './alias';\nexport function mid() { return viaAlias(); }\n",
    'top.ts': "import { mid } from './mid';\nexport function topFn() { return mid(); }\n",
    'tests/top.test.ts': "import { topFn } from '../top';\nexport function testTop() { return topFn(); }\n",
    'tests/alias.test.ts': "import { viaAlias } from '../alias';\ntest('x', () => { viaAlias(); });\n",
    // a cycle, and direct recursion
    'cycle.ts': 'export function ping(n: number): number { return pong(n); }\nexport function pong(n: number): number { return ping(n); }\nexport function rec(n: number): number { return n ? rec(n - 1) : 0; }\n',
    // name only: nothing binds the receiver
    'loose.ts': 'export function loose(thing: any) { return thing.save(); }\n',
    'tests/loose.test.ts': 'export function testLoose(thing: any) { return thing.save(); }\n',
    'deep.ts':
        'export function deepTarget() { return 1; }\nexport function deepMid() { return deepTarget(); }\n' +
        'export class BaseRun { go() { return 1; } }\nexport class SubRun extends BaseRun { go() { return 2; } }\n' +
        'export function useBase() { const b = new BaseRun(); return b.go(); }\n' +
        'export function under() { return 1; }\nexport class SubTwo extends BaseRun {\n  go() {\n    return under();\n  }\n}\n' +
        "import { Outside } from 'some-lib';\nexport class Ext extends Outside { go2() { return 1; } }\n",
    'far.ts': 'export function farCaller(x: any) { return x.deepMid(); }\n',
    'tests/far.test.ts': 'export function testFar(x: any) { return x.deepMid(); }\n',
    'java/A.java': 'public class A {\n  int over(int a) { return a; }\n  int over(String a) { return 1; }\n}\n',
    'README.md': '# R\n\nUse `helper` here.\n',
};

FILES['hub.ts'] = 'export class Hub {\n  hit() {\n    return hubMid();\n  }\n}\nexport function hubMid() { return 1; }\nexport function hubFn() { return 1; }\n';
for (let i = 0; i < 60; i++) FILES[`tests/hub${i}.test.ts`] = `import { hubFn } from '../hub';\nexport function t${i}(x: any) {\n  x.hit();\n  return hubFn();\n}\n`;

describe('impact of one symbol', () => {
    let base;
    let root;
    let db;
    let ws;
    before(async () => {
        ({ base, root } = tmpRoot('impact'));
        for (const [rel, text] of Object.entries(FILES)) {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        }
        const access = localFs(root);
        db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
        await db.open();
        const store = await openStore({ db, id: 'impact', access });
        ws = await openWorkspace({ id: 'impact', access, store });
        await ws.refresh();
    });
    after(async () => {
        await ws.close();
        await db.close();
        fs.rmSync(base, { recursive: true, force: true });
    });
    const cli = (...a) => spawnSync(CLI[0], [...CLI.slice(1), 'impact', ...a, '--full', '--root', root, '--store', path.join(base, 'cli')], { encoding: 'utf8', timeout: 60000, env: { ...process.env, OKCODE_VERBOSE: '' } });
    const at = (r, d) => r.impacted.filter((c) => c.depth === d).map((c) => c.caller).sort();

    it('callers by level through aliased imports and a re-export, with the tests and docs', async () => {
        const r = await ws.impact('helper', { depth: 4 });
        assert.equal(r.ok, true);
        assert.equal(r.symbol, 'lib/util.ts#helper');
        assert.deepEqual(at(r, 1), ['alias.ts#viaAlias', 'alias2.ts#viaIndex']);
        assert.deepEqual(at(r, 2), ['mid.ts#mid', 'tests/alias.test.ts#(top level)']);
        assert.deepEqual(at(r, 3), ['top.ts#topFn']);
        assert.deepEqual(at(r, 4), ['tests/top.test.ts#testTop']);
        assert.deepEqual(r.levels, [{ depth: 1, callers: 2 }, { depth: 2, callers: 2 }, { depth: 3, callers: 1 }, { depth: 4, callers: 1 }]);
        assert.deepEqual([...r.tests].sort(), ['tests/alias.test.ts', 'tests/top.test.ts']);
        assert.deepEqual(r.docFiles, ['README.md']);
        assert.deepEqual(r, await ws.impact({ symbol: 'helper', depth: 4 }), 'both forms');
        assert.equal(r.depthCut, false);
        assert.equal((await ws.impact('helper', { depth: 3 })).depthCut, true);
    });

    it('depth: default 2, limited, at most 5; limit caps', async () => {
        assert.equal((await ws.impact('helper')).depth, 2);
        const one = await ws.impact('helper', { depth: 1 });
        assert.deepEqual([one.total, one.tests], [2, []]);
        assert.equal((await ws.impact('helper', { depth: 99 })).depth, 5);
        const cut = await ws.impact('helper', { depth: 5, limit: 3 });
        assert.deepEqual([cut.total, cut.capped, cut.atLeast], [3, true, 3]);
        const whole = await ws.impact('helper', { depth: 5, limit: 6 });
        assert.deepEqual([whole.total, whole.capped, whole.atLeast], [6, false, null]);
    });

    it('a shared name lists its candidates, merges nothing', async () => {
        const r = await ws.impact('dup');
        assert.deepEqual([r.ok, r.ambiguous, r.total], [false, true, 3]);
        assert.deepEqual(r.candidates.map((c) => [c.symbol, c.line]), [['a/dup.ts#dup', 1], ['b/dup.ts#dup', 1], ['b/dup.ts#Box.dup', 3]]);
        assert.equal(r.impacted, undefined);
        assert.deepEqual(at(await ws.impact('a/dup.ts#dup'), 1), ['usea.ts#callsA']);
        assert.deepEqual(at(await ws.impact('b/dup.ts#dup'), 1), ['useb.ts#callsB'], 'the function, not Box.dup');
        assert.equal((await ws.impact('Box.dup')).symbol, 'b/dup.ts#Box.dup');
        assert.equal((await ws.impact('dup.ts#dup')).ambiguous, true, 'a file suffix two files match');
        const save = await ws.impact('save');
        assert.equal(save.ambiguous, true);
        // every candidate can be asked as listed
        for (const c of [...r.candidates, ...save.candidates]) assert.equal((await ws.impact(c.symbol)).symbol, c.symbol);
    });

    it('name-only sites are apart, with their tests; overrides are listed', async () => {
        const r = await ws.impact('lib/util.ts#Repo.save');
        assert.equal(r.total, 0);
        assert.deepEqual(r.tests, []);
        assert.equal(r.nameOnly.sites, 2);
        assert.deepEqual(r.nameOnly.shown.map((s) => s.caller).sort(), ['loose.ts#loose', 'tests/loose.test.ts#testLoose']);
        assert.deepEqual(r.nameOnly.tests, ['tests/loose.test.ts']);
        assert.deepEqual(r.overrides, ['lib/util.ts#SubRepo.save']);
        assert.equal((await ws.impact('alone')).nameOnly.sites, 0);
    });

    const codes = (r) => r.reasons.map((x) => x.code);

    it('name-only sites of the callers walked are counted, not followed, with their tests', async () => {
        const r = await ws.impact('deepTarget', { depth: 3 });
        assert.deepEqual(r.impacted.map((c) => c.caller), ['deep.ts#deepMid']);
        assert.equal(r.nameOnly.sites, 0);
        assert.deepEqual(r.nameOnly.deeper, { skipped: false, sites: 2, callers: 1, atLeast: false, tests: ['tests/far.test.ts'], testsTotal: 1, testsAtLeast: false });
        assert.equal(r.complete, false);
        assert.deepEqual(codes(r), ['name-only-deeper']);
        const out = cli('deepTarget', '--depth', '3').stdout;
        assert.match(out, /2 call site\(s\) by name only of 1 walked caller\(s\) — not followed/);
        assert.match(out, /no test file among these resolved callers — tests may still reach it/);
        assert.match(out, /1 more test file\(s\) with name-only calls of its callers:\n {2}tests\/far\.test\.ts/);
    });

    it('overridden: the base members a method overrides, with their callers and tests', async () => {
        const r = await ws.impact('SubRun.go');
        assert.deepEqual(r.overridden, [{ symbol: 'deep.ts#BaseRun.go', callers: 1, sites: 1, tests: [], testsTotal: 0 }]);
        assert.ok(codes(r).includes('overridden'));
        assert.deepEqual((await ws.impact('BaseRun.go')).overridden, []);
        const under = await ws.impact('under');
        assert.deepEqual(under.impacted.map((c) => c.caller), ['deep.ts#SubTwo.go']);
        assert.ok(codes(under).includes('overridden-deeper'), JSON.stringify(under.reasons));
        assert.match(cli('SubRun.go').stdout, /overrides 1 base member\(s\)[^]*deep\.ts#BaseRun\.go {2}1 caller\(s\)/);
    });

    it('a method of a class with a base outside the workspace says so', async () => {
        assert.ok(codes(await ws.impact('Ext.go2')).includes('unresolved-base'));
    });

    it('every answer carries its scope; complete and reasons follow what was cut', async () => {
        const alone = await ws.impact('alone');
        assert.deepEqual([alone.complete, codes(alone)], [false, []], 'value references are never covered');
        assert.deepEqual([alone.scope.walked, alone.scope.notCovered], [['call'], ['value-reference', 'dynamic', 'other-reference']]);
        assert.ok(codes(await ws.impact('helper', { depth: 1 })).includes('depth'));
        assert.ok(codes(await ws.impact('helper', { depth: 5, limit: 1 })).includes('limit'));
        assert.ok(codes(await ws.impact('lib/util.ts#Repo')).includes('members'));
        const out = cli('alone').stdout;
        assert.match(out, /scope: resolved call edges within depth 2; not a function passed, stored or aliased as a value/);
        assert.doesNotMatch(out, /incomplete:/);
        assert.doesNotMatch(out, /none found|0 test/);
        const tools = createTools({ workspace: async () => ws, workspaces: () => [{ id: 'impact', root }] });
        const t = await tools.render('code_impact', { full: true, symbol: 'alone' });
        assert.match(t, /no test file among these resolved callers[^]*scope: resolved call edges within depth 2; not a function/);
        assert.doesNotMatch(t, /incomplete:/);
        assert.doesNotMatch(t, /none found|tests to run/);
    });

    it('overloads are one definition, and it says so', async () => {
        const r = await ws.impact('over');
        assert.deepEqual([r.ok, r.declarations], [true, 2]);
        assert.match(cli('over').stdout, /\(2 declarations of this path taken together, lines \d+-\d+, \d+-\d+\)/);
    });

    it('a hub is bounded: name-only lists, the tool text, a capped walk', async () => {
        const r = await ws.impact('Hub.hit', { limit: 1000 });
        assert.deepEqual([r.nameOnly.sites, r.nameOnly.tests.length, r.nameOnly.testsTotal, r.nameOnly.testsAtLeast], [60, 20, 60, false]);
        const out = cli('Hub.hit').stdout;
        assert.match(out, /60 more test file\(s\) with name-only calls:/);
        assert.match(out, /\[showing 20 of 60\]/);
        assert.ok(out.split('\n').length < 70, out);
        const deep = (await ws.impact('hubMid')).nameOnly.deeper;
        assert.deepEqual([deep.sites, deep.tests.length, deep.testsTotal], [60, 20, 60]);
        const cut = await ws.impact('hubFn', { limit: 3 });
        assert.deepEqual([cut.capped, cut.nameOnly.deeper.skipped, cut.nameOnly.deeper.atLeast], [true, true, true]);
        assert.match(cut.reasons.find((x) => x.code === 'limit').text, /not looked at/);
        assert.match(cli('hubFn', '--limit', '3').stdout, /not looked at \(the walk stopped at its limit\)/);
        const tools = createTools({ workspace: async () => ws, workspaces: () => [{ id: 'impact', root }], grepMaxChars: 3000 });
        for (const symbol of ['hubFn', 'Hub.hit', 'hubMid']) {
            const t = await tools.render('code_impact', { full: true, symbol });
            assert.ok(t.length <= 3000, `${symbol} ${t.length}`);
            assert.match(t, /\nscope: resolved call edges/);
        }
        assert.match(await tools.render('code_impact', { full: true, symbol: 'hubFn' }), /\[showing \d+ of 60 callers/);
    });

    it('ambiguousLimit / ambiguousOffset page the name-only sites listed; the counts stay whole', async () => {
        const all = await ws.callers('Hub.hit', { ambiguousLimit: 100 });
        assert.deepEqual([all.ambiguous.sites, all.ambiguous.shown.length], [60, 60]);
        assert.equal((await ws.callers('Hub.hit')).ambiguous.shown.length, 8, 'default unchanged');
        const page = await ws.callers('Hub.hit', { ambiguousLimit: 5, ambiguousOffset: 10 });
        assert.deepEqual([page.ambiguous.sites, page.ambiguous.shown], [60, all.ambiguous.shown.slice(10, 15)]);
        assert.deepEqual((await ws.callers('Hub.hit', { ambiguousLimit: 0 })).ambiguous.shown, []);
        assert.deepEqual((await ws.callers('Hub.hit', { ambiguousOffset: 70 })).ambiguous.shown, []);
        const imp = await ws.impact('Hub.hit', { limit: 1000, ambiguousLimit: 3, ambiguousOffset: 58 });
        assert.deepEqual([imp.nameOnly.sites, imp.nameOnly.shown.length], [60, 2]);
        const whole = await ws.impact('Hub.hit', { limit: 1000 });
        assert.deepEqual(imp.nameOnly.shown, whole.nameOnly.shown.slice(58, 60));
        assert.equal(whole.nameOnly.shown.length, 60, 'default (100) unchanged');
    });

    it('a bad depth and a misplaced symbol are errors', async () => {
        for (const d of ['x', '0', '-1', '1.5', '']) {
            const r = cli('helper', `--depth=${d}`);
            assert.equal(r.status, 1, d);
            assert.match(r.stderr, /--depth must be a whole number/, d);
        }
        assert.equal(cli('helper', '--depth').status, 1, 'bare');
        assert.match(cli('--symbol', 'helper').stderr, /takes the symbol as an argument/);
        for (const depth of [0, -1, 1.5, 'x', '2', true]) assert.match((await ws.impact('helper', { depth })).reason, /depth must be/);
        assert.equal((await ws.impact({ symbol: 'helper', depth: null })).depth, 2);
    });

    it('cycles and recursion end, and the symbol is not its own caller', async () => {
        const r = await ws.impact('ping', { depth: 5 });
        assert.deepEqual(r.impacted.map((c) => c.caller), ['cycle.ts#pong']);
        assert.equal(r.recursive, true);
        const rec = await ws.impact('rec');
        assert.deepEqual([rec.total, rec.recursive], [0, true]);
        assert.equal((await ws.impact('helper')).recursive, false);
        const capped = await ws.impact('ping', { depth: 5, limit: 1 });
        assert.deepEqual([capped.total, capped.capped], [1, false], 'itself does not use up the limit');
    });

    it('refuses: unknown, empty, a symbol together with a change', async () => {
        assert.match((await ws.impact('nope')).reason, /no symbol named "nope"/);
        assert.equal((await ws.impact('')).ok, false);
        assert.match((await ws.impact('helper', { since: 'HEAD' })).reason, /not both/);
        assert.match((await ws.impact({ symbol: 'helper', diff: '' })).reason, /not both/);
    });

    it('the change form is as before: no symbol, null or empty', async () => {
        const diff = '--- a/lib/util.ts\n+++ b/lib/util.ts\n@@ -1 +1 @@\n-x\n+y\n';
        const r = await ws.impact({ diff, depth: 1 });
        assert.deepEqual(r.changed.map((c) => c.symbol), ['lib/util.ts#helper']);
        assert.equal(r.levels, undefined);
        assert.deepEqual(await ws.impact({ diff, depth: 1, symbol: null }), r);
        assert.deepEqual(await ws.impact({ diff, depth: 1, symbol: '' }), r);
    });

    it('sees an edit of the definition made outside okcode', async () => {
        const f = path.join(root, 'lib/util.ts');
        fs.writeFileSync(f, FILES['lib/util.ts'].replace('export function alone', '\n\nexport function alone'));
        const r = await ws.impact('alone');
        assert.deepEqual(r.lines, ['10-10']);
        fs.writeFileSync(f, FILES['lib/util.ts']);
    });

    it('code_impact { symbol }: levels, candidates, labels; its schema', async () => {
        const tools = createTools({ workspace: async () => ws, workspaces: () => [{ id: 'impact', root }] });
        const t = await tools.render('code_impact', { full: true, symbol: 'helper', depth: 3 });
        assert.match(t, /^5 caller\(s\) of lib\/util\.ts#helper within depth 3\nlevel 1:\n {2}alias/);
        assert.match(t, /level 3:\n {2}top\.ts#topFn/);
        assert.match(t, /tests to run \(1\): tests\/alias\.test\.ts/);
        const d = await tools.render('code_impact', { full: true, symbol: 'dup' });
        assert.match(d, /^\(code_impact dup\) — "dup" is 3 definitions/);
        assert.match(d, /b\/dup\.ts#Box\.dup/);
        assert.match(await tools.render('code_impact', { full: true, symbol: 'Repo.save', since: '' }), /NAME ONLY[^]*\[name only\][^]*tests with name-only calls \(1\): tests\/loose\.test\.ts/);
        const s = tools.schemas().find((x) => (x.name || (x.function && x.function.name)) === 'code_impact');
        const text = JSON.stringify(s);
        assert.match(text, /"symbol":\{"type":"string"/);
        assert.match(text, /"since"/);
        assert.doesNotMatch(text, /"required":\[[^\]]*"symbol"/);
    });

    it('okcode impact <symbol>: levels, --json, exit codes', () => {
        const run = (...a) => spawnSync(CLI[0], [...CLI.slice(1), 'impact', ...a, '--full', '--root', root, '--store', path.join(base, 'cli')], { encoding: 'utf8', timeout: 60000, env: { ...process.env, OKCODE_VERBOSE: '' } });
        const r = run('helper', '--depth', '3');
        assert.equal(r.status, 0, r.stderr);
        assert.match(r.stdout, /5 caller\(s\) of lib\/util\.ts#helper within depth 3\n\n {2}level 1 — 2 caller\(s\)\n/);
        assert.match(r.stdout, /1 test file\(s\) to run:\n {2}tests\/alias\.test\.ts/);
        const d = run('dup');
        assert.equal(d.status, 1);
        for (const c of ['a/dup.ts#dup', 'b/dup.ts#dup', 'b/dup.ts#Box.dup']) assert.ok(d.stdout.includes(c), c);
        assert.doesNotMatch(d.stdout, /callsA|callsB/);
        const dj = run('dup', '--json');
        assert.equal(dj.status, 1);
        assert.equal(JSON.parse(dj.stdout).candidates.length, 3);
        assert.equal(JSON.parse(run('helper', '--json').stdout).symbol, 'lib/util.ts#helper');
        assert.match(run('Repo.save').stdout, /by name only[^]*\[name only\]/);
        assert.equal(run('nope').status, 1);
        assert.equal(run('helper', 'ping').status, 1);
        assert.equal(run('helper', '--since', 'HEAD').status, 1);
    });
});
