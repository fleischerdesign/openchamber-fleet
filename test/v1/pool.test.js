import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { compileExcludes } from '../../dist/config.js';
import { acquireClaim, supportsReplicaPool } from '../../dist/v1/claim.js';
import {
  connectProcess,
  downloadFile,
  openWorkspace,
  pinManifest,
  poolStatus,
  storeGc,
  syncWorkspace,
  unpinManifest,
  uploadFile,
} from '../../dist/v1/operations.js';
import { scanWorkspace } from '../../dist/v1/workspace.js';
import { runWorkspace } from '../../dist/run.js';

const binary = process.env.FLEET_AGENT_BIN ?? path.resolve('agent/target/debug/fleet-agent');
const oldBinary = process.env.FLEET_AGENT_OLD_BIN;
const oldAvailable = typeof oldBinary === 'string' && fs.existsSync(oldBinary);
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-pool-'));
const state = path.join(base, 'state');
process.env.FLEET_AGENT_STATE_DIR = state;
fs.mkdirSync(state, { recursive: true });
after(() => fs.rmSync(base, { recursive: true, force: true }));

const matcher = compileExcludes([]);

function workspaceConfig(name, dir) {
  return {
    name,
    dir,
    hosts: {},
    excludes: [],
    env: {},
    shell: 'bash',
    excludeMatcher: matcher,
    source: 'file',
  };
}

