import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { compileExcludes } from '../../dist/config.js';
import { acquireClaim, processOwner } from '../../dist/protocol/claim.js';
import {
  compileMatcherDigest,
  connectProcess,
  downloadFile,
  openWorkspace,
  pinManifest,
  poolStatus,
  startExecCommand,
  status,
  storeGc,
  syncWorkspace,
  unpinManifest,
  uploadFile,
} from '../../dist/protocol/operations.js';
import { manifestDigest, scanWorkspace } from '../../dist/protocol/workspace.js';
import { prepareBackgroundRun, runWorkspace } from '../../dist/run.js';
import { InProcessJobRegistry } from '../../dist/plugin/in-process-jobs.js';

const binary = process.env.FLEET_AGENT_BIN ?? path.resolve('agent/target/debug/fleet-agent');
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
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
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
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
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
      const plan = await syncWorkspace(client, {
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
        excludes: [],
        matcherDigest: await compileMatcherDigest(first, []),
        workspaceId,
        root,
        owner: 'session:holder',
        maxReplicas: 1,
      });
      try {
        await assert.rejects(acquireClaim(second, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(second, []),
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
      const plan = await syncWorkspace(client, {
        mode: 'plan',
        workspaceId,
        source,
        root,
        excludes: [],
        owner: 'session:token',
      });
      assert.ok(plan.planToken);
      const applied = await syncWorkspace(client, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        owner: 'session:token',
        planToken: plan.planToken,
      });
      assert.equal(applied.manifestDigest, scanned.digest);
      const noop = await syncWorkspace(client, {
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
      await assert.rejects(syncWorkspace(client, {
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
      assert.equal(client.info.capabilities['workspace.replicas@1'] ?? client.info.capabilities['workspace.replicas'], 1);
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

  test('artifact reads are addressed to one replica and never fall back to replica 0', { timeout: 90_000 }, async () => {
    const workspaceId = 'pool-read-address';
    const root = rootFor('read-address');
    const sourceA = sourceTree('read-address-a', { 'payload.txt': 'from replica zero\n' });
    const sourceB = sourceTree('read-address-b', { 'payload.txt': 'from replica one\n' });
    const client = await connectProcess(binary);
    try {
      const first = await runWorkspace(client, workspaceConfig(workspaceId, sourceA), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:read-a',
      });
      assert.equal(first.replicaId, 0);

      const holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:read-holder',
        prefer: 0,
      });
      let second;
      try {
        second = await runWorkspace(client, workspaceConfig(workspaceId, sourceB), hostFor(root), {
          argv: ['true'],
          sync: 'apply',
          owner: 'session:read-b',
        });
      } finally {
        await holder.release();
      }
      assert.ok(second.replicaId >= 1);

      // Leave a journal on replica 0: it is STALE, but a healthy replica 1 must still be readable.
      const stale = await connectProcess(binary);
      try {
        await openWorkspace(stale, workspaceId, root, true);
        const zero = await acquireClaim(stale, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(stale, []),
          workspaceId,
          root,
          owner: 'session:stale',
          prefer: 0,
        });
        await stale.request('sync.begin', {
          claimId: zero.id,
          baseGeneration: zero.generation,
          policy: { excludes: [] },
          matcherDigest: await compileMatcherDigest(stale, []),
          desiredManifestDigest: `sha256:${'0'.repeat(64)}`,
        });
      } finally {
        stale.close();
      }
      let listed;
      for (let attempt = 0; attempt < 40; attempt += 1) {
        listed = await poolStatus(client, workspaceId, root);
        if (listed?.replicas.find((replica) => replica.replicaId === 0)?.state === 'STALE') break;
        await new Promise((resolve) => setTimeout(resolve, 50));
      }
      assert.ok(listed);
      assert.equal(listed.replicas.find((replica) => replica.replicaId === 0).state, 'STALE');

      const destination = path.join(base, 'read-address.txt');
      const fresh = await connectProcess(binary);
      let downloaded;
      try {
        downloaded = await downloadFile(fresh, {
          workspaceId,
          root,
          path: 'payload.txt',
          dest: destination,
          overwrite: true,
          replicaId: second.replicaId,
        });
      } finally {
        fresh.close();
      }
      assert.equal(fs.readFileSync(destination, 'utf8'), 'from replica one\n');
      assert.equal(downloaded.replicaId, second.replicaId);

      await assert.rejects(downloadFile(client, {
        workspaceId,
        root,
        path: 'payload.txt',
        dest: path.join(base, 'read-address-ambiguous.txt'),
        overwrite: true,
      }), (error) => {
        assert.equal(error.code, 'REPLICA_REQUIRED');
        assert.equal(error.details.replicas.length, 2);
        assert.match(error.message, /pass a replica id/);
        return true;
      });

      const singleId = 'pool-read-single';
      const singleRoot = rootFor('read-single');
      const singleSource = sourceTree('read-single', { 'one.txt': 'only replica\n' });
      await runWorkspace(client, workspaceConfig(singleId, singleSource), hostFor(singleRoot), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:single',
      });
      const singleDest = path.join(base, 'read-single.txt');
      const single = await downloadFile(client, {
        workspaceId: singleId,
        root: singleRoot,
        path: 'one.txt',
        dest: singleDest,
        overwrite: true,
      });
      assert.equal(single.replicaId, 0);
      assert.equal(fs.readFileSync(singleDest, 'utf8'), 'only replica\n');
    } finally {
      client.close();
    }
  });

  test('sync=never claims only existing replicas', { timeout: 90_000 }, async () => {
    const workspaceId = 'pool-never-no-create';
    const root = rootFor('never-no-create');
    const source = sourceTree('never-no-create', { 'file.txt': 'never\n' });
    const client = await connectProcess(binary);
    try {
      await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:never-a',
      });
      const holderZero = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:never-zero',
        prefer: 0,
      });
      let second;
      try {
        second = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
          argv: ['true'],
          sync: 'apply',
          owner: 'session:never-b',
        });
      } finally {
        await holderZero.release();
      }
      const holderZeroAgain = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:never-zero-2',
        prefer: 0,
      });
      const holderOne = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:never-one',
        prefer: second.replicaId,
      });
      try {
        await assert.rejects(runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
          argv: ['true'],
          sync: 'never',
          owner: 'session:never-blocked',
          maxReplicas: 2,
        }), (error) => {
          assert.equal(error.code, 'REPLICA_POOL_EXHAUSTED');
          assert.ok(Array.isArray(error.details.holders));
          return true;
        });
        assert.equal(fs.existsSync(path.join(`${root}.fleet/replicas`, '2')), false);
      } finally {
        await holderOne.release();
        await holderZeroAgain.release();
      }
    } finally {
      client.close();
    }
  });

  test('a background job reports the replica that ran it and that id downloads the result', { timeout: 90_000 }, async () => {
    const workspaceId = 'pool-job-replica';
    const root = rootFor('job-replica');
    const source = sourceTree('job-replica', { 'file.txt': 'job replica\n' });
    const client = await connectProcess(binary);
    try {
      await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:job-a',
      });
      const holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:job-holder',
        prefer: 0,
      });
      let second;
      try {
        second = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
          argv: ['true'],
          sync: 'apply',
          owner: 'session:job-b',
        });
      } finally {
        await holder.release();
      }
      assert.ok(second.replicaId >= 1);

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
      const started = path.join(base, 'job-replica-started');
      const release = path.join(base, 'job-replica-release');
      fs.rmSync(started, { force: true });
      fs.rmSync(release, { force: true });
      try {
        const record = await registry.start({
          config: workspaceConfig(workspaceId, source),
          host: hostFor(root),
          sessionID: 'ses_job_replica',
          argv: ['sh', '-c', 'printf running > "$MARK"; i=0; while [ ! -f "$RELEASE" ] && [ "$i" -lt 400 ]; do i=$((i+1)); sleep 0.05; done; printf job-output > job.txt'],
          env: { MARK: started, RELEASE: release },
          expectedManifestDigest: second.sync.manifestDigest,
          preferReplica: second.replicaId,
          syncPolicy: { excludes: [] },
          owner: 'session:job-replica',
          agentPath: binary,
        });
        assert.equal(record.replicaId, second.replicaId, 'the running record carries the actual replica');
        let completed = record;
        for (let attempt = 0; attempt < 100 && !fs.existsSync(started); attempt += 1) {
          await new Promise((resolve) => setTimeout(resolve, 25));
        }
        assert.equal(fs.existsSync(started), true);
        const running = await registry.status(record.jobId, 'ses_job_replica');
        assert.equal(running.state, 'running');
        assert.equal(running.replicaId, second.replicaId);
        fs.writeFileSync(release, '');
        for (let attempt = 0; attempt < 300; attempt += 1) {
          await new Promise((resolve) => setTimeout(resolve, 50));
          completed = await registry.status(record.jobId, 'ses_job_replica');
          if (['succeeded', 'failed', 'cancelled', 'unknown', 'interrupted'].includes(completed.state)) break;
        }
        assert.equal(completed.state, 'succeeded', completed.error ?? 'job did not finish');
        assert.equal(completed.replicaId, second.replicaId);

        const destination = path.join(base, 'job-replica-result.txt');
        const downloaded = await downloadFile(client, {
          workspaceId,
          root,
          path: 'job.txt',
          dest: destination,
          overwrite: true,
          replicaId: completed.replicaId,
        });
        assert.equal(fs.readFileSync(destination, 'utf8'), 'job-output');
        assert.equal(downloaded.replicaId, second.replicaId);
      } finally {
        await registry.cleanup();
      }
    } finally {
      client.close();
    }
  });

  test('a concurrent list/status probe does not make a free replica look busy', { timeout: 90_000 }, async () => {
    const workspaceId = 'pool-probe-race';
    const root = rootFor('probe-race');
    const source = sourceTree('probe-race', { 'file.txt': 'probe\n' });
    const client = await connectProcess(binary);
    try {
      await openWorkspace(client, workspaceId, root);
      for (let attempt = 0; attempt < 25; attempt += 1) {
        const [claim] = await Promise.all([
          acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
            workspaceId,
            root,
            owner: `session:probe-${attempt}`,
            maxReplicas: 1,
          }),
          poolStatus(client, workspaceId, root),
          status(client, workspaceId, root),
        ]);
        assert.ok(claim, `claim ${attempt} failed under a concurrent probe`);
        await claim.release();
      }
      assert.equal(fs.existsSync(path.join(`${root}.fleet/replicas`, '1')), false);
      const listed = await poolStatus(client, workspaceId, root);
      assert.equal(listed.maxReplicas, 1);
    } finally {
      client.close();
    }
  });

  test('a stable CLI owner keeps sequential affinity and still moves when its replica is held', { timeout: 60_000 }, async () => {
    const workspaceId = 'pool-cli-affinity';
    const root = rootFor('cli-affinity');
    const source = sourceTree('cli-affinity', { 'file.txt': 'affinity\n' });
    const owner = processOwner();
    const client = await connectProcess(binary);
    try {
      const first = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner,
      });
      const second = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner,
      });
      assert.equal(second.replicaId, first.replicaId);

      const holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:held-cli-replica',
        prefer: first.replicaId,
      });
      try {
        const third = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
          argv: ['true'],
          sync: 'apply',
          owner,
        });
        assert.notEqual(third.replicaId, first.replicaId);
      } finally {
        await holder.release();
      }
    } finally {
      client.close();
    }
  });

  test('background sync=never pins the current snapshot while every replica is held', { timeout: 90_000 }, async () => {
    const workspaceId = 'pool-never-background';
    const root = rootFor('never-background');
    const source = sourceTree('never-background', { 'file.txt': 'pinned snapshot\n' });
    const client = await connectProcess(binary);
    try {
      await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:never-bg-a',
      });
      const holdZero = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:never-bg-zero',
        prefer: 0,
      });
      const second = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:never-bg-b',
      });
      const holdOne = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:never-bg-one',
        prefer: second.replicaId,
      });
      const prepared = await prepareBackgroundRun(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'never',
        owner: 'session:never-bg-job',
        maxReplicas: 2,
      });
      try {
        assert.ok(prepared.pin);
        assert.ok(prepared.sync);
        assert.equal(prepared.sync.mode, 'noop');
        assert.ok(prepared.sync.manifestDigest.startsWith('sha256:'));
        assert.ok(fs.existsSync(path.join(state, workspaceId, 'pins', `${prepared.pin.pinId}.json`)));

        await holdOne.release();
        const handle = await startExecCommand(client, {
          workspaceId,
          root,
          argv: ['sh', '-c', 'printf pinned-run\n'],
          expectedManifestDigest: prepared.sync.manifestDigest,
          preferReplica: prepared.sync.replicaId,
          syncPolicy: prepared.syncPolicy,
          owner: 'session:never-bg-job',
          maxReplicas: 2,
        });
        const result = await handle.result;
        assert.equal(result.state, 'succeeded');
        assert.equal(result.manifestDigest, prepared.sync.manifestDigest);
        assert.equal(result.stdout.toString('utf8'), 'pinned-run');
      } finally {
        await unpinManifest(client, { workspaceId, pinId: prepared.pin.pinId });
        await holdOne.release();
        await holdZero.release();
      }
    } finally {
      client.close();
    }
  });

  test('runWorkspace computes the desired digest before claiming a matching replica', { timeout: 60_000 }, async () => {
    const workspaceId = 'pool-digest-match';
    const root = rootFor('digest-match');
    const sourceA = sourceTree('digest-match-a', { 'a.txt': 'manifest a\n' });
    const sourceB = sourceTree('digest-match-b', { 'b.txt': 'manifest b\n' });
    const client = await connectProcess(binary);
    try {
      const first = await runWorkspace(client, workspaceConfig(workspaceId, sourceA), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:digest-a',
      });
      const holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:digest-holder',
        prefer: first.replicaId,
      });
      let second;
      try {
        second = await runWorkspace(client, workspaceConfig(workspaceId, sourceB), hostFor(root), {
          argv: ['true'],
          sync: 'apply',
          owner: 'session:digest-b',
        });
      } finally {
        await holder.release();
      }
      assert.notEqual(second.replicaId, first.replicaId);
      // Without the pre-claim digest, MRU would pick replica 1. The matching manifest is replica 0.
      const matching = await runWorkspace(client, workspaceConfig(workspaceId, sourceA), hostFor(root), {
        argv: ['true'],
        sync: 'apply',
        owner: 'session:digest-c',
      });
      assert.equal(matching.replicaId, first.replicaId);
    } finally {
      client.close();
    }
  });

  test('a lowered maxReplicas still lists and addresses every existing replica', { timeout: 60_000 }, async () => {
    const workspaceId = 'pool-lowered-cap';
    const root = rootFor('lowered-cap');
    const source = sourceTree('lowered-cap', { 'file.txt': 'cap\n' });
    const client = await connectProcess(binary);
    try {
      await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'], sync: 'apply', owner: 'session:cap-a', maxReplicas: 2,
      });
      const holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:cap-holder', prefer: 0, maxReplicas: 2,
      });
      try {
        await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
          argv: ['true'], sync: 'apply', owner: 'session:cap-b', maxReplicas: 2,
        });
      } finally {
        await holder.release();
      }
      const lowered = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:cap-lowered', maxReplicas: 1,
      });
      await lowered.release();
      const listed = await poolStatus(client, workspaceId, root);
      assert.equal(listed.maxReplicas, 1);
      assert.deepEqual(listed.replicas.map((replica) => replica.replicaId).sort(), [0, 1]);
      await assert.rejects(downloadFile(client, {
        workspaceId,
        root,
        path: 'file.txt',
        dest: path.join(base, 'lowered-cap.txt'),
        overwrite: true,
      }), (error) => error.code === 'REPLICA_REQUIRED' && error.details.replicas.length === 2);
      const explicit = await downloadFile(client, {
        workspaceId,
        root,
        path: 'file.txt',
        dest: path.join(base, 'lowered-cap-explicit.txt'),
        overwrite: true,
        replicaId: 1,
      });
      assert.equal(explicit.replicaId, 1);
    } finally {
      client.close();
    }
  });

  test('a corrupt stat cache does not make a derived replica wipe its untracked files', { timeout: 60_000 }, async () => {
    const workspaceId = 'pool-heal-stat';
    const root = rootFor('heal-stat');
    const source = sourceTree('heal-stat', { 'file.txt': 'heal\n' });
    const client = await connectProcess(binary);
    try {
      const first = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'], sync: 'apply', owner: 'session:heal-a', maxReplicas: 2,
      });
      const holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:heal-holder', prefer: first.replicaId, maxReplicas: 2,
      });
      let derived;
      try {
        derived = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
          argv: ['true'], sync: 'apply', owner: 'session:heal-b', maxReplicas: 2,
        });
      } finally {
        await holder.release();
      }
      assert.ok(derived.replicaId >= 1);
      const derivedRoot = `${root}.fleet/replicas/${derived.replicaId}`;
      const statFile = path.join(state, workspaceId, 'replicas', String(derived.replicaId), 'stat.json');
      fs.writeFileSync(path.join(derivedRoot, 'keep.tmp'), 'keep\n');
      fs.writeFileSync(statFile, 'not json');

      const claimed = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:heal-verify',
        prefer: derived.replicaId,
        maxReplicas: 2,
        verify: true,
      });
      try {
        assert.equal(claimed.replicaId, derived.replicaId);
        assert.equal(fs.readFileSync(path.join(derivedRoot, 'keep.tmp'), 'utf8'), 'keep\n');
        assert.equal(JSON.parse(fs.readFileSync(statFile, 'utf8')).manifestDigest, derived.sync.manifestDigest);
      } finally {
        await claimed.release();
      }
    } finally {
      client.close();
    }
  });

  test('claim-time idle eviction removes an idle derived replica and skips a held one', { timeout: 90_000 }, async () => {
    const workspaceId = 'pool-idle-evict';
    const root = rootFor('idle-evict');
    const source = sourceTree('idle-evict', { 'file.txt': 'evict\n' });
    const client = await connectProcess(binary);
    try {
      await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'], sync: 'apply', owner: 'session:evict-a', maxReplicas: 3,
      });
      const holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:evict-holder', prefer: 0, maxReplicas: 3,
      });
      let derived;
      try {
        derived = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
          argv: ['true'], sync: 'apply', owner: 'session:evict-b', maxReplicas: 3,
        });
      } finally {
        await holder.release();
      }
      assert.ok(derived.replicaId >= 1);
      const derivedRoot = `${root}.fleet/replicas/${derived.replicaId}`;
      assert.equal(fs.existsSync(derivedRoot), true);
      await new Promise((resolve) => setTimeout(resolve, 1200));
      const evicted = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:evict-c', maxReplicas: 3, idleMs: 1000,
      });
      try {
        assert.equal(evicted.replicaId, 0);
        assert.equal(fs.existsSync(derivedRoot), false, 'an idle derived replica is evicted at claim time');
      } finally {
        await evicted.release();
      }

      const holdZero = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:held-zero', prefer: 0, maxReplicas: 3,
      });
      let freshDerived;
      try {
        freshDerived = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
          workspaceId, root, owner: 'session:held-derived', maxReplicas: 3,
        });
      } finally {
        await holdZero.release();
      }
      assert.ok(freshDerived.replicaId >= 1);
      // A never-synced root with content is now an unrecorded root, not an idle replica. Commit
      // an empty/Created baseline so the held replica survives the sweep for the intended reason.
      await syncWorkspace(client, {
        workspaceId,
        source,
        root,
        excludes: [],
        mode: 'apply',
        claim: freshDerived,
      });
      const freshRoot = `${root}.fleet/replicas/${freshDerived.replicaId}`;
      fs.writeFileSync(path.join(freshRoot, 'keep.tmp'), 'keep\n');
      await new Promise((resolve) => setTimeout(resolve, 1200));
      const other = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:held-other', maxReplicas: 3, idleMs: 1000,
      });
      try {
        assert.equal(other.replicaId, 0);
        assert.equal(fs.readFileSync(path.join(freshRoot, 'keep.tmp'), 'utf8'), 'keep\n');
      } finally {
        await other.release();
        await freshDerived.release();
      }

      const holdLong = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:long-hold', prefer: freshDerived.replicaId, maxReplicas: 3,
      });
      // Make the metadata stale while the claim is held. Only the release refresh can save it
      // from a sweep with a generous idle threshold; this is robust to a loaded test runner
      // delaying the next claim by more than a second.
      const freshMeta = path.join(
        state, workspaceId, 'replicas', String(freshDerived.replicaId), 'meta.json',
      );
      const stale = JSON.parse(fs.readFileSync(freshMeta, 'utf8'));
      stale.lastUsedAt = 0;
      fs.writeFileSync(freshMeta, JSON.stringify(stale));
      await new Promise((resolve) => setTimeout(resolve, 1200));
      await holdLong.release();
      const afterRelease = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:after-release', maxReplicas: 3, idleMs: 60_000,
      });
      try {
        assert.equal(fs.existsSync(freshRoot), true, 'a just-released replica is not evicted');
      } finally {
        await afterRelease.release();
      }
    } finally {
      client.close();
    }
  });

  test('a claim racing an idle sweep never returns a recreated empty replica', { timeout: 180_000 }, async () => {
    const entries = Array.from({ length: 200000 }, (_, index) => ({
      path: `f-${index}.txt`,
      type: 'file',
      mode: '0644',
      size: 1,
      mtimeMs: 0,
      digest: `sha256:${'a'.repeat(64)}`,
      link: null,
    }));
    const pinnedDigest = manifestDigest(entries);
    const emptyDigest = manifestDigest([]);
    const writeState = (directory, replicaRoot, generation, digest, manifestEntries) => {
      fs.mkdirSync(replicaRoot, { recursive: true });
      fs.mkdirSync(directory, { recursive: true });
      // The eviction gate requires a created origin, a loadable state/manifest and a recorded
      // birth time matching the real root. Write birthNs as raw digits: it is above Number's
      // safe integer range and must not be round-tripped through a JS number.
      const stat = fs.statSync(replicaRoot, { bigint: true });
      if (typeof stat.birthtimeNs !== 'bigint') {
        throw new Error('the sweep-race fixture needs a filesystem that reports a birth time');
      }
      const stateJson = `{"root":${JSON.stringify(replicaRoot)},"generation":${generation},"manifestDigest":${JSON.stringify(digest)},"origin":"created","rootIdentity":{"dev":${stat.dev},"ino":${stat.ino},"birthNs":${stat.birthtimeNs}}}`;
      fs.writeFileSync(path.join(directory, 'state.json'), stateJson);
      fs.writeFileSync(path.join(directory, 'manifest.json'), JSON.stringify({
        entries: manifestEntries,
        digest,
      }));
    };
    const setup = await connectProcess(binary);
    const victimClient = await connectProcess(binary);
    const sweeper = await connectProcess(binary);
    let raced = null;
    const maxAttempts = 3;
    try {
      // The race window is timing-dependent: under load the timer that starts the sweeper can
      // fire after the victim has already claimed the replica. A missed window proves nothing,
      // so retry with a fresh workspace until the victim is observed mid-claim. Never pass a
      // missed window silently.
      for (let attempt = 1; attempt <= maxAttempts && raced === null; attempt += 1) {
        const suffix = attempt === 1 ? '' : `-${attempt}`;
        const workspaceId = `pool-sweep-identity${suffix}`;
        const root = rootFor(`sweep-identity${suffix}`);
        const stateRoot = path.join(state, workspaceId);
        const stateOne = path.join(stateRoot, 'replicas', '1');
        const rootOne = `${root}.fleet/replicas/1`;
        fs.mkdirSync(root, { recursive: true });
        fs.mkdirSync(stateOne, { recursive: true });
        writeState(stateRoot, root, 0, emptyDigest, []);
        await openWorkspace(setup, workspaceId, root);
        await openWorkspace(victimClient, workspaceId, root);
        await openWorkspace(sweeper, workspaceId, root);
        writeState(stateOne, rootOne, 1, pinnedDigest, entries);
        fs.writeFileSync(path.join(stateOne, 'meta.json'), JSON.stringify({
          replicaId: 1,
          root: rootOne,
          createdAt: 1,
          // Idle for the 10 ms sweeper but not for the holder's default 168 h sweep.
          lastUsedAt: Date.now() - 1000,
        }));
        const holder = await acquireClaim(setup, {
          excludes: [],
          matcherDigest: await compileMatcherDigest(setup, []),
          workspaceId, root, owner: 'session:race-holder', prefer: 0, maxReplicas: 2,
        });
        try {
          const beforeVictim = await poolStatus(setup, workspaceId, root);
          assert.ok(
            beforeVictim.replicas.some((replica) => replica.replicaId === 1),
            'the victim candidate must exist before the victim claim starts',
          );
          // Compile both matchers before the victim starts: the sweeper's claim must reach its
          // agent immediately after the race delay, without an extra round trip.
          const victimDigest = await compileMatcherDigest(victimClient, []);
          const sweeperDigest = await compileMatcherDigest(sweeper, []);
          let victimSettled = false;
          const victimRun = acquireClaim(victimClient, {
            excludes: [],
            matcherDigest: victimDigest,
            workspaceId,
            root,
            owner: 'session:race-victim',
            prefer: 1,
            createDerived: false,
            maxReplicas: 2,
            // Large enough that the victim's own claim-start sweep cannot remove the candidate.
            idleMs: 3_600_000,
          }).then((claim) => {
            victimSettled = true;
            return { claim, error: null };
          }, (error) => {
            victimSettled = true;
            return { claim: null, error };
          });
          // 200k entries keep the victim enumerating while the sweeper lands. Start the sweep in
          // the same tick as the victim request: a loaded test runner can delay a timer past the
          // whole claim. If the victim nevertheless wins, retry on a fresh workspace.
          await new Promise((resolve) => setImmediate(resolve));
          if (victimSettled) {
            const settled = await victimRun;
            if (settled.claim !== null) {
              await settled.claim.release();
            } else if (settled.error?.code !== 'REPLICA_POOL_EXHAUSTED') {
              throw settled.error;
            }
            continue;
          }

          const sweepRun = acquireClaim(sweeper, {
            excludes: [],
            matcherDigest: sweeperDigest,
            workspaceId,
            root,
            owner: 'session:race-sweeper',
            createDerived: false,
            maxReplicas: 2,
            idleMs: 10,
          }).then((claim) => ({ claim, error: null }), (error) => ({ claim: null, error }));
          const [victim, swept] = await Promise.all([victimRun, sweepRun]);
          try {
            if (victim.claim !== null) {
              assert.equal(
                victim.claim.manifestDigest,
                pinnedDigest,
                'a claim that raced the sweep must not return a recreated empty replica',
              );
              // The victim won the race; this attempt proves nothing. Retry on a fresh workspace.
              continue;
            }
            assert.equal(victim.error.code, 'REPLICA_POOL_EXHAUSTED');
            assert.equal(swept.claim, null, 'the sweeper must not claim the replica it evicts');
            const after = await poolStatus(setup, workspaceId, root);
            assert.equal(
              after.replicas.some((replica) => replica.replicaId === 1),
              false,
              'the swept candidate must be gone, not recreated empty',
            );
            raced = { attempt };
          } finally {
            if (victim.claim !== null) await victim.claim.release();
            if (swept.claim !== null) await swept.claim.release();
          }
        } finally {
          await holder.release();
        }
      }
    } finally {
      setup.close();
      victimClient.close();
      sweeper.close();
    }
    assert.notEqual(
      raced,
      null,
      `the race window was missed in ${maxAttempts} attempts; the test is invalid`,
    );
  });

  test('a pinned manifest survives store.gc until it is unpinned', { timeout: 60_000 }, async () => {
    const workspaceId = 'pool-pin-gc';
    const root = rootFor('pin-gc');
    const source = sourceTree('pin-gc', { 'file.txt': 'first\n' });
    const client = await connectProcess(binary);
    try {
      const first = await syncWorkspace(client, {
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
      await syncWorkspace(client, {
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
      const fresh = await connectProcess(binary);
      try {
        const protectedRun = await storeGc(fresh, { workspaceId, dryRun: true, minAgeMs: 0 });
        assert.equal(protectedRun.skipped, false);
        assert.equal(fs.existsSync(manifestFile), true);

        assert.equal(await unpinManifest(fresh, { workspaceId, pinId: pin.pinId }), true);
        const releasedRun = await storeGc(fresh, { workspaceId, dryRun: true, minAgeMs: 0 });
        assert.equal(releasedRun.skipped, false);
        assert.equal(
          releasedRun.deletedManifests,
          protectedRun.deletedManifests + 1,
          JSON.stringify({ protectedRun, releasedRun }),
        );
        await storeGc(fresh, { workspaceId, dryRun: false, minAgeMs: 0 });
        assert.equal(fs.existsSync(manifestFile), false);
      } finally {
        fresh.close();
      }
    } finally {
      client.close();
    }
  });

});
