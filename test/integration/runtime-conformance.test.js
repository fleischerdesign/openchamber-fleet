import assert from 'node:assert/strict';
import { execFile, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, before, describe, test } from 'node:test';
import { compileAgentMatcher, connectProcess } from '../../dist/protocol/operations.js';

const binary = process.env.TUG_AGENT_BIN ?? path.resolve('agent/target/debug/tug-agent');
const available = fs.existsSync(binary);
const helper = path.resolve('test/fixtures/scan-runtime.mjs');
const cacheHelper = path.resolve('test/fixtures/scan-cache-runtime.mjs');
const moduleRoots = {
  dist: path.resolve('dist'),
  extension: path.resolve('extensions/openchamber/plugin/dist'),
};
const pluginEntry = path.join(moduleRoots.extension, 'plugin/index.js');
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-scan-runtime-'));
const fixture = path.join(base, 'fixture');
const state = path.join(base, 'state');
const astFile = path.join(base, 'ast.json');
process.env.TUG_AGENT_STATE_DIR = state;
fs.mkdirSync(state, { recursive: true });
after(() => fs.rmSync(base, { recursive: true, force: true }));

function write(relative, content) {
  const target = path.join(fixture, relative);
  fs.mkdirSync(path.dirname(target), { recursive: true });
  fs.writeFileSync(target, content);
}

fs.mkdirSync(fixture, { recursive: true });
write('a/x.txt', 'x\n');
for (const name of ['a.b', 'a.txt', 'a-', 'a0', 'debug.log']) write(name, `${name}\n`);
write('ä.txt', 'nfc\n');
write('a\u0308.txt', 'nfd\n');
write('target/out.o', 'object\n');
write('run.sh', '#!/bin/sh\n');
fs.chmodSync(path.join(fixture, 'run.sh'), 0o755);
fs.mkdirSync(path.join(fixture, 'empty'));
fs.symlinkSync('a.txt', path.join(fixture, 'link'));
fs.symlinkSync('missing.txt', path.join(fixture, 'dangling'));
// A raw non-UTF-8 name must be addressable without decoding first.
fs.writeFileSync(Buffer.concat([Buffer.from(`${fixture}${path.sep}`), Buffer.from([0x62, 0x61, 0x64, 0xff, 0x2e, 0x74, 0x78, 0x74])]), 'bad\n');
execFileSync('mkfifo', [path.join(fixture, 'pipe')]);

let setuid = false;
try {
  write('suid.sh', '#!/bin/sh\n');
  fs.chmodSync(path.join(fixture, 'suid.sh'), 0o4755);
  setuid = (fs.statSync(path.join(fixture, 'suid.sh')).mode & 0o4000) !== 0;
} catch (error) {
  if (error.code !== 'EPERM') throw error;
}
if (!setuid) {
  if (process.env.TUG_REQUIRE_SETUID === '1') {
    throw new Error('TUG_REQUIRE_SETUID=1 but the setuid bit does not stick on this filesystem');
  }
  fs.rmSync(path.join(fixture, 'suid.sh'), { force: true });
}
const names = fs.readdirSync(fixture);
const distinctNfd = names.includes('ä.txt') && names.includes('a\u0308.txt');

const bun = process.env.TUG_BUN_BIN ?? 'bun';
let bunVersion = null;
try {
  bunVersion = execFileSync(bun, ['--version'], { encoding: 'utf8' }).trim();
} catch {
  // Missing Bun only fails when the gate explicitly requires it.
}
const bunRequired = process.env.TUG_REQUIRE_BUN === '1';
const bunSkip = bunVersion === null && !bunRequired ? `Bun not available at ${bun}` : false;

function scan(runtime, moduleRoot) {
  const stdout = execFileSync(runtime, [helper, moduleRoot, fixture, astFile], {
    encoding: 'utf8',
    env: process.env,
    maxBuffer: 16 * 1024 * 1024,
  });
  return JSON.parse(stdout);
}

function scanCache(runtime, moduleRoot, cacheDir) {
  const stdout = execFileSync(runtime, [cacheHelper, moduleRoot, fixture, astFile, cacheDir], {
    encoding: 'utf8',
    env: process.env,
    maxBuffer: 16 * 1024 * 1024,
  });
  return JSON.parse(stdout);
}

