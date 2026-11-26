'use strict';
// The type graph (workspace/calls_types.rs): subtypes / supertypes over a real store — `extends` rows
// in the caller index, resolved like calls (this file's types, else an import followed to its
// definition), per language; a method query lists each subtype's override; the code_callers tool
// answers both directions; an edit re-resolves.

const { describe, it, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const OKDB = require('@kedem/okdb');
const { openWorkspace } = require('../lib/workspace');
const { openStore } = require('../lib/store');
const { localFs } = require('../lib/access');
const { createTools } = require('../lib/tools');
const { tmpRoot } = require('./fixtures/code-fixture');

const FILES = {
    'lib/base.ts': 'export class Base {\n  save() { return 1; }\n}\nexport interface Thing {}\n',
    'lib/index.ts': "export { Base } from './base';\n",
    'app/sub.ts':
        "import { Base } from '../lib/index';\nimport { Thing } from '../lib/base';\n" +
        'export class Sub extends Base implements Thing {\n  save() { return 2; }\n}\n' +
        'export class Leaf extends Sub {}\n' +
        'export interface More extends Thing {}\n' +
        'export class Oops extends Error {}\n',
    // not exported: the JS extractor lists an exported class's methods only for a plain declaration
    'app/plain.js': "import { Base } from '../lib/base';\nclass J extends Base {\n  save() { return 3; }\n}\nmodule.exports = { J };\n",
    'py/base.py': 'class Model:\n    def save(self):\n        pass\n',
    'py/user.py': 'from py.base import Model\n\nclass Mixin:\n    pass\n\nclass User(Model, Mixin):\n    def save(self):\n        pass\n',
    'java/Shape.java': 'interface Shape {}\nabstract class Base2 implements Shape {}\nclass Circle extends Base2 {}\n',
    'cs/Animal.cs': 'interface IAnimal {}\nclass Dog : IAnimal {}\n',
    'php/a.php': '<?php\ninterface Repo {}\nclass SqlRepo implements Repo {}\n',
};

describe('type graph', () => {
    const cleanups = [];
    after(async () => {
        for (const c of cleanups) await c().catch(() => {});
    });
    async function setup() {
        const { base, root } = tmpRoot('types');
        for (const [rel, text] of Object.entries(FILES)) {
            fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
            fs.writeFileSync(path.join(root, rel), text);
        }
        const access = localFs(root);
        const db = new OKDB(path.join(base, 'okdb'), { auth: { open: true } });
        await db.open();
        const st = await openStore({ db, id: 'types', access });
        const ws = await openWorkspace({ id: 'types', access, store: st });
        await ws.refresh();
        cleanups.push(async () => {
            await ws.close();
            await db.close();
            fs.rmSync(base, { recursive: true, force: true });
        });
        return { ws, root };
    }
    const types = (r, k = 'subtypes') => r[k].map((t) => t.type).sort();

    it('subtypes through imports (one re-export hop), JS and TS alike; depth walks further', async () => {
        const { ws } = await setup();
        assert.deepEqual(types(await ws.subtypes('Base')), ['app/plain.js#J', 'app/sub.ts#Sub']);
        assert.deepEqual(types(await ws.subtypes('Thing')), ['app/sub.ts#More', 'app/sub.ts#Sub'], 'implements and interface extends');
        const deep = await ws.subtypes('Base', { depth: 2 });
        assert.deepEqual(types(deep), ['app/plain.js#J', 'app/sub.ts#Leaf', 'app/sub.ts#Sub']);
        assert.equal(deep.direct, 2);
        const capped = await ws.subtypes('Base', { depth: 2, limit: 1 });
        assert.equal(capped.capped, true);
        assert.equal(capped.atLeast, 1);
    });

    it('supertypes, with bases defined nowhere listed apart', async () => {
        const { ws } = await setup();
        assert.deepEqual(types(await ws.supertypes('Sub'), 'supertypes'), ['lib/base.ts#Base', 'lib/base.ts#Thing']);
        assert.deepEqual(types(await ws.supertypes('Leaf', { depth: 3 }), 'supertypes'), ['app/sub.ts#Sub', 'lib/base.ts#Base', 'lib/base.ts#Thing']);
        const oops = await ws.supertypes('Oops');
        assert.equal(oops.total, 0);
        assert.deepEqual(oops.unresolved.map((u) => u.name), ['Error']);
    });

    it('per language: Python bases, Java extends/implements, C# base lists, PHP implements', async () => {
        const { ws } = await setup();
        assert.deepEqual(types(await ws.subtypes('Model')), ['py/user.py#User']);
        assert.deepEqual(types(await ws.supertypes('User'), 'supertypes'), ['py/base.py#Model', 'py/user.py#Mixin']);
        assert.deepEqual(types(await ws.subtypes('Shape', { depth: 2 })), ['java/Shape.java#Base2', 'java/Shape.java#Circle']);
        assert.deepEqual(types(await ws.subtypes('IAnimal')), ['cs/Animal.cs#Dog']);
        assert.deepEqual(types(await ws.subtypes('Repo')), ['php/a.php#SqlRepo']);
    });

    it('a method query walks its class and names each override; callers lists them too', async () => {
        const { ws } = await setup();
        const r = await ws.subtypes('Base.save', { depth: 2 });
        assert.equal(r.member, 'save');
        assert.deepEqual(r.overrides.sort(), ['app/plain.js#J.save', 'app/sub.ts#Sub.save']);
        assert.equal(r.subtypes.find((t) => t.type === 'app/sub.ts#Leaf').overrides, null, 'Leaf inherits');
        assert.deepEqual((await ws.subtypes('Model.save')).overrides, ['py/user.py#User.save']);
        const c = await ws.callers('Base.save');
        assert.deepEqual(c.overrides.sort(), ['app/plain.js#J.save', 'app/sub.ts#Sub.save']);
        assert.equal((await ws.callers('Base')).overrides, undefined, 'a class has no overrides');
    });

    it('extends rows never count as callers', async () => {
        const { ws } = await setup();
        assert.equal((await ws.callers('Base')).total, 0);
    });

    it('code_callers answers subtypes and supertypes', async () => {
        const { ws, root } = await setup();
        const tools = createTools({ workspace: async () => ws, workspaces: () => [{ id: 'types', root }] });
        const sub = await tools.render('code_callers', {  symbol: 'Base.save', direction: 'subtypes', depth: 2 });
        assert.match(sub, /3 subtype\(s\) of lib\/base\.ts#Base within depth 2/);
        assert.match(sub, /app\/sub\.ts#Sub {2}app\/sub\.ts:3 {2}overrides app\/sub\.ts#Sub\.save/);
        const sup = await tools.render('code_callers', {  symbol: 'Oops', direction: 'supertypes' });
        assert.match(sup, /0 supertype\(s\)/);
        assert.match(sup, /Error {2}app\/sub\.ts:8/);
    });

    it('an edit re-resolves the subtype and the files that extended a moved type', async () => {
        const { ws, root } = await setup();
        fs.writeFileSync(path.join(root, 'app/plain.js'), "import { Base } from '../lib/base';\nclass J {}\n");
        await ws.sync();
        assert.deepEqual(types(await ws.subtypes('Base')), ['app/sub.ts#Sub']);
        fs.writeFileSync(path.join(root, 'lib/base.ts'), 'export class Base2 {}\nexport interface Thing {}\n');
        await ws.sync();
        assert.equal((await ws.subtypes('Base')).ok, false, 'Base is gone');
        assert.deepEqual(types(await ws.supertypes('Sub'), 'supertypes'), ['lib/base.ts#Thing']);
    });
});
