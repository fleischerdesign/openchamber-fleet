import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { compileExcludes } from '../../dist/config.js';
import { scanWorkspace } from '../../dist/protocol/workspace.js';
import { AgentError } from '../../dist/protocol/errors.js';
import { acquireClaim } from '../../dist/protocol/claim.js';
import { compileMatcherDigest } from '../../dist/protocol/operations.js';
import { prepareBackgroundRun, runWorkspace } from '../../dist/run.js';
import {
  connectProcess,
  downloadFile,
  openWorkspace,
  pinManifest,
  poolStatus,
  storeGc,
  syncWorkspace,
  unpinManifest,
} from '../../dist/protocol/operations.js';
import { startExecCommand } from '../../dist/protocol/operations.js';
import { JobStore } from '../../dist/jobs/store.js';
import { SupervisorCore } from '../../dist/supervisor/core.js';

const binary = process.env.FLEET_AGENT_BIN ?? path.resolve('agent/target/debug/fleet-agent');
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-pin-lifecycle-'));
const agentState = path.join(base, 'agent-state');
process.env.FLEET_AGENT_STATE_DIR = agentState;
fs.mkdirSync(agentState, { recursive: true });
after(() => fs.rmSync(base, { recursive: true, force: true }));

const matcher = compileExcludes([]);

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

function hostFor(root) {
  return { alias: 'local', transport: { kind: 'ssh', ssh: 'local', port: 0 }, root };
}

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

function jobRoot() {
  return fs.mkdtempSync(path.join(base, 'jobs-'));
}

function request(jobId, workspace, root, overrides = {}) {
  return {
    version: 1,
    jobId,
    sessionID: 'ses_pin',
    workspace,
    directory: base,
    host: { alias: 'local', ssh: 'local', port: 22, root },
    argv: ['true'],
    env: {},
    agentPath: binary,
    requestedAt: Date.now(),
    ...overrides,
  };
}

function pinFile(workspaceId, pinId) {
  return path.join(agentState, workspaceId, 'pins', `${pinId}.json`);
}

async function pinnedWorkspace(workspaceId) {
  const source = sourceTree(workspaceId, { 'file.txt': `${workspaceId}\n` });
  const root = rootFor(workspaceId);
  const client = await connectProcess(binary);
  try {
    const synced = await syncWorkspace(client, {
      mode: 'apply',
      workspaceId,
      source,
      root,
      excludes: [],
      owner: 'session:pin',
    });
    const pin = await pinManifest(client, {
      workspaceId,
      manifestDigest: synced.manifestDigest,
      ttlMs: 60_000,
    });
    return { source, root, pin, manifestDigest: synced.manifestDigest };
  } finally {
    client.close();
  }
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 40));

