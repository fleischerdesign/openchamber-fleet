import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import {
  RACY_MARGIN_MS,
  createFileScanCacheStore,
  decodeScanCache,
  encodeScanCache,
  identityOf,
  sameIdentity,
  scanCacheFileName,
  storable,
} from '../../dist/protocol/scan-cache.js';

const NOW = 1796285474000;
const ROOT = { realpath: Buffer.from('/work/tree'), dev: 2050, ino: 123456 };
const DIGEST = `sha256:${'a'.repeat(64)}`;
const roots = [];
after(() => {
  for (const root of roots) fs.rmSync(root, { recursive: true, force: true });
});

function temp(prefix) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  roots.push(directory);
  return directory;
}

function stats(overrides = {}) {
  return {
    isFile: () => true,
    dev: 2050,
    ino: 5833948,
    mode: 0o100644,
    size: 1234,
    mtimeMs: NOW - 10_000,
    ctimeMs: NOW - 10_000,
    ...overrides,
  };
}

function entry(overrides = {}) {
  return {
    dev: 2050,
    ino: 5833948,
    mode: 0o100644,
    size: 1234,
    mtimeMs: 1796285474542.4436,
    ctimeMs: 1796285474542.4436,
    digest: DIGEST,
    ...overrides,
  };
}

function fileMap(entries) {
  return new Map(entries.map(([entryPath, value]) => [entryPath, value]));
}

function validTuple() {
  return ['a.txt', 2050, 5833948, 0o100644, 4, 1.5, 2.5, DIGEST];
}

function sha256(bytes) {
  return crypto.createHash('sha256').update(bytes).digest('hex');
}

/**
 * Build a file with a default-valid header. `mutateHeader` may change or delete fields; `payload`
 * may be a JS value or raw text (for values JSON cannot represent).
 */
function buildFile({ payloadValues, payloadText, mutateHeader } = {}) {
  const values = payloadValues ?? [validTuple()];
  const text = payloadText ?? JSON.stringify(values);
  const payload = Buffer.from(text, 'utf8');
  const header = {
    format: 'tug-scan-cache',
    version: 1,
    rootHex: ROOT.realpath.toString('hex'),
    rootDev: ROOT.dev,
    rootIno: ROOT.ino,
    writtenAtMs: NOW,
    racyMarginMs: RACY_MARGIN_MS,
    count: values.length,
    payloadBytes: payload.length,
    payloadSha256: sha256(payload),
  };
  if (mutateHeader) mutateHeader(header);
  return Buffer.concat([Buffer.from(`${JSON.stringify(header)}\n`, 'utf8'), payload]);
}

function assertDiscarded(bytes, label, nowMs = NOW) {
  const result = decodeScanCache(bytes, ROOT, nowMs);
  assert.notEqual(result.status, 'loaded', label);
  assert.equal(result.status, 'discarded', label);
  assert.ok(result.reason.length > 0, label);
}

function assertSameMap(actual, expected) {
  assert.equal(actual.size, expected.size);
  for (const [entryPath, value] of expected) {
    const got = actual.get(entryPath);
    assert.ok(got, `${entryPath} missing`);
    for (const field of ['dev', 'ino', 'mode', 'size', 'mtimeMs', 'ctimeMs', 'digest']) {
      assert.equal(got[field], value[field], `${entryPath}.${field}`);
    }
  }
}

describe('file identity', () => {
  test('identityOf accepts a regular file and refuses everything else', () => {
    assert.deepEqual(identityOf(stats()), {
      dev: 2050,
      ino: 5833948,
      mode: 0o100644,
      size: 1234,
      mtimeMs: NOW - 10_000,
      ctimeMs: NOW - 10_000,
    });
    for (const overrides of [
      { isFile: () => false },
      { ino: Number.MAX_SAFE_INTEGER + 1 },
      { dev: Number.MAX_SAFE_INTEGER + 1 },
      { size: Number.MAX_SAFE_INTEGER + 1 },
      { size: 1.5 },
      { mode: 1.5 },
      { ctimeMs: 0 },
      { ctimeMs: -1 },
      { mtimeMs: Number.NaN },
      { mtimeMs: Number.POSITIVE_INFINITY },
      { ctimeMs: Number.NaN },
      { ctimeMs: '5' },
    ]) {
      assert.equal(identityOf(stats(overrides)), null, JSON.stringify(overrides));
    }
  });

  test('sameIdentity requires all six fields', () => {
    const base = entry();
    assert.equal(sameIdentity(base, { ...base }), true);
    for (const field of ['dev', 'ino', 'mode', 'size']) {
      assert.equal(sameIdentity(base, { ...base, [field]: base[field] + 1 }), false, field);
    }
    for (const field of ['mtimeMs', 'ctimeMs']) {
      assert.equal(sameIdentity(base, { ...base, [field]: base[field] + 0.5 }), false, field);
    }
  });
});

