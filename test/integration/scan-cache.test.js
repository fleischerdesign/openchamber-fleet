/**
 * Commit 2: the scan cache wired into scanWorkspace.
 *
 * Every cached scan is compared with the same tree's uncached three-argument scan on entries,
 * blobs, digest, source report and specialModeCount. The cache may only change how a digest is
 * obtained, never the manifest.
 */
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import fsp from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { compileExcludes } from '../../dist/config.js';
import { connectProcess } from '../../dist/protocol/operations.js';
import { compileMatcherAst } from '../../dist/protocol/matcher.js';
import { runWorkspace } from '../../dist/run.js';
import {
  RACY_MARGIN_MS,
  createFileScanCacheStore,
  decodeScanCache,
  encodeScanCache,
  scanCacheFileName,
} from '../../dist/protocol/scan-cache.js';
import {
  emptyScanStats,
  mergeScanStats,
  scanWorkspace,
} from '../../dist/protocol/workspace.js';
import { formatScanStats } from '../../dist/timing.js';

const base = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-scan-cache-it-'));
after(() => fs.rmSync(base, { recursive: true, force: true }));

const agentBinary = path.resolve(process.env.TUG_AGENT_BIN ?? 'agent/target/debug/tug-agent');
const agentAvailable = fs.existsSync(agentBinary);
const bun = process.env.TUG_BUN_BIN ?? 'bun';
let bunVersion = null;
try {
  bunVersion = execFileSync(bun, ['--version'], { encoding: 'utf8' }).trim();
} catch {
  // The concurrency test is skipped when Bun is absent, like the runtime-conformance suite.
}
const concurrencyHelper = path.resolve('test/fixtures/scan-cache-concurrent.mjs');

const MATCHER = compileMatcherAst({ version: 1, patterns: [] });

function source(name, files) {
  const root = path.join(base, `src-${name}`);
  fs.mkdirSync(root, { recursive: true });
  for (const [relative, content] of Object.entries(files)) {
    const target = path.join(root, relative);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(target, content);
  }
  return root;
}

function cacheDirectory(name) {
  return path.join(base, `cache-${name}`, 'v1');
}

function newStore(name) {
  return createFileScanCacheStore(cacheDirectory(name));
}

function recorder() {
  const adds = [];
  return { adds, add(phase, ms) { adds.push([phase, ms]); } };
}

function sha(text) {
  return `sha256:${crypto.createHash('sha256').update(text).digest('hex')}`;
}

function rootOf(root) {
  const real = fs.realpathSync(root);
  const stats = fs.statSync(real);
  return { realpath: Buffer.from(real), dev: stats.dev, ino: stats.ino };
}

function cachePath(root, name) {
  return path.join(cacheDirectory(name), scanCacheFileName(rootOf(root)));
}

function readCacheFile(root, name) {
  const bytes = fs.readFileSync(cachePath(root, name));
  const newline = bytes.indexOf(0x0a);
  return {
    bytes,
    header: JSON.parse(bytes.subarray(0, newline).toString('utf8')),
    payload: JSON.parse(bytes.subarray(newline + 1).toString('utf8')),
  };
}

function writeCacheFile(root, name, files, writtenAtMs) {
  const directory = cacheDirectory(name);
  fs.mkdirSync(directory, { recursive: true, mode: 0o700 });
  fs.chmodSync(directory, 0o700);
  const bytes = encodeScanCache(rootOf(root), writtenAtMs, files);
  fs.writeFileSync(cachePath(root, name), bytes, { mode: 0o600 });
}

async function scan(root, options) {
  return scanWorkspace(root, MATCHER, undefined, options);
}

async function uncached(root, matcher = MATCHER) {
  return scanWorkspace(root, matcher);
}

function assertSame(cached, plain, label = '') {
  assert.deepEqual(cached.entries, plain.entries, `${label}: entries`);
  assert.deepEqual(cached.blobs, plain.blobs, `${label}: blobs`);
  assert.equal(cached.digest, plain.digest, `${label}: digest`);
  assert.deepEqual(cached.source, plain.source, `${label}: source`);
  assert.equal(cached.specialModeCount, plain.specialModeCount, `${label}: specialModeCount`);
  assert.equal(cached.stats.scans, 1, `${label}: scans`);
}

const FAR_MS = Date.now() + 10 * 60_000;