describe('store pin lifecycle on fresh connections', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('gc and unpin work on a connection that never opened the workspace', { timeout: 60_000 }, async () => {
    const workspaceId = 'pin-fresh-connection';
    const { root, pin, manifestDigest } = await pinnedWorkspace(workspaceId);
    const fresh = await connectProcess(binary);
    try {
      assert.equal(fs.existsSync(pinFile(workspaceId, pin.pinId)), true);
      const protectedRun = await storeGc(fresh, { workspaceId, dryRun: true, minAgeMs: 0 });
      assert.equal(protectedRun.skipped, false);
      assert.equal(fs.existsSync(pinFile(workspaceId, pin.pinId)), true);
      assert.equal(await unpinManifest(fresh, { workspaceId, pinId: pin.pinId }), true);
      assert.equal(fs.existsSync(pinFile(workspaceId, pin.pinId)), false);

      const after = await storeGc(fresh, { workspaceId, dryRun: false, minAgeMs: 0 });
      assert.equal(after.skipped, false);
      const reopened = await connectProcess(binary);
      try {
        await openWorkspace(reopened, workspaceId, root, true);
        const listed = await poolStatus(reopened, workspaceId, root);
        assert.ok(listed);
        assert.ok(listed.store.manifests >= 1, JSON.stringify(listed.store));
      } finally {
        reopened.close();
      }
      assert.ok(manifestDigest.startsWith('sha256:'));
    } finally {
      fresh.close();
    }
  });

  test('queued cancellation removes the real pin', { timeout: 60_000 }, async () => {
    const workspaceId = 'pin-cancel';
    const { root, pin, manifestDigest } = await pinnedWorkspace(workspaceId);
    const store = new JobStore(jobRoot());
    store.ensure();
    const core = new SupervisorCore({
      store,
      instance: 'inst',
      startedAt: 1,
      version: 'test',
      maxActive: 0,
      executor: {
        connect: async () => connectProcess(binary),
        start: startExecCommand,
      },
    });
    const jobId = 'job-aaaaaaaaaaaaaaaaaaaaaaaa';
    store.createRequest(request(jobId, workspaceId, root, {
      expectedManifestDigest: manifestDigest,
      pinId: pin.pinId,
      pinExpiresAt: pin.expiresAt,
    }));
    await core.tick();
    assert.equal(store.readJob(jobId).state, 'queued');
    store.writeCancel(jobId);
    await core.tick();
    await settle();
    assert.equal(store.readJob(jobId).state, 'cancelled');
    assert.equal(store.listCancelIds().length, 0);
    assert.equal(fs.existsSync(pinFile(workspaceId, pin.pinId)), false);
  });

  test('shutdown removes the real pin of a queued job', { timeout: 60_000 }, async () => {
    const workspaceId = 'pin-shutdown';
    const { root, pin, manifestDigest } = await pinnedWorkspace(workspaceId);
    const store = new JobStore(jobRoot());
    store.ensure();
    const core = new SupervisorCore({
      store,
      instance: 'inst',
      startedAt: 1,
      version: 'test',
      maxActive: 0,
      executor: {
        connect: async () => connectProcess(binary),
        start: startExecCommand,
      },
    });
    const jobId = 'job-bbbbbbbbbbbbbbbbbbbbbbbb';
    store.createRequest(request(jobId, workspaceId, root, {
      expectedManifestDigest: manifestDigest,
      pinId: pin.pinId,
      pinExpiresAt: pin.expiresAt,
    }));
    await core.tick();
    await core.shutdown(50);
    await settle();
    assert.equal(store.readJob(jobId).state, 'interrupted');
    assert.equal(fs.existsSync(pinFile(workspaceId, pin.pinId)), false);
  });

  test('the retry deadline removes the real pin', { timeout: 60_000 }, async () => {
    const workspaceId = 'pin-deadline';
    const { root, pin, manifestDigest } = await pinnedWorkspace(workspaceId);
    const store = new JobStore(jobRoot());
    store.ensure();
    let now = 1_000_000;
    const core = new SupervisorCore({
      store,
      instance: 'inst',
      startedAt: 1,
      version: 'test',
      now: () => now,
      executor: {
        connect: async () => connectProcess(binary),
        start: async () => {
          throw new AgentError('REPLICA_POOL_EXHAUSTED', 'all replicas claimed (holders: [])', true, { holders: [] });
        },
      },
    });
    const jobId = 'job-cccccccccccccccccccccccc';
    store.createRequest(request(jobId, workspaceId, root, {
      requestedAt: now,
      expectedManifestDigest: manifestDigest,
      pinId: pin.pinId,
      pinExpiresAt: pin.expiresAt,
    }));
    await core.tick();
    await settle();
    assert.equal(store.readJob(jobId).state, 'queued');
    now += 10 * 60 * 1000;
    await core.tick();
    await settle();
    const failed = store.readJob(jobId);
    assert.equal(failed.state, 'failed');
    assert.match(failed.error, /holders/);
    assert.equal(fs.existsSync(pinFile(workspaceId, pin.pinId)), false);
  });
});

