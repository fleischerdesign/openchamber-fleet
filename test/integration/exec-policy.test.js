import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { acquireClaim } from '../../dist/protocol/claim.js';
import {
  compileMatcherDigest,
  connectProcess,
  execCommand,
  poolStatus,
  startExecCommand,
  syncWorkspace,
} from '../../dist/protocol/operations.js';
import { prepareBackgroundRun, runWorkspace } from '../../dist/run.js';
import { InProcessJobRegistry } from '../../dist/plugin/in-process-jobs.js';

const binary = process.env.TUG_AGENT_BIN ?? path.resolve('agent/target/debug/tug-agent');
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-exec-policy-'));
const state = path.join(base, 'state');
process.env.TUG_AGENT_STATE_DIR = state;
fs.mkdirSync(state, { recursive: true });
after(() => fs.rmSync(base, { recursive: true, force: true }));

function workspaceConfig(name, dir, excludes = []) {
  return {
    name,
    dir,
    hosts: {},
    excludes,
    env: {},
    shell: 'bash',
    source: 'file',
  };
}

function hostFor(root) {
  return { alias: 'local', transport: { kind: 'ssh', ssh: 'local', port: 0 }, root };
}

function sourceTree(name, files) {
  const dir = path.join(base, 'sources', name);
  fs.mkdirSync(dir, { recursive: true });
  for (const [relative, content] of Object.entries(files)) {
    const target = path.join(dir, relative);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(target, content);
  }
  return dir;
}

function rootFor(name) {
  return path.join(base, 'roots', name);
}

function adoptedRoot(name, seed) {
  const root = rootFor(name);
  fs.mkdirSync(root, { recursive: true });
  fs.writeFileSync(path.join(root, 'seed.txt'), seed);
  return root;
}

const TERMINAL = new Set(['succeeded', 'failed', 'cancelled', 'unknown', 'interrupted']);

