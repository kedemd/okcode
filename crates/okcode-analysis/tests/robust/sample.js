// Sample source for tests/robustness.rs: JavaScript (read by the JS parser, and by the TSX walk as its fallback).
// Multibyte characters for cuts inside a character: Größe, naïve, 日本語, 😀.
'use strict';
const fs = require('fs');
const { join, resolve: res } = require('path');
import def, { named as n } from './mod.js';
export * from './all.js';

/** Registry */
class Registry extends Base {
  #items = new Map();
  constructor(name = 'naïve') {
    super(name);
    this.name = name;
  }
  add(key, value) {
    const item = new Item(key);
    this.#items.set(key, item);
    helper(key).trim();
    return item;
  }
  static of(...xs) {
    return new Registry(xs.join('—'));
  }
  get size() {
    return this.#items.size;
  }
}

function helper(s) {
  return `${s}😀`;
}

const arrow = (x) => x * 2;
module.exports = { Registry, helper, arrow };
exports.extra = function extra() {};
const panel = () => <div className="p">{helper('x')}</div>;
const re = /a[b-c]+\/d/g;
for (const [k, v] of Object.entries({ a: 1 })) console.log(k, v);