describe('uncached behavior', () => {
  test('no options is the 0.16.3 path with cache off and one scan', async () => {
    const root = source('off', { 'a.txt': 'alpha', 'dir/b.txt': 'beta' });
    const sink = recorder();
    const scanned = await scanWorkspace(root, MATCHER, sink);
    assert.equal(scanned.stats.cache, 'off');
    assert.equal(scanned.stats.saved, 'off');
    assert.equal(scanned.stats.scans, 1);
    assert.equal(scanned.stats.hashed, scanned.stats.files);
    assert.equal(scanned.stats.hits, 0);
    assert.equal(scanned.stats.racy, 0);
    assert.equal(scanned.stats.unstable, 0);
    assert.equal(scanned.stats.loadMs, 0);
    assert.equal(scanned.stats.saveMs, 0);
    assert.equal(sink.adds.some(([phase]) => phase === 'scanCacheLoad'), false);
    assert.equal(sink.adds.some(([phase]) => phase === 'scanCacheSave'), false);
    assert.equal(sink.adds.filter(([phase]) => phase === 'scanHash').length, 2);

    // `verify` without a store cannot enable state and does not throw.
    const verifyOnly = await scanWorkspace(root, MATCHER, undefined, { verify: true });
    assert.equal(verifyOnly.stats.cache, 'off');
    assert.deepEqual(verifyOnly.entries, scanned.entries);
  });
});

describe('cold and warm', () => {
  test('a cold scan writes, a warm scan hits and leaves the file untouched', async () => {
    const root = source('warm', { 'a.txt': 'alpha', 'b.txt': 'beta', 'dir/c.txt': 'gamma' });
    const great = await uncached(root);
    const clock = () => FAR_MS;

    const coldSink = recorder();
    const cold = await scanWorkspace(root, MATCHER, coldSink, { cache: newStore('warm'), clock });
    assert.equal(cold.stats.cache, 'absent');
    assert.equal(cold.stats.saved, 'written');
    assert.equal(cold.stats.hits, 0);
    assert.equal(cold.stats.hashed, 3);
    assert.ok(cold.stats.bytesHashed > 0);
    assert.ok(cold.stats.saveMs >= 0);
    assertSame(cold, great, 'cold');
    assert.ok(coldSink.adds.some(([phase]) => phase === 'scanCacheLoad'));
    assert.ok(coldSink.adds.some(([phase]) => phase === 'scanCacheSave'));

    const file = cachePath(root, 'warm');
    assert.equal(fs.existsSync(file), true);
    assert.equal(fs.statSync(file).mode & 0o777, 0o600);
    const before = fs.statSync(file);

    const warmSink = recorder();
    const warm = await scanWorkspace(root, MATCHER, warmSink, {
      cache: newStore('warm'), clock,
    });
    assert.equal(warm.stats.cache, 'loaded');
    assert.equal(warm.stats.saved, 'unchanged');
    assert.equal(warm.stats.hits, 3);
    assert.equal(warm.stats.hashed, 0);
    assert.equal(warm.stats.bytesHashed, 0);
    assert.equal(warm.stats.saveMs, 0);
    assertSame(warm, great, 'warm');
    assert.equal(warmSink.adds.some(([phase]) => phase === 'scanHash'), false);
    assert.equal(warmSink.adds.some(([phase]) => phase === 'scanCacheSave'), false);
    const after = fs.statSync(file);
    assert.equal(after.ino, before.ino, 'unchanged does not rewrite the cache');
    assert.equal(after.mtimeMs, before.mtimeMs);
    assert.equal(readCacheFile(root, 'warm').header.count, 3);
  });
});