describe('policy-bound exec', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('E1 an adopted root keeps untracked content under an excluded path and refuses a policy-less exec', { timeout: 60_000 }, async () => {
    const workspaceId = 'exec-adopted';
    const root = adoptedRoot(workspaceId, 'seed\n');
    const source = sourceTree(workspaceId, { 'seed.txt': 'seed\n', 'keep.txt': 'keep\n' });
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, {
        mode: 'apply', workspaceId, source, root, excludes: ['target/'], adopt: true,
      });
      fs.mkdirSync(path.join(root, 'target'), { recursive: true });
      fs.writeFileSync(path.join(root, 'target/build.o'), 'object\n');
      const config = workspaceConfig(workspaceId, source, ['target/']);
      const result = await runWorkspace(client, config, hostFor(root), {
        argv: ['sh', '-c', 'test -f target/build.o'],
        sync: 'never',
        owner: 'session:exec-adopted',
      });
      assert.equal(result.state, 'succeeded');
      assert.equal(fs.readFileSync(path.join(root, 'target/build.o'), 'utf8'), 'object\n');

      await assert.rejects(execCommand(client, {
        workspaceId,
        root,
        argv: ['true'],
        owner: 'session:exec-adopted-no-policy',
      }), (error) => error.code === 'INVALID_REQUEST' && /sync policy/.test(error.message));
      const pool = await poolStatus(client, workspaceId, root);
      assert.equal(pool.replicas.find((replica) => replica.replicaId === 0).state, 'FREE');
      assert.equal(fs.readFileSync(path.join(root, 'target/build.o'), 'utf8'), 'object\n');
    } finally {
      client.close();
    }
  });

  test('E2 a created replica keeps excluded untracked content and sweeps a non-excluded stray', { timeout: 60_000 }, async () => {
    const workspaceId = 'exec-created';
    const root = rootFor(workspaceId);
    const source = sourceTree(workspaceId, { 'file.txt': 'created\n' });
    const owner = 'session:exec-created';
    const config = workspaceConfig(workspaceId, source, ['cache/']);
    const client = await connectProcess(binary);
    try {
      const first = await runWorkspace(client, config, hostFor(root), {
        argv: ['true'], sync: 'apply', owner, maxReplicas: 2,
      });
      const holder = await acquireClaim(client, {
        excludes: ['cache/'],
        matcherDigest: await compileMatcherDigest(client, ['cache/']),
        workspaceId,
        root,
        owner: 'session:exec-created-holder',
        prefer: first.replicaId,
        maxReplicas: 2,
      });
      let second;
      try {
        second = await runWorkspace(client, config, hostFor(root), {
          argv: ['true'], sync: 'apply', owner, maxReplicas: 2,
        });
      } finally {
        await holder.release();
      }
      assert.ok(second.replicaId >= 1);
      const replicaRoot = `${root}.tug/replicas/${second.replicaId}`;
      fs.mkdirSync(path.join(replicaRoot, 'cache'), { recursive: true });
      fs.writeFileSync(path.join(replicaRoot, 'cache/blob'), 'BLOB\n');
      fs.writeFileSync(path.join(replicaRoot, 'stray.txt'), 'stray\n');

      const result = await runWorkspace(client, config, hostFor(root), {
        argv: ['sh', '-c', 'cat cache/blob'],
        sync: 'never',
        owner,
        maxReplicas: 2,
      });
      assert.equal(result.state, 'succeeded');
      assert.equal(result.replicaId, second.replicaId);
      assert.equal(result.exec.stdout.toString('utf8'), 'BLOB\n');
      assert.equal(fs.readFileSync(path.join(replicaRoot, 'cache/blob'), 'utf8'), 'BLOB\n');
      assert.equal(fs.existsSync(path.join(replicaRoot, 'stray.txt')), false, 'a non-excluded stray is swept');
    } finally {
      client.close();
    }
  });

  test('E3 a background sync=never job keeps excluded untracked content', { timeout: 90_000 }, async () => {
    const workspaceId = 'exec-background';
    const root = rootFor(workspaceId);
    const source = sourceTree(workspaceId, { 'file.txt': 'background\n' });
    const owner = 'session:exec-background';
    const config = workspaceConfig(workspaceId, source, ['cache/']);
    const client = await connectProcess(binary);
    try {
      await runWorkspace(client, config, hostFor(root), {
        argv: ['true'], sync: 'apply', owner,
      });
      fs.mkdirSync(path.join(root, 'cache'), { recursive: true });
      fs.writeFileSync(path.join(root, 'cache/blob'), 'BLOB\n');

      const prepared = await prepareBackgroundRun(client, config, hostFor(root), {
        argv: ['sh', '-c', 'cat cache/blob'],
        sync: 'never',
        owner,
      });
      assert.ok(prepared.pin);
      assert.deepEqual(prepared.syncPolicy.excludes, ['cache/']);

      const storage = new Map();
      const ctx = {
        location: { directory: base },
        storage: {
          get: async (key) => storage.get(key),
          set: async (key, value) => { storage.set(key, value); },
          remove: async (key) => { storage.delete(key); },
          scan: async ({ prefix, after }) => ({
            entries: [...storage]
              .filter(([key]) => key.startsWith(prefix) && (!after || key > after))
              .sort(([left], [right]) => left.localeCompare(right))
              .map(([key, value]) => ({ key, value })),
          }),
        },
        session: { synthetic: async () => ({}) },
      };
      const registry = new InProcessJobRegistry(ctx, binary, {
        connect: async () => connectProcess(binary),
        start: startExecCommand,
      });
      try {
        const record = await registry.start({
          config,
          host: hostFor(root),
          sessionID: 'ses_exec_background',
          argv: ['sh', '-c', 'cat cache/blob'],
          expectedGeneration: prepared.sync.generation,
          expectedManifestDigest: prepared.sync.manifestDigest,
          preferReplica: prepared.sync.replicaId,
          syncPolicy: prepared.syncPolicy,
          owner,
          agentPath: binary,
        });
        let completed = record;
        for (let attempt = 0; attempt < 400 && !TERMINAL.has(completed.state); attempt += 1) {
          await new Promise((resolve) => setTimeout(resolve, 50));
          completed = await registry.status(record.jobId, 'ses_exec_background');
        }
        assert.equal(completed.state, 'succeeded', completed.error ?? 'background job did not finish');
        assert.equal(completed.stdoutTail, 'BLOB\n');
        assert.equal(fs.readFileSync(path.join(root, 'cache/blob'), 'utf8'), 'BLOB\n');
      } finally {
        await registry.cleanup();
      }
    } finally {
      client.close();
    }
  });

  test('E4 a run without synchronization reports a non-grantable ownership refusal', { timeout: 60_000 }, async () => {
    const workspaceId = 'exec-ownership';
    const root = adoptedRoot(workspaceId, 'seed\n');
    const source = sourceTree(workspaceId, { 'seed.txt': 'seed\n', 'keep.txt': 'keep\n' });
    const config = workspaceConfig(workspaceId, source);
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
      fs.writeFileSync(path.join(root, 'foreign.txt'), 'foreign\n');
      await assert.rejects(
        runWorkspace(client, config, hostFor(root), {
          argv: ['true'], sync: 'never', owner: 'session:exec-ownership',
        }),
        (error) => {
          assert.equal(error.code, 'OWNERSHIP_REQUIRED');
          assert.equal(error.details.grantable, false);
          assert.equal(error.details.operation, 'exec');
          assert.match(error.message, /never grants ownership/);
          return true;
        },
      );
      await assert.rejects(
        syncWorkspace(client, { mode: 'apply', workspaceId, source, root, excludes: [] }),
        (error) => {
          assert.equal(error.code, 'OWNERSHIP_REQUIRED');
          assert.equal(error.details.grantable, undefined);
          return true;
        },
      );
    } finally {
      client.close();
    }
  });
});