describe('background sync=never requeue', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('all replicas held requeues with the pin, then runs on the pinned manifest', { timeout: 60_000 }, async () => {
    const workspaceId = 'pin-never-requeue';
    const { source, root, pin, manifestDigest } = await pinnedWorkspace(workspaceId);
    const client = await connectProcess(binary);
    let holder;
    try {
      await openWorkspace(client, workspaceId, root, true);
      holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:external-holder',
        maxReplicas: 1,
      });
      const prepared = await prepareBackgroundRun(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'never',
        owner: 'session:background-never',
        maxReplicas: 1,
      });
      assert.equal(prepared.sync.manifestDigest, manifestDigest);
      assert.ok(prepared.pin.pinId.startsWith('pin-'));
      await unpinManifest(client, { workspaceId, pinId: pin.pinId });

      const store = new JobStore(jobRoot());
      store.ensure();
      const core = new SupervisorCore({
        store,
        instance: 'inst',
        startedAt: 1,
        version: 'test',
        executor: {
          connect: async () => connectProcess(binary),
          start: startExecCommand,
        },
      });
      const jobId = 'job-dddddddddddddddddddddddd';
      store.createRequest(request(jobId, workspaceId, root, {
        argv: ['sh', '-c', 'printf background-never'],
        expectedManifestDigest: prepared.sync.manifestDigest,
        preferReplica: prepared.sync.replicaId,
        syncPolicy: prepared.syncPolicy,
        pinId: prepared.pin.pinId,
        pinExpiresAt: prepared.pin.expiresAt,
        maxReplicas: 1,
      }));
      await core.tick();
      let queued = store.readJob(jobId);
      for (let attempt = 0; attempt < 400 && queued.state === 'starting'; attempt += 1) {
        await new Promise((resolve) => setTimeout(resolve, 50));
        queued = store.readJob(jobId);
      }
      assert.equal(queued.state, 'queued');
      assert.equal(fs.existsSync(pinFile(workspaceId, prepared.pin.pinId)), true);

      await holder.release();
      holder = undefined;
      await new Promise((resolve) => setTimeout(resolve, 1200));
      await core.tick();
      await settle();
      let record = store.readJob(jobId);
      for (let attempt = 0; attempt < 400 && record.state !== 'succeeded'; attempt += 1) {
        await new Promise((resolve) => setTimeout(resolve, 50));
        record = store.readJob(jobId);
      }
      assert.equal(record.state, 'succeeded', record.error ?? 'job did not run');
      assert.equal(record.manifestDigest, prepared.sync.manifestDigest);
      assert.equal(fs.existsSync(pinFile(workspaceId, prepared.pin.pinId)), false);

      const destination = path.join(base, 'background-never.txt');
      const downloaded = await downloadFile(client, {
        workspaceId,
        root,
        path: 'file.txt',
        dest: destination,
        overwrite: true,
        replicaId: record.replicaId,
      });
      assert.equal(downloaded.replicaId, record.replicaId);
      assert.equal(fs.readFileSync(destination, 'utf8'), `${workspaceId}\n`);
    } finally {
      if (holder !== undefined) await holder.release();
      client.close();
    }
  });
});

