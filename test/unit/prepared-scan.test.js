import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { prepareBackgroundRun, runWorkspace } from '../../dist/run.js';
import { syncWorkspace } from '../../dist/protocol/operations.js';
import { scanWorkspace } from '../../dist/protocol/workspace.js';
import { compileMatcherAst } from '../../dist/protocol/matcher.js';

const base = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-prepared-scan-'));
after(() => fs.rmSync(base, { recursive: true, force: true }));

function sourceTree(name) {
  const root = path.join(base, name);
  fs.mkdirSync(path.join(root, 'src'), { recursive: true });
  fs.writeFileSync(path.join(root, 'README.md'), `# ${name}\n`);
  fs.writeFileSync(path.join(root, 'src', 'main.ts'), 'export const value = 42;\n');
  fs.writeFileSync(path.join(root, 'src', 'util.ts'), 'export const two = 2;\n');
  return root;
}

function workspace(dir) {
  return {
    name: `prepared-${path.basename(dir)}`,
    dir,
    hosts: { local: { alias: 'local', transport: { kind: 'ssh', ssh: 'u@local', port: 22 }, root: '/replica', tags: [] } },
    excludes: [],
    env: {},
    shell: 'bash',
  };
}

const MATCHER = `sha256:${'0'.repeat(64)}`;
const MANIFEST = `sha256:${'a'.repeat(64)}`;

/** A fake agent that answers just enough for a noop sync under one claim. */
function fakeClient(calls, options = {}) {
  return {
    info: {
      capabilities: {
        'workspace.replicas': 1,
        'workspace.policy': 1,
        'workspace.invariant': 1,
        'workspace.preview': 1,
      },
      agent: { installationId: 'test' },
    },
    request: async (method, params) => {
      calls.push([method, params]);
      if (method === 'policy.compile') return { ast: { version: 1, patterns: [] }, matcherDigest: MATCHER };
      if (method === 'workspace.open') return { generation: 0, manifestDigest: '', recovery: false };
      if (method === 'replica.claim') {
        return {
          claimId: 'claim-prepared',
          replicaId: 0,
          root: '/replica',
          generation: 0,
          manifestDigest: '',
          matcherDigest: MATCHER,
        };
      }
      if (method === 'sync.begin') return { mode: 'noop', generation: 1, manifestDigest: MANIFEST };
      if (method === 'store.pin') return { pinId: 'pin-prepared', expiresAt: Date.now() + 86_400_000 };
      if (method === 'replica.release') return { released: true };
      throw new Error(`unexpected ${method}`);
    },
    close() {},
  };
}

function execResult() {
  return {
    jobId: 'job-prepared',
    state: 'succeeded',
    exitCode: 0,
    signal: null,
    stdout: Buffer.alloc(0),
    stderr: Buffer.alloc(0),
  };
}

async function uncachedDigest(dir) {
  return (await scanWorkspace(dir, compileMatcherAst({ version: 1, patterns: [] }))).digest;
}

const operations = {
  sync: syncWorkspace,
  exec: async () => execResult(),
};

describe('one local scan per run', () => {
  test('a foreground run compiles once and scans once, and sends that snapshot', async () => {
    const dir = sourceTree('foreground');
    const calls = [];
    const result = await runWorkspace(fakeClient(calls), workspace(dir), workspace(dir).hosts.local, {
      argv: ['true'],
    }, operations);

    const compiles = calls.filter(([method]) => method === 'policy.compile');
    assert.equal(compiles.length, 1, 'one policy.compile per run');
    assert.equal(result.scan.scans, 1, 'one scanWorkspace per run');
    assert.equal(result.scan.files, 3);
    assert.equal(result.scan.hashed, 3);
    assert.ok(result.scan.bytesHashed > 0);
    assert.ok(result.scan.walkMs >= 0 && result.scan.hashMs >= 0);
    assert.equal(result.sync.scanStats, undefined, 'the sync reused the prepared scan');

    const begin = calls.find(([method]) => method === 'sync.begin')[1];
    assert.equal(begin.desiredManifestDigest, await uncachedDigest(dir));
    assert.equal(begin.matcherDigest, MATCHER);
    assert.equal(calls.filter(([method]) => method === 'replica.claim').length, 1);
  });

  test('a background preparation compiles once and scans once', async () => {
    const dir = sourceTree('background');
    const calls = [];
    const prepared = await prepareBackgroundRun(fakeClient(calls), workspace(dir), workspace(dir).hosts.local, {
      argv: ['true'],
    });

    assert.equal(calls.filter(([method]) => method === 'policy.compile').length, 1);
    assert.equal(prepared.scan.scans, 1);
    assert.equal(prepared.scan.files, 3);
    assert.equal(prepared.sync.scanStats, undefined);
    const begin = calls.find(([method]) => method === 'sync.begin')[1];
    assert.equal(begin.desiredManifestDigest, await uncachedDigest(dir));
    assert.equal(calls.some(([method]) => method === 'store.pin'), true);
  });

  test('a prepared scan for another exclude set is not reused', async () => {
    const dir = sourceTree('mismatch');
    const calls = [];
    const prepared = await scanWorkspace(dir, compileMatcherAst({ version: 1, patterns: [] }));
    const result = await syncWorkspace(fakeClient(calls), {
      workspaceId: 'mismatch',
      source: dir,
      root: '/replica',
      excludes: ['ignored/'],
      mode: 'apply',
      scan: {
        source: dir,
        excludes: [],
        matcherDigest: MATCHER,
        ast: { version: 1, patterns: [] },
        scanned: prepared,
      },
    });
    assert.equal(calls.filter(([method]) => method === 'policy.compile').length, 1, 'the sync compiled itself');
    assert.equal(result.scanStats?.scans, 1, 'the sync walked itself');
  });

  test('a matching prepared scan is reused by a direct sync', async () => {
    const dir = sourceTree('matching');
    const calls = [];
    const prepared = await scanWorkspace(dir, compileMatcherAst({ version: 1, patterns: [] }));
    const result = await syncWorkspace(fakeClient(calls), {
      workspaceId: 'matching',
      source: dir,
      root: '/replica',
      excludes: [],
      mode: 'apply',
      scan: {
        source: dir,
        excludes: [],
        matcherDigest: MATCHER,
        ast: { version: 1, patterns: [] },
        scanned: prepared,
      },
    });
    assert.equal(calls.some(([method]) => method === 'policy.compile'), false);
    assert.equal(result.scanStats, undefined);
  });
});