describe('mutation matrix', () => {
  test('every change misses, stays equal to uncached and is stored', { timeout: 120_000 }, async () => {
    const root = source('matrix', {
      'a.txt': 'aaaa',
      'b.txt': 'bbbb',
      'dir/c.txt': 'cccc',
      'dir/d.txt': 'dddd',
    });
    const clock = () => FAR_MS;
    const step = async (label, mutate, expected) => {
      await mutate();
      const plain = await uncached(root);
      const scanned = await scan(root, { cache: newStore('matrix'), clock });
      assertSame(scanned, plain, label);
      if (expected.hashed !== undefined) assert.equal(scanned.stats.hashed, expected.hashed, `${label}: hashed`);
      if (expected.hits !== undefined) assert.equal(scanned.stats.hits, expected.hits, `${label}: hits`);
      if (expected.saved !== undefined) assert.equal(scanned.stats.saved, expected.saved, `${label}: saved`);
    };

    await step('cold', async () => {}, { hashed: 4, hits: 0, saved: 'written' });

    await step('same-size content with restored mtime', async () => {
      const file = path.join(root, 'a.txt');
      const stats = fs.statSync(file);
      fs.writeFileSync(file, 'AAAA');
      fs.utimesSync(file, stats.atime, stats.mtime);
    }, { hashed: 1, hits: 3, saved: 'written' });

    await step('mtime only', async () => {
      const file = path.join(root, 'a.txt');
      const stats = fs.statSync(file);
      fs.utimesSync(file, stats.atime, new Date(stats.mtimeMs + 5000));
    }, { hashed: 1, hits: 3, saved: 'written' });

    await step('size change', async () => {
      fs.appendFileSync(path.join(root, 'b.txt'), '!');
    }, { hashed: 1, hits: 3, saved: 'written' });

    await step('chmod', async () => {
      fs.chmodSync(path.join(root, 'dir/c.txt'), 0o600);
    }, { hashed: 1, hits: 3, saved: 'written' });

    await step('delete', async () => {
      fs.rmSync(path.join(root, 'dir/d.txt'));
    }, { hashed: 0, hits: 3, saved: 'written' });

    await step('create', async () => {
      fs.writeFileSync(path.join(root, 'e.txt'), 'eeee');
    }, { hashed: 1, hits: 3, saved: 'written' });

    await step('hardlink written through the other name', async () => {
      const target = path.join(root, 'e.txt');
      fs.linkSync(target, path.join(root, 'e-link.txt'));
      const stats = fs.statSync(target);
      fs.writeFileSync(target, 'EEEE');
      fs.utimesSync(target, stats.atime, stats.mtime);
    }, { hashed: 2, hits: 3, saved: 'written' });

    await step('unlink the hardlink (ctime only)', async () => {
      fs.rmSync(path.join(root, 'e-link.txt'));
    }, { hashed: 1, hits: 3, saved: 'written' });

    await step('swap of two same-size files with restored mtimes', async () => {
      const a = path.join(root, 'a.txt');
      const b = path.join(root, 'b.txt');
      const aStats = fs.statSync(a);
      const bStats = fs.statSync(b);
      const temporary = path.join(root, 'swap.tmp');
      fs.renameSync(a, temporary);
      fs.renameSync(b, a);
      fs.renameSync(temporary, b);
      fs.utimesSync(a, aStats.atime, aStats.mtime);
      fs.utimesSync(b, bStats.atime, bStats.mtime);
    }, { hashed: 2, hits: 2, saved: 'written' });

    await step('file to symlink to file', async () => {
      const file = path.join(root, 'dir/c.txt');
      fs.rmSync(file);
      fs.symlinkSync('../a.txt', file);
    }, { hashed: 0, hits: 3, saved: 'written' });

    await step('symlink back to a file', async () => {
      const file = path.join(root, 'dir/c.txt');
      fs.rmSync(file);
      fs.writeFileSync(file, 'cccc');
    }, { hashed: 1, hits: 3, saved: 'written' });

    await step('file to directory to file', async () => {
      const file = path.join(root, 'a.txt');
      fs.rmSync(file);
      fs.mkdirSync(file);
      fs.writeFileSync(path.join(file, 'inner.txt'), 'inner');
    }, { hashed: 1, hits: 3, saved: 'written' });

    await step('directory back to a file', async () => {
      const file = path.join(root, 'a.txt');
      fs.rmSync(file, { recursive: true });
      fs.writeFileSync(file, 'aaaa');
    }, { hashed: 1, hits: 3, saved: 'written' });

    await step('file to FIFO to file', async () => {
      const file = path.join(root, 'b.txt');
      fs.rmSync(file);
      execFileSync('mkfifo', [file]);
    }, { hashed: 0, hits: 3, saved: 'written' });

    await step('FIFO back to a file', async () => {
      const file = path.join(root, 'b.txt');
      fs.rmSync(file);
      fs.writeFileSync(file, 'bbbb');
    }, { hashed: 1, hits: 3, saved: 'written' });

    await step('non-UTF-8 sibling is skipped before lstat', async () => {
      fs.writeFileSync(
        Buffer.concat([Buffer.from(root + path.sep), Buffer.from([0xff, 0xfe])]),
        'x',
      );
    }, { hashed: 0, hits: 4, saved: 'unchanged' });

    // Excludes are not part of the cache key: narrowing drops entries, widening misses once.
    const narrow = compileExcludes(['skip/']);
    fs.mkdirSync(path.join(root, 'keep'), { recursive: true });
    fs.mkdirSync(path.join(root, 'skip'), { recursive: true });
    fs.writeFileSync(path.join(root, 'keep/one.txt'), 'one');
    fs.writeFileSync(path.join(root, 'skip/two.txt'), 'two');

    const narrowed = await scanWorkspace(root, narrow, undefined, {
      cache: newStore('matrix'), clock,
    });
    const narrowedPlain = await uncached(root, narrow);
    assertSame(narrowed, narrowedPlain, 'narrowed');
    assert.equal(readCacheFile(root, 'matrix').payload.some((tuple) => tuple[0] === 'skip/two.txt'), false);

    const widened = await scan(root, { cache: newStore('matrix'), clock });
    const widenedPlain = await uncached(root);
    assertSame(widened, widenedPlain, 'widened');
    assert.equal(widened.stats.hits, 5, 'everything visited before still hits');
    assert.equal(widened.stats.hashed, 1, 'the newly included file misses once');
    assert.equal(widened.stats.saved, 'written');
  });
});