describe('scan runtime conformance', { skip: !available && `agent binary not built at ${binary}` }, () => {
  let baseline;

  before(async () => {
    const client = await connectProcess(binary);
    try {
      const compiled = await compileAgentMatcher(client, ['target/', '*.log']);
      fs.writeFileSync(astFile, JSON.stringify(compiled.ast));
    } finally {
      client.close();
    }
    baseline = scan(process.execPath, moduleRoots.dist);
  });

  test('the fixture reports non-UTF-8 names, FIFOs, special modes and excluded paths', () => {
    const { entries, source, specialModeCount, digest, blobs } = baseline;
    const paths = entries.map((entry) => entry.path);
    assert.match(digest, /^sha256:[0-9a-f]{64}$/);
    assert.equal(source.entries, entries.length);
    assert.equal(paths.includes('target'), false);
    assert.equal(paths.includes('target/out.o'), false);
    assert.equal(paths.includes('debug.log'), false);
    assert.equal(source.unrepresentable.sample.some(
      (entry) => entry.kind === 'non-utf8' && /^hex:.*ff/.test(entry.path),
    ), true);
    assert.equal(source.unrepresentable.sample.some(
      (entry) => entry.kind === 'fifo' && entry.path === 'pipe',
    ), true);
    assert.equal(source.unrepresentable.sample[0].kind, 'non-utf8', 'samples sort by raw path bytes');
    const link = entries.find((entry) => entry.path === 'link');
    assert.equal(link.type, 'symlink');
    assert.equal(link.link, 'a.txt');
    const dangling = entries.find((entry) => entry.path === 'dangling');
    assert.equal(dangling.type, 'symlink');
    assert.equal(dangling.link, 'missing.txt');
    assert.equal(entries.find((entry) => entry.path === 'run.sh').mode, '0755');
    assert.equal(entries.find((entry) => entry.path === 'empty').type, 'dir');
    assert.equal(blobs.length, new Set(blobs).size);
    assert.deepEqual(blobs, [...blobs].sort());

    const order = (left, right) => assert.ok(
      paths.indexOf(left) < paths.indexOf(right),
      `${left} must sort before ${right}`,
    );
    order('a', 'a/x.txt');
    order('a/x.txt', 'a-');
    order('a-', 'a.b');
    order('a.b', 'a.txt');
    order('a.txt', 'a0');
    if (distinctNfd) {
      order('a0', 'a\u0308.txt');
      order('a\u0308.txt', 'dangling');
    }
    assert.equal(paths[paths.length - 1], 'ä.txt', 'the non-ASCII name sorts last by its bytes');

    if (setuid) {
      assert.equal(specialModeCount, 1);
      assert.equal(source.specialModeBits.count, 1);
      assert.deepEqual(source.specialModeBits.sample, ['suid.sh']);
      assert.equal(entries.find((entry) => entry.path === 'suid.sh').mode, '0755');
    } else {
      assert.equal(specialModeCount, 0);
      assert.deepEqual(source.specialModeBits.sample, []);
    }
  });

  test('the pinned Bun runtime is available when required', { skip: bunSkip }, () => {
    assert.ok(bunVersion, `Bun is required but ${bun} did not run`);
    if (process.env.TUG_BUN_VERSION !== undefined) {
      assert.equal(bunVersion, process.env.TUG_BUN_VERSION);
    }
  });

  test('Node and Bun produce the same scan from both module roots', { skip: bunSkip }, () => {
    const results = {
      nodeDist: scan(process.execPath, moduleRoots.dist),
      nodeExtension: scan(process.execPath, moduleRoots.extension),
      bunDist: scan(bun, moduleRoots.dist),
      bunExtension: scan(bun, moduleRoots.extension),
    };
    assert.deepEqual(results.nodeExtension, results.nodeDist);
    assert.deepEqual(results.bunDist, results.nodeDist);
    assert.deepEqual(results.bunExtension, results.nodeDist);
  });

  test('parallel Bun scans store every stable file', { skip: bunSkip }, async () => {
    // The descriptor must belong to the scan: a stream's short-lived `open` fd can be closed before
    // the queued `fstat` runs under load, which silently drops a cache entry. Four parallel scans
    // make that window reachable instead of leaving it to luck.
    const runs = 4;
    const results = await Promise.all(Array.from({ length: runs }, (_, index) => {
      const cacheDir = path.join(base, `cache-parallel-${index}`);
      return new Promise((resolve, reject) => {
        execFile(
          bun,
          [cacheHelper, moduleRoots.dist, fixture, astFile, cacheDir],
          { encoding: 'utf8', env: process.env, maxBuffer: 16 * 1024 * 1024 },
          (error, stdout) => (error ? reject(error) : resolve(JSON.parse(stdout))),
        );
      });
    }));
    for (const result of results) {
      assert.equal(result.stats.hits, 0);
      assert.equal(result.stats.racy, 0);
      assert.equal(result.stats.unstable, 0, 'every opened descriptor is still the walked object');
      assert.equal(result.stats.hashed, result.stats.files);
      assert.equal(result.stats.saved, 'written');
      assert.equal(result.digest, baseline.digest);
    }
  });

  test("Node and Bun read each other's scan cache", { skip: bunSkip }, () => {    const nodeThenBun = path.join(base, 'cache-node-to-bun');
    const nodeWrite = scanCache(process.execPath, moduleRoots.dist, nodeThenBun);
    const bunRead = scanCache(bun, moduleRoots.dist, nodeThenBun);
    assert.equal(nodeWrite.stats.cache, 'absent');
    assert.equal(nodeWrite.stats.saved, 'written');
    assert.equal(nodeWrite.stats.hashed, nodeWrite.stats.files);
    assert.equal(bunRead.stats.cache, 'loaded');
    assert.equal(bunRead.stats.hits, bunRead.stats.files, 'Bun matches every Node identity');
    assert.equal(bunRead.stats.hashed, 0);
    assert.equal(bunRead.stats.saved, 'unchanged');
    assert.equal(bunRead.digest, baseline.digest);
    assert.deepEqual(bunRead.entries, nodeWrite.entries);

    const bunThenNode = path.join(base, 'cache-bun-to-node');
    const bunWrite = scanCache(bun, moduleRoots.dist, bunThenNode);
    const nodeRead = scanCache(process.execPath, moduleRoots.dist, bunThenNode);
    assert.equal(bunWrite.stats.cache, 'absent');
    assert.equal(nodeRead.stats.cache, 'loaded');
    assert.equal(nodeRead.stats.hits, nodeRead.stats.files, 'Node matches every Bun identity');
    assert.equal(nodeRead.stats.hashed, 0);
    assert.equal(nodeRead.stats.saved, 'unchanged');
    assert.equal(nodeRead.digest, baseline.digest);
  });

  test('the extension plugin bundle imports under Bun', { skip: bunSkip }, () => {
    execFileSync(bun, ['-e', `await import(${JSON.stringify(pluginEntry)})`], {
      env: process.env,
      stdio: 'pipe',
    });
  });
});