describe('racy margin', () => {
  test('storable is strict on both timestamps', () => {
    const old = { dev: 1, ino: 2, mode: 0o100644, size: 1, mtimeMs: 90_000, ctimeMs: 90_000 };
    assert.equal(RACY_MARGIN_MS, 3000);
    assert.equal(storable(old, 100_000), true);
    assert.equal(storable({ ...old, ctimeMs: 96_999.999, mtimeMs: 96_999.999 }, 100_000), true);
    assert.equal(storable({ ...old, ctimeMs: 97_000 }, 100_000), false);
    assert.equal(storable({ ...old, mtimeMs: 97_000 }, 100_000), false);
    assert.equal(storable({ ...old, mtimeMs: 100_001 }, 100_000), false);
    assert.equal(storable(null, 100_000), false);
  });
});

describe('encoding and decoding', () => {
  test('round-trips zero, one and twenty thousand entries with identical doubles', () => {
    for (const files of [
      new Map(),
      fileMap([['a.txt', entry()]]),
      new Map(Array.from({ length: 20_000 }, (_, index) => [
        `f/${String(index).padStart(6, '0')}.txt`,
        entry({ ino: 6000000 + index, size: index, mtimeMs: NOW - 10_000 + index / 1000, ctimeMs: NOW - 9_000 + index / 1000 }),
      ])),
    ]) {
      const bytes = encodeScanCache(ROOT, NOW, files);
      const result = decodeScanCache(bytes, ROOT, NOW);
      assert.equal(result.status, 'loaded');
      assert.equal(result.writtenAtMs, NOW);
      assertSameMap(result.files, files);
    }
  });

  test('orders the payload strictly by UTF-8 path bytes', () => {
    const paths = ['z', 'a/b', 'a.txt', 'a', 'ä', 'é', 'Z'];
    const bytes = encodeScanCache(ROOT, NOW, fileMap(paths.map((name) => [name, entry()])));
    const newline = bytes.indexOf(0x0a);
    const payload = JSON.parse(bytes.subarray(newline + 1).toString('utf8'));
    const got = payload.map((tuple) => tuple[0]);
    const expected = [...paths].sort((left, right) =>
      Buffer.compare(Buffer.from(left, 'utf8'), Buffer.from(right, 'utf8')));
    assert.deepEqual(got, expected);
    assert.ok(Buffer.compare(Buffer.from('ä', 'utf8'), Buffer.from('z', 'utf8')) > 0);
  });

  test('scanCacheFileName is deterministic and keyed by real path bytes', () => {
    const first = scanCacheFileName(ROOT);
    assert.equal(first, scanCacheFileName(ROOT));
    assert.match(first, /^[0-9a-f]{32}\.cache$/);
    assert.notEqual(first, scanCacheFileName({ ...ROOT, realpath: Buffer.from('/work/other') }));
    // Both decode to the same lossy string; the bytes still separate them.
    const lossyA = Buffer.from([0x2f, 0x66, 0x80]);
    const lossyB = Buffer.from([0x2f, 0x66, 0x81]);
    assert.equal(lossyA.toString('utf8'), lossyB.toString('utf8'));
    assert.notEqual(
      scanCacheFileName({ ...ROOT, realpath: lossyA }),
      scanCacheFileName({ ...ROOT, realpath: lossyB }),
    );
  });

  test('writtenAtMs now + 1000 is loaded, now + 1001 is discarded', () => {
    const atBoundary = buildFile({ mutateHeader: (header) => { header.writtenAtMs = NOW + 1000; } });
    assert.equal(decodeScanCache(atBoundary, ROOT, NOW).status, 'loaded');
    const future = buildFile({ mutateHeader: (header) => { header.writtenAtMs = NOW + 1001; } });
    assertDiscarded(future, 'future file');
  });
});