describe('background never snapshot materialization', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('the pinned managed set replaces another replica and sweeps untracked files except excluded paths', { timeout: 60_000 }, async () => {
    const workspaceId = 'pin-never-materialize';
    const root = rootFor('never-materialize');
    const sourceA = sourceTree('never-materialize-a', { 'common.txt': 'from A\n', 'only-a.txt': 'A only\n' });
    const sourceB = sourceTree('never-materialize-b', { 'common.txt': 'from B\n', 'only-b.txt': 'B only\n' });
    const client = await connectProcess(binary);
    try {
      const first = await syncWorkspace(client, {
        mode: 'apply', workspaceId, source: sourceA, root, excludes: [], owner: 'session:pin-a',
      });
      const holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:held-a', prefer: 0, maxReplicas: 2,
      });
      let second;
      try {
        second = await syncWorkspace(client, {
          mode: 'apply', workspaceId, source: sourceB, root, excludes: [], owner: 'session:pin-b', maxReplicas: 2,
        });
      } finally {
        await holder.release();
      }
      assert.ok(second.replicaId >= 1);
      const secondRoot = `${root}.fleet/replicas/${second.replicaId}`;
      fs.writeFileSync(path.join(secondRoot, 'keep.tmp'), 'untracked\n');
      fs.writeFileSync(path.join(secondRoot, 'excluded.tmp'), 'excluded\n');

      const holdFirst = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:pin-holder', prefer: first.replicaId, maxReplicas: 2,
      });
      try {
        const prepared = await prepareBackgroundRun(client, workspaceConfig(workspaceId, sourceA), hostFor(root), {
          argv: ['true'],
          sync: 'never',
          owner: 'session:pin-a',
          maxReplicas: 2,
          excludes: ['excluded.tmp'],
        });
        assert.equal(prepared.sync.replicaId, first.replicaId);
        assert.deepEqual(prepared.syncPolicy.excludes, ['excluded.tmp']);

        const store = new JobStore(jobRoot());
        store.ensure();
        const core = new SupervisorCore({
          store,
          instance: 'inst',
          startedAt: 1,
          version: 'test',
          executor: {
            connect: async () => connectProcess(binary),
            start: startExecCommand,
          },
        });
        const jobId = 'job-eeeeeeeeeeeeeeeeeeeeeeee';
        store.createRequest(request(jobId, workspaceId, root, {
          argv: ['true'],
          expectedManifestDigest: prepared.sync.manifestDigest,
          preferReplica: prepared.sync.replicaId,
          syncPolicy: prepared.syncPolicy,
          pinId: prepared.pin.pinId,
          pinExpiresAt: prepared.pin.expiresAt,
          maxReplicas: 2,
        }));
        await core.tick();
        await settle();
        let record = store.readJob(jobId);
        for (let attempt = 0; attempt < 400 && record.state !== 'succeeded'; attempt += 1) {
          await new Promise((resolve) => setTimeout(resolve, 50));
          record = store.readJob(jobId);
        }
        assert.equal(record.state, 'succeeded', record.error ?? 'job did not run');

        assert.equal(fs.readFileSync(path.join(secondRoot, 'common.txt'), 'utf8'), 'from A\n');
        assert.equal(fs.readFileSync(path.join(secondRoot, 'only-a.txt'), 'utf8'), 'A only\n');
        assert.equal(fs.existsSync(path.join(secondRoot, 'only-b.txt')), false);
        // A created replica owns its whole non-excluded area: an untracked path is swept.
        assert.equal(fs.existsSync(path.join(secondRoot, 'keep.tmp')), false);
        assert.equal(fs.readFileSync(path.join(secondRoot, 'excluded.tmp'), 'utf8'), 'excluded\n');
        const listed = await poolStatus(client, workspaceId, root);
        assert.equal(listed.replicas.find((replica) => replica.replicaId === second.replicaId).manifestDigest, prepared.sync.manifestDigest);

        // A later full sync of the pinned source uses replica 1 while replica 0 is still held,
        // refreshes a missing stat baseline, and leaves no ghost from the old managed set.
        const derivedState = path.join(agentState, workspaceId, 'replicas', String(second.replicaId));
        fs.rmSync(path.join(derivedState, 'stat.json'), { force: true });
        const full = await syncWorkspace(client, {
          mode: 'apply', workspaceId, source: sourceA, root, excludes: ['excluded.tmp'], owner: 'session:full', maxReplicas: 2,
        });
        assert.equal(full.replicaId, second.replicaId);
        assert.equal(full.generation, record.generation, 'a matching full sync must not bump the generation');
        assert.equal(JSON.parse(fs.readFileSync(path.join(derivedState, 'stat.json'), 'utf8')).manifestDigest, prepared.sync.manifestDigest);
        assert.equal(fs.existsSync(path.join(secondRoot, 'only-b.txt')), false);
        assert.equal(fs.existsSync(path.join(secondRoot, 'keep.tmp')), false);
      } finally {
        await holdFirst.release();
      }
    } finally {
      client.close();
    }
  });
});