function hostFor(root) {
  return { alias: 'local', ssh: 'local', port: 0, root };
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

async function waitForFile(file, timeoutMs = 15_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (fs.existsSync(file)) return true;
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  return false;
}

describe('replica pool controller', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('two sessions sync and execute concurrently without a workspace-wide wait', { timeout: 60_000 }, async () => {
    const workspaceId = 'pool-concurrent';
    const root = rootFor('concurrent');
    const shared = path.join(base, 'shared-concurrent');
    fs.mkdirSync(shared, { recursive: true });
    const sourceA = sourceTree('concurrent-a', { 'payload.txt': 'from a\n' });
    const sourceB = sourceTree('concurrent-b', { 'payload.txt': 'from b\n' });
    const command = (self, other) => [
      `printf x > "$SHARED/${self}.started"`,
      'i=0',
      `while [ ! -f "$SHARED/${other}.started" ] && [ "$i" -lt 200 ]; do i=$((i+1)); sleep 0.05; done`,
      `[ -f "$SHARED/${other}.started" ] || exit 7`,
      `cat payload.txt > "$SHARED/${self}.out"`,
    ].join('; ');

    const clientA = await connectProcess(binary);
    const clientB = await connectProcess(binary);
    try {
      const [a, b] = await Promise.all([
        runWorkspace(clientA, workspaceConfig(workspaceId, sourceA), hostFor(root), {
          argv: ['sh', '-c', command('a', 'b')],
          env: { SHARED: shared },
          sync: 'apply',
          owner: 'session:concurrent-a',
          timeoutMs: 30_000,
        }),
        runWorkspace(clientB, workspaceConfig(workspaceId, sourceB), hostFor(root), {
          argv: ['sh', '-c', command('b', 'a')],
          env: { SHARED: shared },
          sync: 'apply',
          owner: 'session:concurrent-b',
          timeoutMs: 30_000,
        }),
      ]);
      assert.equal(a.state, 'succeeded', String(a.exec?.stderr));
      assert.equal(b.state, 'succeeded', String(b.exec?.stderr));
      assert.equal(typeof a.replicaId, 'number');
      assert.equal(typeof b.replicaId, 'number');
      assert.notEqual(a.replicaId, b.replicaId);
      assert.equal(fs.readFileSync(path.join(shared, 'a.out'), 'utf8'), 'from a\n');
      assert.equal(fs.readFileSync(path.join(shared, 'b.out'), 'utf8'), 'from b\n');
    } finally {
      clientA.close();
      clientB.close();
    }
  });

  test('session affinity reuses a replica, while a held replica makes another owner use another', { timeout: 60_000 }, async () => {
    const workspaceId = 'pool-affinity';
    const root = rootFor('affinity');
    const source = sourceTree('affinity', { 'file.txt': 'affinity\n' });
    const client = await connectProcess(binary);
    try {
      const first = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:affinity',
      });
      const second = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:affinity',
      });
      assert.equal(second.replicaId, first.replicaId);

      const never = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'never',
        owner: 'session:affinity',
      });
      assert.equal(never.sync, null);
      assert.equal(never.state, 'succeeded');

      const holder = await acquireClaim(client, {
        workspaceId,
        root,
        owner: 'session:holder',
      });
      try {
        assert.equal(holder.replicaId, first.replicaId);
        const other = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
          argv: ['true'],
          sync: 'apply',
          owner: 'session:other',
        });
        assert.notEqual(other.replicaId, first.replicaId);
      } finally {
        await holder.release();
      }
    } finally {
      client.close();
    }
  });

  test('plan previews the affinity replica, not always replica 0', { timeout: 60_000 }, async () => {
    const workspaceId = 'pool-preview-target';
    const root = rootFor('preview-target');
    const sourceA = sourceTree('preview-target-a', { 'a.txt': 'a\n' });
    const sourceB = sourceTree('preview-target-b', { 'b.txt': 'b\n' });
    const client = await connectProcess(binary);
    try {
      const first = await runWorkspace(client, workspaceConfig(workspaceId, sourceA), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:preview-a',
      });
      const holder = await acquireClaim(client, {
        workspaceId,
        root,
        owner: 'session:preview-holder',
      });
      let second;
      try {
        second = await runWorkspace(client, workspaceConfig(workspaceId, sourceB), hostFor(root), {
          argv: ['true'],
          sync: 'apply',
          owner: 'session:preview-b',
        });
      } finally {
        await holder.release();
      }
      assert.notEqual(second.replicaId, first.replicaId);
      const plan = await syncWorkspace(client, compileExcludes([]), {
        mode: 'plan',
        workspaceId,
        source: sourceB,
        root,
        excludes: [],
        owner: 'session:preview-b',
      });
      assert.equal(plan.replicaId, second.replicaId);
      assert.equal(plan.changes.length, 0);
    } finally {
      client.close();
    }
  });

  test('one claim is held across sync and execution', { timeout: 60_000 }, async () => {
    const workspaceId = 'pool-one-claim';
    const root = rootFor('one-claim');
    const marker = path.join(base, 'one-claim.started');
    const release = path.join(base, 'one-claim.release');
    fs.rmSync(marker, { force: true });
    fs.rmSync(release, { force: true });
    const source = sourceTree('one-claim', { 'file.txt': 'one claim\n' });
    const client = await connectProcess(binary);
    const observer = await connectProcess(binary);
    try {
      const running = runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['sh', '-c', `printf x > "$MARK"; i=0; while [ ! -f "$RELEASE" ] && [ "$i" -lt 400 ]; do i=$((i+1)); sleep 0.05; done; [ -f "$RELEASE" ]`],
        env: { MARK: marker, RELEASE: release },
        sync: 'apply',
        owner: 'session:one-claim',
        timeoutMs: 30_000,
      });
      assert.equal(await waitForFile(marker), true, 'command did not start');
      await openWorkspace(observer, workspaceId, root, true);
      const listed = await poolStatus(observer, workspaceId, root);
      assert.ok(listed);
      const held = listed.replicas.filter((replica) => replica.state === 'HELD' && replica.owner === 'session:one-claim');
      assert.equal(held.length, 1);
      fs.writeFileSync(release, '');
      const result = await running;
      assert.equal(result.state, 'succeeded');
      assert.equal(result.replicaId, held[0].replicaId);
      const after = await poolStatus(observer, workspaceId, root);
      assert.ok(after);
      assert.equal(after.replicas.some((replica) => replica.state === 'HELD' && replica.owner === 'session:one-claim'), false);
    } finally {
      client.close();
      observer.close();
    }
  });

  test('a beforeExec throw releases the held claim', { timeout: 30_000 }, async () => {
    const workspaceId = 'pool-before-throw';
    const root = rootFor('before-throw');
    const source = sourceTree('before-throw', { 'file.txt': 'throw\n' });
    const client = await connectProcess(binary);
    try {
      await assert.rejects(runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:throw',
        beforeExec: () => { throw new Error('stop before exec'); },
      }), /stop before exec/);
      const listed = await poolStatus(client, workspaceId, root);
      assert.ok(listed);
      assert.equal(listed.replicas.some((replica) => replica.state === 'HELD' && replica.owner === 'session:throw'), false);
    } finally {
      client.close();
    }
  });

  test('pool exhaustion carries holders and is not retried', { timeout: 30_000 }, async () => {
    const workspaceId = 'pool-exhausted';
    const root = rootFor('exhausted');
    const first = await connectProcess(binary);
    const second = await connectProcess(binary);
    try {
      await openWorkspace(first, workspaceId, root);
      await openWorkspace(second, workspaceId, root);
      const held = await acquireClaim(first, {
        workspaceId,
        root,
        owner: 'session:holder',
        maxReplicas: 1,
      });
      try {
        await assert.rejects(acquireClaim(second, {
          workspaceId,
          root,
          owner: 'session:blocked',
          maxReplicas: 1,
        }), (error) => {
          assert.equal(error.code, 'REPLICA_POOL_EXHAUSTED');
          assert.equal(error.retryable, true);
          assert.ok(Array.isArray(error.details.holders));
          assert.ok(error.details.holders.length > 0);
          assert.match(error.message, /holders/);
          return true;
        });
      } finally {
        await held.release();
      }
    } finally {
      first.close();
      second.close();
    }
  });

  test('plan token binds desired state; controller and agent digests match; noop keeps generation', { timeout: 90_000 }, async () => {
    const workspaceId = 'pool-token';
    const root = rootFor('token');
    const source = sourceTree('token', { 'a/x': 'x\n', 'a.txt': 'sibling\n' });
    const client = await connectProcess(binary);
    try {
      const scanned = await scanWorkspace(source, matcher);
      const config = workspaceConfig(workspaceId, source);
      const plan = await syncWorkspace(client, matcher, {
        mode: 'plan',
        workspaceId,
        source,
        root,
        excludes: [],
        owner: 'session:token',
      });
      assert.ok(plan.planToken);
      const applied = await syncWorkspace(client, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        owner: 'session:token',
        planToken: plan.planToken,
      });
      assert.equal(applied.manifestDigest, scanned.digest);
      const noop = await syncWorkspace(client, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        owner: 'session:token',
      });
      assert.equal(noop.changes.length, 0);
      assert.equal(noop.mode, 'noop');
      assert.equal(noop.generation, applied.generation);

      fs.writeFileSync(path.join(source, 'a', 'x'), 'changed\n');
      await assert.rejects(syncWorkspace(client, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        planToken: plan.planToken,
      }), (error) => error.code === 'PLAN_STALE');

      const first = await runWorkspace(client, config, hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:run',
      });
      const second = await runWorkspace(client, config, hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:run',
      });
      assert.equal(second.state, 'succeeded');
      assert.equal(second.sync.changes, 0);
      assert.equal(second.sync.mode, 'noop');
      assert.equal(second.sync.generation, first.sync.generation);
    } finally {
      client.close();
    }
  });

  test('unmanaged scratch runs without a claim', { timeout: 30_000 }, async () => {
    const workspaceId = 'pool-scratch';
    const root = rootFor('scratch');
    const client = await connectProcess(binary);
    try {
      assert.equal(supportsReplicaPool(client), true);
      const result = await runWorkspace(client, workspaceConfig(workspaceId, base), hostFor(root), {
        argv: ['sh', '-c', 'printf scratch-ok'],
        sync: 'auto',
        owner: 'session:scratch',
        unmanaged: true,
      });
      assert.equal(result.state, 'succeeded');
      assert.equal(result.exec.stdout.toString('utf8'), 'scratch-ok');
      assert.equal(result.sync, null);
      assert.equal(fs.existsSync(path.join(state, workspaceId, 'state.json')), false);
    } finally {
      client.close();
    }
  });

  test('scratch upload and download use the unmanaged root without a claim', { timeout: 60_000 }, async () => {
    const workspaceId = 'pool-scratch-transfer';
    const root = rootFor('scratch-transfer');
    const local = path.join(base, 'scratch-input.txt');
    fs.writeFileSync(local, 'uploaded through scratch\n');
    const client = await connectProcess(binary);
    try {
      const uploaded = await uploadFile(client, {
        workspaceId,
        root,
        path: 'input.txt',
        source: local,
        unmanaged: true,
      });
      assert.equal(uploaded.bytes, fs.statSync(local).size);

      const read = await runWorkspace(client, workspaceConfig(workspaceId, base), hostFor(root), {
        argv: ['cat', 'input.txt'],
        sync: 'auto',
        owner: 'session:scratch-transfer',
        unmanaged: true,
      });
      assert.equal(read.state, 'succeeded');
      assert.equal(read.exec.stdout.toString('utf8'), 'uploaded through scratch\n');

      const written = await runWorkspace(client, workspaceConfig(workspaceId, base), hostFor(root), {
        argv: ['sh', '-c', 'printf "from the scratch command\\n" > out.txt'],
        sync: 'auto',
        owner: 'session:scratch-transfer',
        unmanaged: true,
      });
      assert.equal(written.state, 'succeeded');

      const destination = path.join(base, 'scratch-output.txt');
      const downloaded = await downloadFile(client, {
        workspaceId,
        root,
        path: 'out.txt',
        dest: destination,
        unmanaged: true,
        overwrite: true,
      });
      assert.equal(downloaded.file, destination);
      assert.equal(fs.readFileSync(destination, 'utf8'), 'from the scratch command\n');
      assert.equal(fs.existsSync(path.join(state, workspaceId, 'state.json')), false);
    } finally {
      client.close();
    }
  });

  test('a pinned manifest survives store.gc until it is unpinned', { timeout: 60_000 }, async () => {
    const workspaceId = 'pool-pin-gc';
    const root = rootFor('pin-gc');
    const source = sourceTree('pin-gc', { 'file.txt': 'first\n' });
    const client = await connectProcess(binary);
    try {
      const first = await syncWorkspace(client, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        owner: 'session:pin-gc',
      });
      assert.ok(first.manifestDigest);
      const pin = await pinManifest(client, {
        workspaceId,
        manifestDigest: first.manifestDigest,
        ttlMs: 60_000,
      });
      fs.writeFileSync(path.join(source, 'file.txt'), 'second\n');
      await syncWorkspace(client, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        owner: 'session:pin-gc',
      });

      const manifestFile = path.join(
        state,
        workspaceId,
        'manifests',
        `${first.manifestDigest.replace(/^sha256:/, '')}.json`,
      );
      const protectedRun = await storeGc(client, { workspaceId, dryRun: true, minAgeMs: 0 });
      assert.equal(protectedRun.skipped, false);
      assert.equal(fs.existsSync(manifestFile), true);

      assert.equal(await unpinManifest(client, { workspaceId, pinId: pin.pinId }), true);
      const releasedRun = await storeGc(client, { workspaceId, dryRun: true, minAgeMs: 0 });
      assert.equal(releasedRun.skipped, false);
      assert.equal(
        releasedRun.deletedManifests,
        protectedRun.deletedManifests + 1,
        JSON.stringify({ protectedRun, releasedRun }),
      );
      await storeGc(client, { workspaceId, dryRun: false, minAgeMs: 0 });
      assert.equal(fs.existsSync(manifestFile), false);
    } finally {
      client.close();
    }
  });

  test('old agent keeps the legacy lease path', { skip: !oldAvailable && 'set FLEET_AGENT_OLD_BIN to run', timeout: 60_000 }, async () => {
    const workspaceId = 'pool-old';
    const root = rootFor('old');
    const source = sourceTree('old', { 'file.txt': 'old\n' });
    const client = await connectProcess(oldBinary);
    try {
      assert.equal(supportsReplicaPool(client), false);
      const result = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['sh', '-c', 'printf old-ok'],
        sync: 'apply',
        owner: 'session:old',
      });
      assert.equal(result.state, 'succeeded');
      assert.equal(result.exec.stdout.toString('utf8'), 'old-ok');
      assert.ok(result.sync);
      assert.ok(result.replicaId === undefined || result.replicaId === 0);
    } finally {
      client.close();
    }
  });
});