describe('whole-file rejection', () => {
  const cases = [];
  const add = (name, bytes, nowMs = NOW) => cases.push({ name, bytes, nowMs });

  add('bad header JSON', Buffer.from('{oops\n[]'));
  add('missing header field', buildFile({ mutateHeader: (header) => { delete header.racyMarginMs; } }));
  add('extra header field', buildFile({ mutateHeader: (header) => { header.extra = 1; } }));
  add('wrong format', buildFile({ mutateHeader: (header) => { header.format = 'other'; } }));
  add('version 2', buildFile({ mutateHeader: (header) => { header.version = 2; } }));
  add('rootHex differs', buildFile({ mutateHeader: (header) => { header.rootHex = Buffer.from('/other').toString('hex'); } }));
  add('rootDev differs', buildFile({ mutateHeader: (header) => { header.rootDev += 1; } }));
  add('rootIno differs', buildFile({ mutateHeader: (header) => { header.rootIno += 1; } }));
  add('payloadBytes off by one', buildFile({ mutateHeader: (header) => { header.payloadBytes += 1; } }));
  add('checksum mismatch', buildFile({ mutateHeader: (header) => {
    header.payloadSha256 = `${header.payloadSha256[0] === '0' ? '1' : '0'}${header.payloadSha256.slice(1)}`;
  } }));
  add('count mismatch', buildFile({ mutateHeader: (header) => { header.count += 1; } }));
  add('payload not an array', buildFile({ payloadText: '{"a":1}' }));
  add('tuple arity 7', buildFile({ payloadValues: [validTuple().slice(0, 7)] }));
  add('tuple arity 9', buildFile({ payloadValues: [[...validTuple(), 1]] }));
  add('string where number expected', buildFile({ payloadValues: [[...validTuple()].map((value, index) => index === 1 ? '2050' : value)] }));
  add('unsafe integer', buildFile({ payloadValues: [[...validTuple()].map((value, index) => index === 1 ? Number.MAX_SAFE_INTEGER + 1 : value)] }));
  add('NaN payload', buildFile({ payloadText: `[["a.txt",2050,1,33188,4,NaN,1,"${DIGEST}"]]` }));
  add('Infinity payload', buildFile({ payloadText: `[["a.txt",2050,1,33188,4,Infinity,1,"${DIGEST}"]]` }));
  add('uppercase digest', buildFile({ payloadValues: [[...validTuple()].map((value, index) => index === 7 ? `sha256:${'A'.repeat(64)}` : value)] }));
  add('short digest', buildFile({ payloadValues: [[...validTuple()].map((value, index) => index === 7 ? `sha256:${'a'.repeat(63)}` : value)] }));
  add('digest without prefix', buildFile({ payloadValues: [[...validTuple()].map((value, index) => index === 7 ? 'a'.repeat(64) : value)] }));
  add('empty path', buildFile({ payloadValues: [[...validTuple()].map((value, index) => index === 0 ? '' : value)] }));
  add('absolute path', buildFile({ payloadValues: [[...validTuple()].map((value, index) => index === 0 ? '/abs' : value)] }));
  add('double slash', buildFile({ payloadValues: [[...validTuple()].map((value, index) => index === 0 ? 'a//b' : value)] }));
  add('dot segment', buildFile({ payloadValues: [[...validTuple()].map((value, index) => index === 0 ? './a' : value)] }));
  add('parent segment', buildFile({ payloadValues: [[...validTuple()].map((value, index) => index === 0 ? 'a/..' : value)] }));
  add('NUL in path', buildFile({ payloadValues: [[...validTuple()].map((value, index) => index === 0 ? 'a\0b' : value)] }));
  add('duplicate path', buildFile({ payloadValues: [validTuple(), validTuple()] }));
  add('descending order', buildFile({
    payloadValues: [
      [...validTuple()].map((value, index) => index === 0 ? 'b.txt' : value),
      [...validTuple()].map((value, index) => index === 0 ? 'a.txt' : value),
    ],
  }));
  add('future writtenAtMs', buildFile({ mutateHeader: (header) => { header.writtenAtMs = NOW + 1001; } }));

  test('every malformed file is discarded whole', () => {
    for (const { name, bytes, nowMs } of cases) assertDiscarded(bytes, name, nowMs);
  });

  test('a truncation at every sampled offset is discarded', () => {
    const bytes = encodeScanCache(ROOT, NOW, fileMap([
      ['a.txt', entry()],
      ['b/c.txt', entry({ ino: 6000001, size: 9 })],
      ['__proto__', entry({ ino: 6000002, size: 2 })],
    ]));
    const newline = bytes.indexOf(0x0a);
    const offsets = new Set();
    for (let offset = 0; offset < Math.min(64, bytes.length); offset += 1) offsets.add(offset);
    for (let offset = 0; offset < bytes.length; offset += Math.max(1, Math.floor(bytes.length / 64))) {
      offsets.add(offset);
    }
    for (const offset of [newline - 1, newline, newline + 1, bytes.length - 2, bytes.length - 1]) {
      if (offset >= 0) offsets.add(offset);
    }
    assert.ok(offsets.size >= 64, `only ${offsets.size} offsets`);
    for (const offset of offsets) {
      assertDiscarded(bytes.subarray(0, offset), `truncated at ${offset}`);
    }
  });

  test('256 single-bit flips never load a different entry set', () => {
    const files = fileMap([
      ['a.txt', entry()],
      ['b/c.txt', entry({ ino: 6000001, size: 9 })],
      ['__proto__', entry({ ino: 6000002, size: 2 })],
    ]);
    const bytes = encodeScanCache(ROOT, NOW, files);
    const original = decodeScanCache(bytes, ROOT, NOW);
    assert.equal(original.status, 'loaded');
    let state = 0x9e3779b9n;
    const next = () => {
      state ^= (state << 13n) & 0xffffffffn;
      state ^= state >> 17n;
      state ^= (state << 5n) & 0xffffffffn;
      return state;
    };
    for (let index = 0; index < 256; index += 1) {
      const bit = Number(next() % BigInt(bytes.length * 8));
      const flipped = Buffer.from(bytes);
      flipped[Math.floor(bit / 8)] ^= 1 << (bit % 8);
      const result = decodeScanCache(flipped, ROOT, NOW);
      if (result.status === 'loaded') {
        assertSameMap(result.files, original.files);
      } else {
        assert.equal(result.status, 'discarded');
      }
    }
  });
});