describe('racy and unstable', () => {
  test('a file inside the margin is hashed, not stored, then stored after it', async () => {
    const root = source('racy', {});
    const file = path.join(root, 'a.txt');
    fs.writeFileSync(file, 'a');
    const stats = fs.statSync(file);
    let now = Math.max(stats.ctimeMs, stats.mtimeMs) + 1000;
    const clock = () => now;

    const racy = await scan(root, { cache: newStore('racy'), clock });
    assert.equal(racy.stats.racy, 1);
    assert.equal(racy.stats.hashed, 1);
    assert.equal(racy.stats.saved, 'written');
    assert.equal(readCacheFile(root, 'racy').header.count, 0, 'the racy file is not stored');

    now = Math.max(stats.ctimeMs, stats.mtimeMs) + RACY_MARGIN_MS + 1;
    const stored = await scan(root, { cache: newStore('racy'), clock });
    assert.equal(stored.stats.racy, 0);
    assert.equal(stored.stats.hashed, 1);
    assert.equal(stored.stats.saved, 'written');
    assert.equal(readCacheFile(root, 'racy').header.count, 1);

    const hit = await scan(root, { cache: newStore('racy'), clock });
    assert.equal(hit.stats.hits, 1);
    assert.equal(hit.stats.hashed, 0);
  });

  test('a path replaced between lstat and open is unstable and not stored', async () => {
    const root = source('unstable', { 'a.txt': 'OLD!' });
    const target = path.join(root, 'a.txt');
    const original = fsp.open;
    let armed = true;
    fsp.open = async function patched(file, flags, mode) {
      if (armed && String(file) === target) {
        armed = false;
        fs.writeFileSync(path.join(root, 'replacement.txt'), 'NEW!');
        fs.renameSync(path.join(root, 'replacement.txt'), target);
      }
      return original.call(fsp, file, flags, mode);
    };
    let scanned;
    try {
      scanned = await scan(root, { cache: newStore('unstable'), clock: () => FAR_MS });
    } finally {
      fsp.open = original;
    }
    assert.equal(scanned.stats.unstable, 1);
    assert.equal(scanned.stats.saved, 'written');
    assert.equal(scanned.stats.hits, 0);
    const entry = scanned.entries.find((value) => value.path === 'a.txt');
    assert.equal(entry.digest, sha('NEW!'), 'the emitted digest is what the read produced');
    assert.equal(readCacheFile(root, 'unstable').header.count, 0, 'no unstable entry is stored');
  });

  test('a failed descriptor fstat is unstable, not a scan failure', async () => {
    const root = source('fstat-failure', { 'a.txt': 'alpha' });
    const original = fs.fstat;
    let calls = 0;
    fs.fstat = function failing(_fd, callback) {
      calls += 1;
      queueMicrotask(() => callback(Object.assign(new Error('EBADF'), { code: 'EBADF' })));
    };
    let scanned;
    try {
      scanned = await scan(root, { cache: newStore('fstat-failure'), clock: () => FAR_MS });
    } finally {
      fs.fstat = original;
    }
    assert.equal(calls, 1);
    assert.equal(scanned.stats.unstable, 1);
    assert.equal(scanned.stats.hashed, 1);
    assert.equal(scanned.stats.saved, 'written');
    const entry = scanned.entries.find((value) => value.path === 'a.txt');
    assert.equal(entry.digest, sha('alpha'), 'the read digest is still emitted');
    assert.equal(readCacheFile(root, 'fstat-failure').header.count, 0, 'the entry is not stored');
  });

  test('clock skew suppresses new entries and keeps hits', async () => {
    const root = source('skew', { 'a.txt': 'a', 'b.txt': 'b' });
    const start = Date.now() + 3700;
    const cold = await scan(root, { cache: newStore('skew'), clock: () => start });
    assert.equal(cold.stats.saved, 'written');
    assert.equal(readCacheFile(root, 'skew').header.count, 2);

    fs.writeFileSync(path.join(root, 'c.txt'), 'c');
    let calls = 0;
    const skewedClock = () => (calls++ === 0 ? start : start - 5000);
    const skewed = await scan(root, { cache: newStore('skew'), clock: skewedClock });
    assert.equal(skewed.stats.clockSkew, 1);
    assert.equal(skewed.stats.hits, 2);
    assert.equal(skewed.stats.hashed, 1);
    assert.equal(skewed.stats.saved, 'unchanged');
    assert.equal(readCacheFile(root, 'skew').header.count, 2, 'the new file is not stored');

    const normal = await scan(root, { cache: newStore('skew'), clock: () => start + 10_000 });
    assert.equal(normal.stats.hits, 2);
    assert.equal(normal.stats.hashed, 1);
    assert.equal(normal.stats.saved, 'written');
    assert.equal(readCacheFile(root, 'skew').header.count, 3);
  });
});