describe('metadata-only adoption and excluded materialization', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('equal content with different source mtimes adopts the pinned manifest without a generation bump', { timeout: 60_000 }, async () => {
    const workspaceId = 'pin-metadata-only';
    const root = rootFor('metadata-only');
    const sourceA = sourceTree('metadata-only-a', { 'a.txt': 'same content\n' });
    const sourceB = sourceTree('metadata-only-b', { 'a.txt': 'same content\n' });
    fs.utimesSync(path.join(sourceA, 'a.txt'), new Date('2020-01-01T00:00:00Z'), new Date('2020-01-01T00:00:00Z'));
    fs.utimesSync(path.join(sourceB, 'a.txt'), new Date('2021-01-01T00:00:00Z'), new Date('2021-01-01T00:00:00Z'));
    const client = await connectProcess(binary);
    try {
      const first = await syncWorkspace(client, {
        mode: 'apply', workspaceId, source: sourceA, root, excludes: [], owner: 'session:meta-a', maxReplicas: 2,
      });
      const holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:meta-holder', prefer: first.replicaId, maxReplicas: 2,
      });
      let second;
      try {
        second = await syncWorkspace(client, {
          mode: 'apply', workspaceId, source: sourceB, root, excludes: [], owner: 'session:meta-b', maxReplicas: 2,
        });
      } finally {
        await holder.release();
      }
      assert.notEqual(first.manifestDigest, second.manifestDigest);
      const secondGeneration = second.generation;

      const holdFirst = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:meta-pin', prefer: first.replicaId, maxReplicas: 2,
      });
      try {
        const prepared = await prepareBackgroundRun(client, workspaceConfig(workspaceId, sourceA), hostFor(root), {
          argv: ['true'], sync: 'never', owner: 'session:meta-a', maxReplicas: 2,
        });
        assert.equal(prepared.sync.manifestDigest, first.manifestDigest);
        const store = new JobStore(jobRoot());
        store.ensure();
        const core = new SupervisorCore({
          store, instance: 'inst', startedAt: 1, version: 'test',
          executor: { connect: async () => connectProcess(binary), start: startExecCommand },
        });
        const jobId = 'job-111111111111111111111111';
        store.createRequest(request(jobId, workspaceId, root, {
          argv: ['true'],
          expectedManifestDigest: prepared.sync.manifestDigest,
          preferReplica: prepared.sync.replicaId,
          syncPolicy: prepared.syncPolicy,
          pinId: prepared.pin.pinId,
          pinExpiresAt: prepared.pin.expiresAt,
          maxReplicas: 2,
        }));
        await core.tick();
        await settle();
        let record = store.readJob(jobId);
        for (let attempt = 0; attempt < 400 && record.state !== 'succeeded'; attempt += 1) {
          await new Promise((resolve) => setTimeout(resolve, 50));
          record = store.readJob(jobId);
        }
        assert.equal(record.state, 'succeeded', record.error ?? 'job did not run');
        assert.equal(record.manifestDigest, first.manifestDigest);
        assert.equal(record.generation, secondGeneration);
        const listed = await poolStatus(client, workspaceId, root);
        assert.equal(listed.replicas.find((replica) => replica.replicaId === second.replicaId).manifestDigest, first.manifestDigest);
        assert.equal(listed.replicas.find((replica) => replica.replicaId === second.replicaId).generation, secondGeneration);

        const full = await syncWorkspace(client, {
          mode: 'apply', workspaceId, source: sourceA, root, excludes: [], owner: 'session:meta-full', maxReplicas: 2,
        });
        assert.equal(full.replicaId, second.replicaId);
        assert.equal(full.changes.length, 0);
        assert.equal(full.generation, secondGeneration);
      } finally {
        await holdFirst.release();
      }
    } finally {
      client.close();
    }
  });

  test('excluded local files stay local and are removed from the materialized manifest', { timeout: 60_000 }, async () => {
    const workspaceId = 'pin-excluded';
    const root = rootFor('excluded');
    const sourceTarget = sourceTree('excluded-target', { 'common.txt': 'common\n', '.env': 'OLD' });
    const sourcePin = sourceTree('excluded-pin', { 'common.txt': 'common\n', '.env': 'PINNED' });
    const client = await connectProcess(binary);
    try {
      const target = await syncWorkspace(client, {
        mode: 'apply', workspaceId, source: sourceTarget, root, excludes: [], owner: 'session:excluded-target', maxReplicas: 2,
      });
      fs.writeFileSync(path.join(root, '.env'), 'LOCAL');
      const holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:excluded-holder', prefer: target.replicaId, maxReplicas: 2,
      });
      let pinned;
      try {
        pinned = await syncWorkspace(client, {
          mode: 'apply', workspaceId, source: sourcePin, root, excludes: [], owner: 'session:excluded-pin', maxReplicas: 2,
        });
      } finally {
        await holder.release();
      }
      assert.ok(pinned.replicaId >= 1);
      const holdPin = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId, root, owner: 'session:excluded-pin', prefer: pinned.replicaId, maxReplicas: 2,
      });
      try {
        const prepared = await prepareBackgroundRun(client, workspaceConfig(workspaceId, sourcePin), hostFor(root), {
          argv: ['cat', '.env'], sync: 'never', owner: 'session:excluded-pin', maxReplicas: 2, excludes: ['.env'],
        });
        assert.equal(prepared.sync.manifestDigest, pinned.manifestDigest);
        assert.deepEqual(prepared.syncPolicy.excludes, ['.env']);
        const filtered = await scanWorkspace(sourcePin, compileExcludes(['.env']));
        assert.notEqual(filtered.digest, pinned.manifestDigest);

        const store = new JobStore(jobRoot());
        store.ensure();
        const core = new SupervisorCore({
          store, instance: 'inst', startedAt: 1, version: 'test',
          executor: { connect: async () => connectProcess(binary), start: startExecCommand },
        });
        const jobId = 'job-222222222222222222222222';
        store.createRequest(request(jobId, workspaceId, root, {
          argv: ['cat', '.env'],
          expectedManifestDigest: prepared.sync.manifestDigest,
          preferReplica: prepared.sync.replicaId,
          syncPolicy: prepared.syncPolicy,
          pinId: prepared.pin.pinId,
          pinExpiresAt: prepared.pin.expiresAt,
          maxReplicas: 2,
        }));
        await core.tick();
        await settle();
        let record = store.readJob(jobId);
        for (let attempt = 0; attempt < 400 && record.state !== 'succeeded'; attempt += 1) {
          await new Promise((resolve) => setTimeout(resolve, 50));
          record = store.readJob(jobId);
        }
        assert.equal(record.state, 'succeeded', record.error ?? 'job did not run');
        assert.equal(record.stdoutTail, 'LOCAL');
        assert.equal(record.manifestDigest, filtered.digest);
        assert.equal(fs.readFileSync(path.join(root, '.env'), 'utf8'), 'LOCAL');
        const listed = await poolStatus(client, workspaceId, root);
        const targetReplica = listed.replicas.find((replica) => replica.replicaId === target.replicaId);
        assert.equal(targetReplica.manifestDigest, filtered.digest);
        assert.equal(JSON.parse(fs.readFileSync(path.join(agentState, workspaceId, 'manifest.json'), 'utf8')).entries.some((entry) => entry.path === '.env'), false);

        const full = await syncWorkspace(client, {
          mode: 'apply', workspaceId, source: sourcePin, root, excludes: ['.env'], owner: 'session:excluded-full', maxReplicas: 2,
        });
        assert.equal(full.replicaId, target.replicaId);
        assert.equal(full.changes.length, 0);
        assert.equal(fs.readFileSync(path.join(root, '.env'), 'utf8'), 'LOCAL');
      } finally {
        await holdPin.release();
      }
    } finally {
      client.close();
    }
  });
});