describe('prototype safety', () => {
  test('__proto__, constructor and toString are ordinary keys', () => {
    const files = fileMap([
      ['__proto__', entry()],
      ['constructor', entry({ ino: 6000001 })],
      ['toString', entry({ ino: 6000002 })],
    ]);
    const result = decodeScanCache(encodeScanCache(ROOT, NOW, files), ROOT, NOW);
    assert.equal(result.status, 'loaded');
    assert.equal(result.files instanceof Map, true);
    assert.equal(result.files.size, 3);
    assert.equal(result.files.get('__proto__').ino, 5833948);
    assert.equal(result.files.get('constructor').ino, 6000001);
    assert.equal(result.files.get('toString').ino, 6000002);
    assert.equal(Object.prototype.polluted, undefined);
  });
});

describe('file store', () => {
  function scanRoot() {
    return { realpath: Buffer.from(temp('tug-scan-root-')), dev: 2050, ino: 42 };
  }

  test('absent, written, loaded and unchanged', async () => {
    const directory = path.join(temp('tug-scan-store-'), 'v1');
    const store = createFileScanCacheStore(directory);
    const root = scanRoot();
    assert.deepEqual(await store.load(root, NOW), { status: 'absent' });
    assert.equal(fs.statSync(directory).mode & 0o777, 0o700);

    const files = fileMap([['a.txt', entry()], ['b/c.txt', entry({ ino: 6000001 })]]);
    assert.equal(await store.save(root, NOW, files), 'written');
    const target = path.join(directory, scanCacheFileName(root));
    assert.equal(fs.statSync(target).mode & 0o777, 0o600);
    const before = fs.statSync(target);

    const loaded = await store.load(root, NOW);
    assert.equal(loaded.status, 'loaded');
    assertSameMap(loaded.files, files);
    assert.equal(await store.save(root, NOW, files), 'unchanged');
    const after = fs.statSync(target);
    assert.equal(after.ino, before.ino);
    assert.equal(after.mtimeMs, before.mtimeMs);
  });

  test('a symlinked file and a group-writable file are discarded', async () => {
    const directory = path.join(temp('tug-scan-store-'), 'v1');
    const store = createFileScanCacheStore(directory);
    const root = scanRoot();
    await store.save(root, NOW, fileMap([['a.txt', entry()]]));
    const target = path.join(directory, scanCacheFileName(root));
    const outside = path.join(temp('tug-scan-outside-'), 'cache');
    fs.writeFileSync(outside, '{}');
    fs.rmSync(target);
    fs.symlinkSync(outside, target);
    const linked = await store.load(root, NOW);
    assert.equal(linked.status, 'discarded');
    assert.equal(linked.reason, 'symlink');

    fs.rmSync(target);
    await store.save(root, NOW, fileMap([['a.txt', entry()]]));
    fs.chmodSync(target, 0o644);
    const writable = await store.load(root, NOW);
    assert.equal(writable.status, 'discarded');
    assert.equal(writable.reason, 'permissions');
  });

  test('a symlinked directory is unavailable and is never written through', async () => {
    const base = temp('tug-scan-store-');
    const real = path.join(base, 'real');
    fs.mkdirSync(real);
    const linked = path.join(base, 'v1');
    fs.symlinkSync(real, linked);
    const store = createFileScanCacheStore(linked);
    const root = scanRoot();
    const loaded = await store.load(root, NOW);
    assert.equal(loaded.status, 'unavailable');
    const saved = await store.save(root, NOW, fileMap([['a.txt', entry()]]));
    assert.match(saved, /^failed:/);
    assert.deepEqual(fs.readdirSync(real), []);
  });

  test('an oversized file is discarded before it is read', async () => {
    const directory = path.join(temp('tug-scan-store-'), 'v1');
    const store = createFileScanCacheStore(directory);
    const root = scanRoot();
    fs.mkdirSync(directory, { recursive: true });
    const target = path.join(directory, scanCacheFileName(root));
    const handle = fs.openSync(target, 'w', 0o600);
    fs.ftruncateSync(handle, 256 * 1024 * 1024 + 1);
    fs.closeSync(handle);
    const loaded = await store.load(root, NOW);
    assert.equal(loaded.status, 'discarded');
    assert.equal(loaded.reason, 'too-large');
  });

  test('save GC removes stale temps and old caches and caps the file count', async () => {
    const directory = path.join(temp('tug-scan-store-'), 'v1');
    const store = createFileScanCacheStore(directory);
    const root = scanRoot();
    await store.save(root, NOW, fileMap([['a.txt', entry()]]));
    const staleTemp = path.join(directory, '.stale.cache.tmp-1-aa');
    const freshTemp = path.join(directory, '.fresh.cache.tmp-2-bb');
    fs.writeFileSync(staleTemp, 'x');
    fs.writeFileSync(freshTemp, 'x');
    const old = new Date(Date.now() - 2 * 60 * 60 * 1000);
    fs.utimesSync(staleTemp, old, old);

    const expired = path.join(directory, `${'0'.repeat(32)}.cache`);
    fs.writeFileSync(expired, 'x');
    const ancient = new Date(Date.now() - 31 * 24 * 60 * 60 * 1000);
    fs.utimesSync(expired, ancient, ancient);

    for (let index = 1; index <= 257; index += 1) {
      const file = path.join(directory, `${index.toString(16).padStart(32, '0')}.cache`);
      fs.writeFileSync(file, 'x');
      const at = new Date(Date.now() - (300 - index) * 1000);
      fs.utimesSync(file, at, at);
    }

    assert.equal(await store.save(root, NOW, fileMap([['b.txt', entry({ ino: 6000001 })]])), 'written');
    assert.equal(fs.existsSync(staleTemp), false);
    assert.equal(fs.existsSync(freshTemp), true);
    assert.equal(fs.existsSync(expired), false);
    const caches = fs.readdirSync(directory).filter((name) => /^[0-9a-f]{32}\.cache$/.test(name));
    assert.equal(caches.length, 256);
    assert.equal(fs.existsSync(path.join(directory, `${(1).toString(16).padStart(32, '0')}.cache`)), false);
  });
});
