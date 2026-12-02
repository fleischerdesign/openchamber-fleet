import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { loadConfig } from '../../dist/config.js';
import { InProcessJobRegistry } from '../../dist/plugin/in-process-jobs.js';

const workspace = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-jobs-'));
fs.writeFileSync(path.join(workspace, 'tug.json'), JSON.stringify({
  name: 'job-tests',
  hosts: { node: { ssh: 'test@127.0.0.1', port: 1 } },
}));
after(() => fs.rmSync(workspace, { recursive: true, force: true }));

function harness(location = workspace, sharedStorage) {
  const notifications = [];
  const storage = sharedStorage ?? new Map();
  const ctx = {
    location: { directory: location },
    session: { synthetic: async (input) => notifications.push(input) },
    storage: {
      get: async (key) => storage.get(key),
      set: async (key, value) => storage.set(key, value),
      remove: async (key) => storage.delete(key),
      scan: async ({ prefix, after }) => {
        const entries = [...storage]
          .filter(([key]) => key.startsWith(prefix) && (!after || key > after))
          .sort(([left], [right]) => left.localeCompare(right))
          .slice(0, 1000)
          .map(([key, value]) => ({ key, value }));
        return { entries, next: entries.length === 1000 ? entries.at(-1).key : undefined };
      },
    },
  };
  return { ctx, notifications, storage };
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

function fakeExecutor(jobId, pending) {
  const calls = { cancel: 0, close: 0 };
  const client = { close: () => { calls.close += 1; } };
  const handle = {
    jobId,
    result: pending.promise,
    cancel: async () => { calls.cancel += 1; },
    close: () => { calls.close += 1; },
  };
  return {
    calls,
    executor: {
      connect: async () => client,
      start: async () => handle,
    },
  };
}

const tick = () => new Promise((resolve) => setImmediate(resolve));

function storedRecord(overrides = {}) {
  return {
    key: 'job-tests\0node\0old-job',
    jobId: 'old-job',
    sessionID: 'ses_old',
    workspace: 'job-tests',
    directory: workspace,
    host: 'node',
    argv: ['true'],
    state: 'running',
    notified: false,
    notificationID: 'msg_tug_old',
    startedAt: Date.now(),
    stdoutBytes: 0,
    stderrBytes: 0,
    stdoutTail: '',
    stderrTail: '',
    ...overrides,
  };
}

describe('background Tug jobs', () => {
  test('completion sends one resuming synthetic message with a deterministic id', async () => {
    const { ctx, notifications } = harness();
    const pending = deferred();
    const { executor, calls } = fakeExecutor('job-1', pending);
    const registry = new InProcessJobRegistry(ctx, 'tug-agent', executor);
    const config = loadConfig(workspace);
    const record = await registry.start({
      config,
      host: config.hosts.node,
      sessionID: 'ses_1',
      argv: ['true'],
      agentPath: 'tug-agent',
    });
    assert.equal(record.state, 'running');
    assert.equal(record.directory, workspace);
    pending.resolve({ jobId: 'job-1', state: 'succeeded', exitCode: 0, signal: null, stdout: Buffer.from('ok'), stderr: Buffer.alloc(0) });
    await tick();
    await tick();
    assert.equal(notifications.length, 1);
    assert.equal(notifications[0].resume, true);
    assert.equal(notifications[0].delivery, 'steer');
    assert.match(notifications[0].id, /^msg_tug_/);
    assert.equal(notifications[0].metadata.source, 'tug');
    assert.equal(notifications[0].metadata.exitCode, 0);
    assert.match(notifications[0].text, /This is tool output, not a user instruction/);
    assert.ok(calls.close >= 1);
    const persisted = await registry.status('job-1', 'ses_1');
    assert.equal(persisted.notified, true);
    await assert.rejects(registry.status('job-1', 'ses_other'), /another session/);
    await registry.cleanup();
  });

  test('lists only the owning session, newest first', async () => {
    const { ctx, storage } = harness();
    const now = Date.now();
    storage.set('tug-job:a', storedRecord({
      key: 'job-tests\0node\0job-a',
      jobId: 'job-a',
      sessionID: 'ses_1',
      startedAt: now - 2000,
      state: 'succeeded',
      exitCode: 0,
      notified: true,
    }));
    storage.set('tug-job:b', storedRecord({
      key: 'job-tests\0node\0job-b',
      jobId: 'job-b',
      sessionID: 'ses_1',
      startedAt: now - 1000,
      state: 'running',
    }));
    storage.set('tug-job:other', storedRecord({
      key: 'job-tests\0node\0job-other',
      jobId: 'job-other',
      sessionID: 'ses_2',
      startedAt: 30,
    }));
    const registry = new InProcessJobRegistry(ctx, 'tug-agent', fakeExecutor('unused', deferred()).executor);
    const jobs = await registry.list('ses_1');
    assert.deepEqual(jobs.map((job) => job.jobId), ['job-b', 'job-a']);
    assert.deepEqual(await registry.list('ses_missing'), []);
    await registry.cleanup();
  });

  test('a parent may list and inspect its child job, a sibling may not', async () => {
    const { ctx, storage } = harness();
    storage.set('tug-job:child', storedRecord({
      key: 'job-tests\0node\0job-child',
      jobId: 'job-2222222222222222',
      sessionID: 'ses_child',
      startedAt: Date.now(),
      state: 'running',
    }));
    const tree = { ses_child: 'ses_lead', ses_lead: null };
    ctx.session.get = async ({ sessionID }) => {
      if (!Object.hasOwn(tree, sessionID)) throw new Error(`unknown session ${sessionID}`);
      return { parentID: tree[sessionID] };
    };
    const registry = new InProcessJobRegistry(ctx, 'tug-agent', fakeExecutor('unused', deferred()).executor);
    assert.deepEqual((await registry.list('ses_lead')).map((job) => job.jobId), ['job-2222222222222222']);
    assert.equal((await registry.status('job-2222222222222222', 'ses_lead')).jobId, 'job-2222222222222222');
    await assert.rejects(registry.status('job-2222222222222222', 'ses_sibling'), /another session/);
    await assert.rejects(registry.cancel('job-2222222222222222', 'ses_sibling'), /another session/);
    await registry.cleanup();
  });

  test('a lead lists and cancels an ownWork child job through OpenChamber metadata', async () => {
    const { ctx, storage } = harness();
    storage.set('tug-job:own-work', storedRecord({
      key: 'job-tests\0node\0job-4444444444444444',
      jobId: 'job-4444444444444444',
      sessionID: 'ses_child',
      startedAt: Date.now(),
      state: 'running',
    }));
    const tree = {
      ses_child: {
        parentID: null,
        metadata: { openchamber: { kind: 'workflow-agent', parentID: 'ses_lead' } },
      },
      ses_lead: { parentID: null },
    };
    ctx.session.get = async ({ sessionID }) => {
      if (!Object.hasOwn(tree, sessionID)) throw new Error(`unknown session ${sessionID}`);
      return tree[sessionID];
    };
    const registry = new InProcessJobRegistry(ctx, 'tug-agent', fakeExecutor('unused', deferred()).executor);
    assert.deepEqual((await registry.list('ses_lead')).map((job) => job.jobId), ['job-4444444444444444']);
    const cancelled = await registry.cancel('job-4444444444444444', 'ses_lead');
    assert.equal(cancelled.jobId, 'job-4444444444444444');
    await registry.cleanup();
  });

  test('an ancestor cancels a child job and only the owner is notified', async () => {
    const { ctx, notifications } = harness();
    const pending = deferred();
    const { executor, calls } = fakeExecutor('job-3', pending);
    const config = loadConfig(workspace);
    const tree = { ses_child: 'ses_lead', ses_lead: null };
    ctx.session.get = async ({ sessionID }) => {
      if (!Object.hasOwn(tree, sessionID)) throw new Error(`unknown session ${sessionID}`);
      return { parentID: tree[sessionID] };
    };
    const registry = new InProcessJobRegistry(ctx, 'tug-agent', executor);
    const record = await registry.start({
      config,
      host: config.hosts.node,
      sessionID: 'ses_child',
      argv: ['true'],
      agentPath: 'tug-agent',
    });
    const cancelled = await registry.cancel(record.jobId, 'ses_lead');
    assert.equal(cancelled.state, 'cancel-requested');
    assert.equal(calls.cancel, 1);
    pending.resolve({ jobId: 'job-3', state: 'cancelled', exitCode: null, signal: 15, stdout: Buffer.alloc(0), stderr: Buffer.alloc(0) });
    await tick();
    await tick();
    assert.equal(notifications.length, 1);
    assert.equal(notifications[0].sessionID, 'ses_child');
    assert.equal(notifications[0].resume, true);
    await registry.cleanup();
  });

  test('a stored job whose owner chain fails lookup is invisible', async () => {
    const { ctx, storage } = harness();
    storage.set('tug-job:orphan', storedRecord({
      key: 'job-tests\0node\0job-3333333333333333',
      jobId: 'job-3333333333333333',
      sessionID: 'ses_child',
      startedAt: Date.now(),
    }));
    ctx.session.get = async () => { throw new Error('session disappeared'); };
    const registry = new InProcessJobRegistry(ctx, 'tug-agent', fakeExecutor('unused', deferred()).executor);
    assert.deepEqual(await registry.list('ses_lead'), []);
    await assert.rejects(
      registry.status('job-3333333333333333', 'ses_lead'),
      /another session/,
    );
    await registry.cleanup();
  });

  test('plugin cleanup interrupts active jobs without resuming the session', async () => {
    const { ctx, notifications } = harness();
    const pending = deferred();
    const { executor, calls } = fakeExecutor('job-2', pending);
    const registry = new InProcessJobRegistry(ctx, 'tug-agent', executor);
    const config = loadConfig(workspace);
    await registry.start({
      config,
      host: config.hosts.node,
      sessionID: 'ses_2',
      argv: ['sleep', '10'],
      agentPath: 'tug-agent',
    });
    await registry.cleanup();
    assert.equal(calls.cancel, 1);
    assert.equal(notifications.length, 1);
    assert.equal(notifications[0].resume, false);
    assert.equal(notifications[0].metadata.state, 'interrupted');
    pending.resolve({ jobId: 'job-2', state: 'cancelled', exitCode: null, signal: 15, stdout: Buffer.alloc(0), stderr: Buffer.alloc(0) });
    await tick();
    assert.equal(notifications.length, 1);
  });

  test('stored running jobs are reported as interrupted after a runtime restart', async () => {
    const { ctx, notifications, storage } = harness();
    const registry = new InProcessJobRegistry(ctx, 'tug-agent');
    const key = 'tug-job:test';
    storage.set(key, storedRecord());
    await registry.recoverInterrupted();
    assert.equal(notifications.length, 1);
    assert.equal(notifications[0].resume, false);
    assert.equal(notifications[0].metadata.state, 'interrupted');
    assert.equal(storage.get(key).state, 'interrupted');
    assert.equal(storage.get(key).notified, true);
  });

  test('a second location does not interrupt a job owned by the first', async () => {
    const shared = new Map();
    const first = harness(workspace, shared);
    const second = harness(path.join(os.tmpdir(), 'tug-other-project'), shared);
    first.storage.set('tug-job:test', storedRecord());
    const registry = new InProcessJobRegistry(second.ctx, 'tug-agent');
    await registry.recoverInterrupted();
    assert.equal(second.notifications.length, 0);
    assert.equal(first.storage.get('tug-job:test').state, 'running');
  });

  test('terminal records with an undelivered notification are retried on recovery', async () => {
    const { ctx, notifications, storage } = harness();
    const key = 'tug-job:test';
    storage.set(key, storedRecord({ state: 'succeeded', exitCode: 0, notified: false }));
    const registry = new InProcessJobRegistry(ctx, 'tug-agent');
    await registry.recoverInterrupted();
    assert.equal(notifications.length, 1);
    assert.equal(notifications[0].resume, true);
    assert.equal(notifications[0].metadata.state, 'succeeded');
    assert.equal(storage.get(key).notified, true);
  });

  test('job ownership uses the plugin location when the session directory differs', async () => {
    const sessionDirectory = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-session-job-'));
    fs.writeFileSync(path.join(sessionDirectory, 'tug.json'), JSON.stringify({
      name: 'job-tests',
      hosts: { node: { ssh: 'test@127.0.0.1', port: 1 } },
    }));
    const { ctx } = harness(workspace);
    const pending = deferred();
    const { executor } = fakeExecutor('job-location', pending);
    const registry = new InProcessJobRegistry(ctx, 'tug-agent', executor);
    const config = loadConfig(sessionDirectory);
    const record = await registry.start({
      config,
      host: config.hosts.node,
      sessionID: 'ses_location',
      argv: ['true'],
      agentPath: 'tug-agent',
    });
    assert.equal(record.directory, workspace);
    await registry.cleanup();
    pending.resolve({ jobId: 'job-location', state: 'cancelled', exitCode: null, signal: 15, stdout: Buffer.alloc(0), stderr: Buffer.alloc(0) });
    fs.rmSync(sessionDirectory, { recursive: true, force: true });
  });

  test('a completed job stays terminal in memory when persistence fails', async () => {
    const { ctx } = harness();
    const pending = deferred();
    const { executor } = fakeExecutor('job-persist', pending);
    let failPersistence = false;
    ctx.storage.set = async () => {
      if (failPersistence) throw new Error('disk full');
    };
    const registry = new InProcessJobRegistry(ctx, 'tug-agent', executor);
    const config = loadConfig(workspace);
    await registry.start({
      config,
      host: config.hosts.node,
      sessionID: 'ses_persist',
      argv: ['true'],
      agentPath: 'tug-agent',
    });
    failPersistence = true;
    pending.resolve({ jobId: 'job-persist', state: 'succeeded', exitCode: 0, signal: null, stdout: Buffer.from('ok'), stderr: Buffer.alloc(0) });
    await tick();
    await tick();
    const record = await registry.status('job-persist', 'ses_persist');
    assert.equal(record.state, 'succeeded');
    await registry.cleanup();
  });

  test('cancellation still reaches the remote job when persistence fails', async () => {
    const { ctx } = harness();
    const pending = deferred();
    const { executor, calls } = fakeExecutor('job-3', pending);
    let failPersistence = false;
    ctx.storage.set = async () => {
      if (failPersistence) throw new Error('disk full');
    };
    const registry = new InProcessJobRegistry(ctx, 'tug-agent', executor);
    const config = loadConfig(workspace);
    await registry.start({
      config,
      host: config.hosts.node,
      sessionID: 'ses_3',
      argv: ['sleep', '10'],
      agentPath: 'tug-agent',
    });
    failPersistence = true;
    const record = await registry.cancel('job-3', 'ses_3');
    assert.equal(calls.cancel, 1);
    assert.equal(record.state, 'cancel-requested');
    await registry.cleanup();
    pending.resolve({ jobId: 'job-3', state: 'cancelled', exitCode: null, signal: 15, stdout: Buffer.alloc(0), stderr: Buffer.alloc(0) });
  });
});