describe('validation on disk', () => {
  test('a truncated or bit-flipped cache is discarded and overwritten', async () => {
    const root = source('corrupt', { 'a.txt': 'alpha', 'b.txt': 'beta' });
    const clock = () => FAR_MS;
    await scan(root, { cache: newStore('corrupt'), clock });
    const file = cachePath(root, 'corrupt');

    const bytes = fs.readFileSync(file);
    fs.writeFileSync(file, bytes.subarray(0, bytes.length - 5), { mode: 0o600 });
    const truncated = await scan(root, { cache: newStore('corrupt'), clock });
    assert.match(truncated.stats.cache, /^discarded:/);
    assert.equal(truncated.stats.hits, 0);
    assert.equal(truncated.stats.saved, 'written');
    assertSame(truncated, await uncached(root), 'truncated');

    const flipped = Buffer.from(fs.readFileSync(file));
    flipped[flipped.length - 3] ^= 0x01;
    fs.writeFileSync(file, flipped, { mode: 0o600 });
    const corrupt = await scan(root, { cache: newStore('corrupt'), clock });
    assert.match(corrupt.stats.cache, /^discarded:/);
    assert.equal(corrupt.stats.saved, 'written');
    assertSame(corrupt, await uncached(root), 'flipped');

    const warm = await scan(root, { cache: newStore('corrupt'), clock });
    assert.equal(warm.stats.cache, 'loaded');
    assert.equal(warm.stats.hits, 2);
  });

  test('a symlinked or group-writable cache file is discarded', async () => {
    const root = source('file-policy', { 'a.txt': 'alpha' });
    const clock = () => FAR_MS;
    await scan(root, { cache: newStore('file-policy'), clock });
    const file = cachePath(root, 'file-policy');
    const outside = path.join(base, 'outside-cache');
    fs.writeFileSync(outside, fs.readFileSync(file));

    fs.rmSync(file);
    fs.symlinkSync(outside, file);
    const linked = await scan(root, { cache: newStore('file-policy'), clock });
    assert.equal(linked.stats.cache, 'discarded:symlink');
    assert.equal(linked.stats.saved, 'written');
    assert.equal(fs.lstatSync(file).isFile(), true, 'the next save replaces the symlink');

    fs.chmodSync(file, 0o644);
    const writable = await scan(root, { cache: newStore('file-policy'), clock });
    assert.equal(writable.stats.cache, 'discarded:permissions');
    assert.equal(writable.stats.saved, 'written');
    assert.equal(fs.statSync(file).mode & 0o777, 0o600);
  });

  test('a symlinked cache directory is unavailable and never written through', async () => {
    const root = source('dir-policy', { 'a.txt': 'alpha' });
    const real = path.join(base, 'real-cache-dir');
    fs.mkdirSync(real);
    const linked = path.join(base, 'linked-cache-dir');
    fs.symlinkSync(real, linked);
    const scanned = await scanWorkspace(root, MATCHER, undefined, {
      cache: createFileScanCacheStore(linked),
      clock: () => FAR_MS,
    });
    assert.match(scanned.stats.cache, /^unavailable:/);
    assert.match(scanned.stats.saved, /^failed:/);
    assertSame(scanned, await uncached(root), 'symlinked dir');
    assert.deepEqual(fs.readdirSync(real), []);
  });

  test('clock rollback and a future file are discarded', async () => {
    const root = source('future', { 'a.txt': 'alpha' });
    const writtenAt = FAR_MS;
    const files = new Map([['a.txt', {
      dev: fs.statSync(path.join(root, 'a.txt')).dev,
      ino: fs.statSync(path.join(root, 'a.txt')).ino,
      mode: 0o100644,
      size: 5,
      mtimeMs: fs.statSync(path.join(root, 'a.txt')).mtimeMs,
      ctimeMs: fs.statSync(path.join(root, 'a.txt')).ctimeMs,
      digest: sha('alpha'),
    }]]);
    writeCacheFile(root, 'future', files, writtenAt);
    const rollback = await scan(root, { cache: newStore('future'), clock: () => writtenAt - 2000 });
    assert.equal(rollback.stats.cache, 'discarded:future');
    assert.equal(rollback.stats.hits, 0);
    assert.equal(rollback.stats.hashed, 1);
    assertSame(rollback, await uncached(root), 'rollback');

    writeCacheFile(root, 'future', files, FAR_MS + 5000);
    const future = await scan(root, { cache: newStore('future'), clock: () => FAR_MS });
    assert.equal(future.stats.cache, 'discarded:future');
    assert.equal(future.stats.saved, 'written');
  });
});

