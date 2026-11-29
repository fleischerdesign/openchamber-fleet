import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { compileExcludes } from '../../dist/config.js';
import { AgentError } from '../../dist/v1/errors.js';
import { acquireClaim } from '../../dist/v1/claim.js';
import { prepareBackgroundRun } from '../../dist/run.js';
import {
  connectProcess,
  downloadFile,
  openWorkspace,
  pinManifest,
  poolStatus,
  storeGc,
  syncWorkspace,
  unpinManifest,
} from '../../dist/v1/operations.js';
import { startExecCommand } from '../../dist/v1/operations.js';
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
  return { alias: 'local', ssh: 'local', port: 0, root };
}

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
    const synced = await syncWorkspace(client, matcher, {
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
      await settle();
      const queued = store.readJob(jobId);
      assert.equal(queued.state, 'queued');
      assert.equal(fs.existsSync(pinFile(workspaceId, prepared.pin.pinId)), true);

      await holder.release();
      holder = undefined;
      await new Promise((resolve) => setTimeout(resolve, 1200));
      await core.tick();
      await settle();
      let record = store.readJob(jobId);
      for (let attempt = 0; attempt < 100 && record.state !== 'succeeded'; attempt += 1) {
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
