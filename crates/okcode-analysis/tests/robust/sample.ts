/**
 * Sample source for tests/robustness.rs: every construct the TypeScript walk reads.
 * Multibyte characters for cuts inside a character: Größe, naïve, 日本語, 😀.
 */
import fs from 'fs';
import * as path from 'node:path';
import { join, resolve as res, type Stats } from 'path';
import Default, { named } from './local';
import './side-effect';
export { a, b as c } from './reexport';
export * from './all';
const req = require('lodash');
const { pick, omit: drop } = require('./util');
require('./register');
var old = require("old");

export const LIMIT = 10;
let counter = 0;
export default LIMIT;

// a comment
// directly before
/** the doc of Item */
export abstract class Base<T> implements Lookup<T>, Countable {
  protected items: Map<string, T> = new Map();
  abstract find(name: string): T | undefined;
  abstract get size(): number;
}

export interface Lookup<T> extends Countable, Other<T> {
  find(name: string): T | undefined;
  readonly count: number;
}

interface Countable {
  count: number;
}

type Pair<A, B> = [A, B];
enum Suit { Hearts = '♥', Spades = '♠' }
declare module 'ambient' {
  export function f(): void;
}
namespace Inner {
  export const x = 1;
}

/** Item */
export class Item extends Base<string> implements Lookup<string> {
  constructor(private readonly name: string = 'naïve') {
    super();
    this.init();
  }
  find(name: string): string | undefined {
    const m = new Map<string, number>();
    const o = new Item('x');
    let p: Pair<string, number> = ['a', 1];
    o.find(name);
    this.items.get(name);
    return helper(name)?.trim();
  }
  get size(): number {
    return this.items.size;
  }
  static create(): Item {
    return new Item();
  }
  private init = () => {
    counter += 1;
  };
}

function helper(s: string): string {
  return s + '😀';
}

export function* gen(): Generator<number> {
  yield 1;
}

const arrow = (x: number): number => x * 2;
const fexpr = function named(x: number) { return x; };
module.exports.handler = function () {};
exports.other = () => {};
obj.method = async function () {};
const table = {
  key: () => 1,
  other: function () { return 2; },
};
x = new Item();
y = helper('a');

export const total = [1, 2, 3].map(arrow).reduce((a, b) => a + b, 0);
label: for (const k of Object.keys(table)) {
  if (k === `templ${k}ate`) continue label;
}