describe('verify mode', () => {
  test('a poisoned digest is counted, replaced by the fresh digest and never emitted', async () => {
    const root = source('verify', { 'a.txt': 'alpha', 'b.txt': 'beta', 'c.txt': 'gamma' });
    const clock = () => FAR_MS;
    await scan(root, { cache: newStore('verify'), clock });
    const file = cachePath(root, 'verify');
    const rootInfo = rootOf(root);
    const loaded = decodeScanCache(fs.readFileSync(file), rootInfo, FAR_MS);
    assert.equal(loaded.status, 'loaded');
    const poisoned = new Map(loaded.files);
    poisoned.set('a.txt', { ...poisoned.get('a.txt'), digest: sha('poison') });
    writeCacheFile(root, 'verify', poisoned, loaded.writtenAtMs);

    const verify = await scan(root, { cache: newStore('verify'), clock, verify: true });
    assert.equal(verify.stats.verifyMismatches, 1);
    assert.equal(verify.stats.hits, 3);
    assert.equal(verify.stats.hashed, 3, 'verify hashes every file, including hits');
    assert.equal(verify.stats.saved, 'written');
    const entry = verify.entries.find((value) => value.path === 'a.txt');
    assert.equal(entry.digest, sha('alpha'), 'the fresh digest is emitted');
    assertSame(verify, await uncached(root), 'verify');

    const corrected = decodeScanCache(fs.readFileSync(file), rootInfo, FAR_MS);
    assert.equal(corrected.status, 'loaded');
    assert.equal(corrected.files.get('a.txt').digest, sha('alpha'));

    const clean = await scan(root, { cache: newStore('verify'), clock, verify: true });
    assert.equal(clean.stats.verifyMismatches, 0);
    assert.equal(clean.stats.hits, 3);
    assert.equal(clean.stats.saved, 'unchanged');
  });
});

describe('roots and failure injection', () => {
  test('two roots keep separate files and do not share entries', async () => {
    const one = source('root-one', { 'a.txt': 'same', 'b.txt': 'same' });
    const two = source('root-two', { 'a.txt': 'same', 'b.txt': 'same' });
    const clock = () => FAR_MS;
    await scan(one, { cache: newStore('two-roots'), clock });
    await scan(two, { cache: newStore('two-roots'), clock });
    assert.notEqual(cachePath(one, 'two-roots'), cachePath(two, 'two-roots'));
    fs.writeFileSync(path.join(one, 'a.txt'), 'diff');

    const twoWarm = await scan(two, { cache: newStore('two-roots'), clock });
    assert.equal(twoWarm.stats.hits, 2, 'the other root still hits all its entries');
    assertSame(twoWarm, await uncached(two), 'root two');

    const oneWarm = await scan(one, { cache: newStore('two-roots'), clock });
    assert.equal(oneWarm.stats.hits, 1);
    assert.equal(oneWarm.stats.hashed, 1);
    assertSame(oneWarm, await uncached(one), 'root one');
  });

  test('a replaced root inode discards the whole file', async () => {
    const root = source('replace', { 'a.txt': 'alpha', 'b.txt': 'beta' });
    const clock = () => FAR_MS;
    await scan(root, { cache: newStore('replace'), clock });
    const stats = {};
    for (const name of ['a.txt', 'b.txt']) stats[name] = fs.statSync(path.join(root, name));
    // Recreate the tree in a sibling directory while the old root still exists, so the new root
    // cannot reuse the old inode; then rename it into place.
    const replacement = `${root}-new`;
    fs.mkdirSync(replacement);
    for (const [name, value] of [['a.txt', 'alpha'], ['b.txt', 'beta']]) {
      fs.writeFileSync(path.join(replacement, name), value);
      fs.utimesSync(path.join(replacement, name), stats[name].atime, stats[name].mtime);
    }
    fs.renameSync(root, `${root}-old`);
    fs.renameSync(replacement, root);
    fs.rmSync(`${root}-old`, { recursive: true });
    const scanned = await scan(root, { cache: newStore('replace'), clock });
    assert.equal(scanned.stats.cache, 'discarded:root');
    assert.equal(scanned.stats.hits, 0);
    assert.equal(scanned.stats.hashed, 2);
    assertSame(scanned, await uncached(root), 'replaced root');
  });

  test('a rejecting or garbage store never changes the scan result', async () => {
    const root = source('failure', { 'a.txt': 'alpha', 'b.txt': 'beta' });
    const plain = await uncached(root);
    const throwing = {
      load: async () => { throw Object.assign(new Error('load boom'), { code: 'EIO' }); },
      save: async () => { throw Object.assign(new Error('save boom'), { code: 'ENOSPC' }); },
    };
    const failed = await scanWorkspace(root, MATCHER, undefined, { cache: throwing });
    assert.equal(failed.stats.cache, 'unavailable:EIO');
    assert.equal(failed.stats.saved, 'failed:ENOSPC');
    assertSame(failed, plain, 'throwing store');

    const syncThrow = {
      load() { throw new Error('sync'); },
      save() { throw new Error('sync save'); },
    };
    const sync = await scanWorkspace(root, MATCHER, undefined, { cache: syncThrow });
    assert.equal(sync.stats.cache, 'unavailable:error');
    assert.equal(sync.stats.saved, 'failed:error');
    assertSame(sync, plain, 'sync throw');

    const garbage = {
      load: async () => ({ status: 'loaded', files: {} , writtenAtMs: 1 }),
      save: async () => 42,
    };
    const invalid = await scanWorkspace(root, MATCHER, undefined, { cache: garbage });
    assert.equal(invalid.stats.cache, 'unavailable:invalid');
    assert.equal(invalid.stats.saved, 'failed:invalid');
    assertSame(invalid, plain, 'garbage store');
  });

  test('a scan error is not masked by the cache and no save happens', async () => {
    if (typeof process.getuid === 'function' && process.getuid() === 0) return;
    const root = source('scan-error', { 'ok.txt': 'ok', 'locked/x.txt': 'x' });
    const clock = () => FAR_MS;
    await scan(root, { cache: newStore('scan-error'), clock });
    const file = cachePath(root, 'scan-error');
    const before = fs.statSync(file);
    const locked = path.join(root, 'locked');
    fs.chmodSync(locked, 0o000);
    try {
      await assert.rejects(scan(root, { cache: newStore('scan-error'), clock }));
      await assert.rejects(uncached(root));
    } finally {
      fs.chmodSync(locked, 0o755);
    }
    const after = fs.statSync(file);
    assert.equal(after.ino, before.ino);
    assert.equal(after.mtimeMs, before.mtimeMs, 'a failed walk does not save');
  });
});