describe('same-replica and foreground never exclusion', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('a same-replica background never job does not rewrite an excluded local file', { timeout: 60_000 }, async () => {
    const workspaceId = 'pin-same-replica-exclude';
    const root = rootFor('same-replica-exclude');
    const source = sourceTree('same-replica-exclude', { 'common.txt': 'common\n', '.env': 'PINNED' });
    const client = await connectProcess(binary);
    try {
      const synced = await syncWorkspace(client, {
        mode: 'apply', workspaceId, source, root, excludes: [], owner: 'session:same-pin',
      });
      fs.writeFileSync(path.join(root, '.env'), 'LOCAL');
      const prepared = await prepareBackgroundRun(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['cat', '.env'], sync: 'never', owner: 'session:same-pin', excludes: ['.env'],
      });
      assert.equal(prepared.sync.manifestDigest, synced.manifestDigest);
      assert.equal(prepared.sync.replicaId, 0);
      const filtered = await scanWorkspace(source, compileExcludes(['.env']));
      const store = new JobStore(jobRoot());
      store.ensure();
      const core = new SupervisorCore({
        store, instance: 'inst', startedAt: 1, version: 'test',
        executor: { connect: async () => connectProcess(binary), start: startExecCommand },
      });
      const jobId = 'job-333333333333333333333333';
      store.createRequest(request(jobId, workspaceId, root, {
        argv: ['cat', '.env'],
        expectedManifestDigest: prepared.sync.manifestDigest,
        preferReplica: prepared.sync.replicaId,
        syncPolicy: prepared.syncPolicy,
        pinId: prepared.pin.pinId,
        pinExpiresAt: prepared.pin.expiresAt,
      }));
      await core.tick();
      await settle();
      let record = store.readJob(jobId);
      for (let attempt = 0; attempt < 400 && record.state !== 'succeeded'; attempt += 1) {
        await new Promise((resolve) => setTimeout(resolve, 50));
        record = store.readJob(jobId);
      }
      assert.equal(record.state, 'succeeded', record.error ?? 'job did not run');
      assert.equal(record.replicaId, 0);
      assert.equal(record.stdoutTail, 'LOCAL');
      assert.equal(record.manifestDigest, filtered.digest);
      assert.equal(fs.readFileSync(path.join(root, '.env'), 'utf8'), 'LOCAL');
      const manifest = JSON.parse(fs.readFileSync(path.join(agentState, workspaceId, 'manifest.json'), 'utf8'));
      assert.equal(manifest.entries.some((entry) => entry.path === '.env'), false);

      const full = await syncWorkspace(client, {
        mode: 'apply', workspaceId, source, root, excludes: ['.env'], owner: 'session:same-full',
      });
      assert.equal(full.changes.length, 0);
      assert.equal(fs.readFileSync(path.join(root, '.env'), 'utf8'), 'LOCAL');
    } finally {
      client.close();
    }
  });

  test('a foreground never run applies the current policy before exec', { timeout: 60_000 }, async () => {
    const workspaceId = 'pin-foreground-exclude';
    const root = rootFor('foreground-exclude');
    const source = sourceTree('foreground-exclude', { 'common.txt': 'common\n', '.env': 'PINNED' });
    const client = await connectProcess(binary);
    try {
      await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'], sync: 'apply', owner: 'session:fg-seed',
      });
      fs.writeFileSync(path.join(root, '.env'), 'LOCAL');
      const config = { ...workspaceConfig(workspaceId, source), excludes: ['.env'] };
      const result = await runWorkspace(client, config, hostFor(root), {
        argv: ['cat', '.env'], sync: 'never', owner: 'session:fg-never',
      });
      assert.equal(result.state, 'succeeded');
      assert.equal(result.exec.stdout.toString('utf8'), 'LOCAL');
      assert.equal(fs.readFileSync(path.join(root, '.env'), 'utf8'), 'LOCAL');
      const manifest = JSON.parse(fs.readFileSync(path.join(agentState, workspaceId, 'manifest.json'), 'utf8'));
      assert.equal(manifest.entries.some((entry) => entry.path === '.env'), false);
    } finally {
      client.close();
    }
  });

  test('foreground never still runs on a never-synced empty workspace', { timeout: 60_000 }, async () => {
    const workspaceId = 'pin-never-empty';
    const root = rootFor('never-empty');
    const source = sourceTree('never-empty', {});
    const config = { ...workspaceConfig(workspaceId, source), excludes: ['.env'] };
    const client = await connectProcess(binary);
    try {
      const result = await runWorkspace(client, config, hostFor(root), {
        argv: ['sh', '-c', 'printf empty-ok'], sync: 'never', owner: 'session:empty',
      });
      assert.equal(result.state, 'succeeded');
      assert.equal(result.exec.stdout.toString('utf8'), 'empty-ok');
      assert.equal(result.replicaId, 0);
    } finally {
      client.close();
    }
  });
});
