'use strict';
// JavaScript access facades → a native access handle.
//
// A plain localFs(root) (tagged by lib/access/local-fs.js, none of its methods replaced or wrapped)
// uses the native local facade directly. Anything else is bridged: native worker threads post
// (id, method, args, buffers) here, the facade method runs on this thread and
// the normalised answer goes back through accessReply(id, err, value, buffers).
const native = require('./native');
const { AsyncLocalStorage } = require('async_hooks');

// The facade call being served: { access, done }. The async context outlives the call (timers, sockets
// created inside it), so a token marks when the call itself is over.
const serving = new AsyncLocalStorage();

// Closing a workspace waits for its calls in flight; a call is in flight while its facade method runs,
// so awaiting close (removeWorkspace, reset) from inside that facade's own method would wait forever.
function refuseCloseFromFacade(access, what) {
    const s = serving.getStore();
    if (access && s && s.access === access && !s.done) {
        const e = new Error(`${what} from inside the workspace's own access facade would wait for itself forever — call it after the facade method returns`);
        e.code = 'OKCODE_CLOSE_IN_CALLBACK';
        throw e;
    }
}

const TAG = Symbol.for('okcode.native.localFs');
const METHODS = ['list', 'stat', 'read', 'commit', 'lock', 'remove', 'exec', 'filesContaining', 'statTree', 'listDirs'];
const { SHIPPED } = require('../access/_facade');
const cache = new WeakMap();
let lockSeq = 0;
const locks = new Map();

async function run(access, method, a, bufs) {
    switch (method) {
        case 'list': {
            const rows = await access.list({ skip: a.skip, under: a.under ?? null, limit: a.limit || 0 });
            const list = Array.isArray(rows) ? rows : [...(rows || [])];
            return {
                value: {
                    rows: list.map((r) => ({ path: r.path, size: r.size ?? 0, mtime: r.mtime ?? 0 })),
                    truncated: !!(rows && rows.truncated),
                },
            };
        }
        case 'stat': {
            const m = await access.stat(a.paths, { hash: !!a.hash });
            const out = [];
            for (const [p, r] of m || []) out.push([p, r ? { size: r.size, mtime: r.mtime, hash: r.hash ?? null } : null]);
            return { value: out };
        }
        case 'read': {
            const m = await access.read(a.paths);
            const paths = [];
            const bufsOut = [];
            for (const [p, b] of m || []) {
                if (!b) continue;
                paths.push(p);
                bufsOut.push(Buffer.isBuffer(b) ? b : Buffer.from(b));
            }
            return { value: { paths }, bufs: bufsOut };
        }
        case 'commit': {
            const r = await access.commit(a.path, bufs[0], { expectedHash: a.expectedHash ?? null, create: !!a.create });
            return { value: r || {} };
        }
        case 'lock': {
            const r = await access.lock(a.path, a.id);
            if (r && r.ok) {
                const lockId = ++lockSeq;
                locks.set(lockId, r.release);
                return { value: { ok: true, lockId } };
            }
            return { value: { ok: false, reason: (r && r.reason) || 'locked' } };
        }
        case 'release': {
            const rel = locks.get(a.lockId);
            locks.delete(a.lockId);
            if (rel) await rel();
            return { value: null };
        }
        case 'remove':
            await access.remove(a.paths);
            return { value: null };
        case 'checkPath':
            return { value: access.checkPath(a.path) };
        case 'exec':
            return { value: await access.exec(a.command) };
        case 'filesContaining': {
            const s = await access.filesContaining(a.paths, a.text, { ignoreCase: !!a.ignoreCase });
            return { value: s ? [...s] : null };
        }
        case 'statTree': {
            const r = await access.statTree(a.paths, a.dirs);
            if (!r) return { value: null };
            if (!(r.files instanceof Map) || !(r.dirs instanceof Map)) throw new Error('statTree must answer { files: Map, dirs: Map } or null');
            const files = a.paths.map((p) => {
                const s = r.files.get(p);
                if (!s) throw new Error(`statTree: no row for ${p}`);
                return s.missing ? null : { size: s.size, mtime: s.mtime };
            });
            return { value: { files, dirs: a.dirs.map((d) => r.dirs.get(d) ?? null) } };
        }
        case 'listDirs': {
            const r = await access.listDirs(a.dirs, { recursive: !!a.recursive, skip: a.skip });
            return { value: r ? { files: r.files, dirs: r.dirs, now: r.now ?? null } : null };
        }
        default:
            throw new Error(`unknown facade method ${method}`);
    }
}

function bridgeAccess(access) {
    if (!access) return null;
    const hit = cache.get(access);
    if (hit) return hit;
    let handle;
    const tag = access[TAG];
    if (tag && Object.keys(tag.fns).every((m) => access[m] === tag.fns[m])) {
        handle = native.accessLocalFs(tag.root);
    } else {
        const caps = {};
        for (const m of METHODS) caps[m] = typeof access[m] === 'function';
        // A shipped statTree/listDirs speak for the shipped list and stat: a wrapper that replaced one of
        // these and merely inherited the others goes without.
        for (const m of ['statTree', 'listDirs']) {
            const own = caps[m] && access[m][SHIPPED];
            if (own && (own.stat !== access.stat || own.list !== access.list)) caps[m] = false;
        }
        const call = (id, method, a, bufs) => {
            const token = { access, done: false };
            serving
                .run(token, () => run(access, method, a || {}, bufs || []))
                .finally(() => (token.done = true))
                .then(
                    (r) => id && native.accessReply(id, null, r.value ?? null, r.bufs ?? null),
                    (e) => id && native.accessReply(id, String((e && e.message) || e), null, null),
                );
        };
        handle = native.accessJs(
            { kind: access.kind || 'fn', root: typeof access.root === 'string' ? access.root : null, dialect: access.dialect || null, checkPath: typeof access.checkPath === 'function', caps },
            call,
        );
    }
    cache.set(access, handle);
    return handle;
}

module.exports = { bridgeAccess, TAG, refuseCloseFromFacade };