describe('concurrent writer', () => {
  test('never stores a digest that does not match its identity', { timeout: 120_000 }, async () => {
    const root = source('writer', { 'a.txt': 'start\n' });
    const file = path.join(root, 'a.txt');
    const clock = () => FAR_MS;
    const writer = spawn(process.execPath, ['-e', [
      "const fs = require('fs');",
      `const file = ${JSON.stringify(file)};`,
      'const end = Date.now() + 900;',
      "while (Date.now() < end) fs.appendFileSync(file, 'x');",
    ].join('\n')], { stdio: 'ignore' });
    try {
      for (let index = 0; index < 4; index += 1) {
        const scanned = await scan(root, { cache: newStore('writer'), clock });
        assert.equal(scanned.stats.scans, 1);
      }
    } finally {
      await new Promise((resolve) => writer.once('exit', resolve));
    }
    const stats = fs.statSync(file);
    const stableClock = () => Math.max(stats.ctimeMs, stats.mtimeMs) + RACY_MARGIN_MS + 1000;
    const cold = await scan(root, { cache: newStore('writer'), clock: stableClock });
    assert.equal(cold.stats.saved, 'written');
    const warm = await scan(root, { cache: newStore('writer'), clock: stableClock });
    assert.equal(warm.stats.hits, 1);
    assertSame(warm, await uncached(root), 'after writer');
  });
});

describe('scan stats helpers', () => {
  test('empty, merge and format keep the new fields consistent', () => {
    const empty = emptyScanStats();
    assert.equal(empty.cache, 'off');
    assert.equal(empty.saved, 'off');
    assert.equal(empty.hits, 0);
    assert.equal(empty.loadMs, 0);

    const one = {
      ...empty,
      scans: 1, files: 2, hashed: 1, bytesHashed: 10, walkMs: 1.5, hashMs: 2.5,
      hits: 1, racy: 0, unstable: 0, clockSkew: 0, verifyMismatches: 0,
      cache: 'loaded', saved: 'unchanged', loadMs: 3, saveMs: 0,
    };
    const two = {
      ...empty,
      scans: 1, files: 3, hashed: 3, bytesHashed: 30, walkMs: 2, hashMs: 4,
      hits: 0, racy: 1, unstable: 1, clockSkew: 1, verifyMismatches: 2,
      cache: 'discarded:torn', saved: 'written', loadMs: 1, saveMs: 6,
    };
    const merged = mergeScanStats(one, two);
    assert.equal(merged.scans, 2);
    assert.equal(merged.files, 5);
    assert.equal(merged.hashed, 4);
    assert.equal(merged.bytesHashed, 40);
    assert.equal(merged.hits, 1);
    assert.equal(merged.racy, 1);
    assert.equal(merged.unstable, 1);
    assert.equal(merged.clockSkew, 1);
    assert.equal(merged.verifyMismatches, 2);
    assert.equal(merged.loadMs, 4);
    assert.equal(merged.saveMs, 6);
    assert.equal(merged.cache, 'discarded:torn');
    assert.equal(merged.saved, 'written');
    assert.equal(mergeScanStats(one).cache, 'loaded');
    assert.equal(mergeScanStats(empty, one).saved, 'unchanged');

    assert.match(
      formatScanStats(two),
      /^scans=1 files=3 hashed=3 bytesHashed=30 walkMs=2 hashMs=4 hits=0 racy=1 unstable=1 verifyMismatches=2 cache=discarded:torn saved=written loadMs=1 saveMs=6$/,
    );
  });
});

describe('runWorkspace with the cache', { skip: !agentAvailable && `agent binary not built at ${agentBinary}` }, () => {
  test('on and off produce the same manifest; warm and verify runs are noops with one scan', { timeout: 120_000 }, async () => {
    const runBase = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-scan-run-'));
    const project = path.join(runBase, 'project');
    const remote = path.join(runBase, 'remote');
    const agentState = path.join(runBase, 'agent-state');
    fs.mkdirSync(project);
    fs.mkdirSync(agentState);
    fs.writeFileSync(path.join(project, 'a.txt'), 'alpha');
    fs.writeFileSync(path.join(project, 'b.txt'), 'beta');
    fs.mkdirSync(path.join(project, 'dir'));
    fs.writeFileSync(path.join(project, 'dir', 'c.txt'), 'gamma');
    const config = {
      name: 'scan-cache-run',
      dir: project,
      hosts: {
        local: {
          alias: 'local',
          transport: { kind: 'ssh', ssh: 'u@local', port: 22 },
          root: remote,
          tags: [],
          maxReplicas: 4,
          replicaIdleHours: 168,
        },
      },
      excludes: [],
      env: {},
      shell: 'bash',
    };
    const host = config.hosts.local;
    const previous = process.env.TUG_AGENT_STATE_DIR;
    process.env.TUG_AGENT_STATE_DIR = agentState;
    let client;
    try {
      client = await connectProcess(agentBinary);
      // The first run has no injected clock; wait past the racy margin so misses are storable.
      await new Promise((resolve) => setTimeout(resolve, 3200));
      const store = createFileScanCacheStore(path.join(runBase, 'cache', 'v1'));
      const first = await runWorkspace(client, config, host, {
        argv: ['sh', '-c', 'printf ok'], sync: 'auto', scanCache: store,
      });
      assert.equal(first.state, 'succeeded');
      assert.equal(first.scan.cache, 'absent');
      assert.equal(first.scan.saved, 'written');
      assert.equal(first.scan.scans, 1);
      assert.equal(first.scan.hashed, first.scan.files);
      const manifest = first.sync.manifestDigest;
      assert.match(manifest, /^sha256:/);

      const second = await runWorkspace(client, config, host, {
        argv: ['sh', '-c', 'printf ok'], sync: 'auto', scanCache: store,
      });
      assert.equal(second.sync.mode, 'noop');
      assert.equal(second.scan.cache, 'loaded');
      assert.equal(second.scan.hits, second.scan.files);
      assert.equal(second.scan.hashed, 0);
      assert.equal(second.scan.saved, 'unchanged');
      assert.equal(second.scan.scans, 1);
      assert.equal(second.sync.manifestDigest, manifest);

      const off = await runWorkspace(client, config, host, {
        argv: ['sh', '-c', 'printf ok'], sync: 'auto',
      });
      assert.equal(off.sync.mode, 'noop');
      assert.equal(off.scan.cache, 'off');
      assert.equal(off.scan.scans, 1);
      assert.equal(off.sync.manifestDigest, manifest);

      const verify = await runWorkspace(client, config, host, {
        argv: ['sh', '-c', 'printf ok'], sync: 'auto', scanCache: store, scanVerify: true,
      });
      assert.equal(verify.sync.mode, 'noop');
      assert.equal(verify.scan.hits, verify.scan.files);
      assert.equal(verify.scan.hashed, verify.scan.files);
      assert.equal(verify.scan.verifyMismatches, 0);
      assert.equal(verify.sync.manifestDigest, manifest);
    } finally {
      client?.close();
      if (previous === undefined) delete process.env.TUG_AGENT_STATE_DIR;
      else process.env.TUG_AGENT_STATE_DIR = previous;
      fs.rmSync(runBase, { recursive: true, force: true });
    }
  });
});

describe('concurrent cache writers', {
  skip: bunVersion === null ? `Bun not available at ${bun}` : false,
}, () => {
  test('four processes share one cache while a writer mutates the tree', { timeout: 120_000 }, async () => {
    const root = source('concurrent', { 'a.txt': 'a\n', 'b.txt': 'b\n', 'c.txt': 'c\n' });
    const cacheDir = path.join(base, 'concurrent-cache');
    const children = [process.execPath, process.execPath, bun, bun].map((runtime, index) => {
      const child = spawn(runtime, [concurrencyHelper, path.resolve('dist'), root, cacheDir, '700'], {
        stdio: ['ignore', 'ignore', 'pipe'],
      });
      let stderr = '';
      child.stderr.on('data', (chunk) => { stderr += chunk; });
      return {
        label: `${runtime === bun ? 'bun' : 'node'}-${index + 1}`,
        exit: new Promise((resolve) => child.once('exit', (code) => resolve({ code, stderr }))),
      };
    });
    const done = Promise.all(children.map((entry) => entry.exit));
    const end = Date.now() + 700;
    let index = 0;
    while (Date.now() < end) {
      fs.writeFileSync(path.join(root, 'a.txt'), `mutation ${index}\n`);
      index += 1;
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    const exits = await done;
    for (const [position, exit] of exits.entries()) {
      assert.equal(exit.code, 0, `${children[position].label}: ${exit.stderr}`);
    }
    const clock = () => Date.now() + 10 * 60_000;
    const cached = await scanWorkspace(root, MATCHER, undefined, {
      cache: createFileScanCacheStore(cacheDir), clock,
    });
    assertSame(cached, await uncached(root), 'after concurrent writers');
    assert.equal(cached.stats.scans, 1);
  });
});
