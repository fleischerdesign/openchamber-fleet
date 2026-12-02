import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { JobStore } from '../../dist/jobs/store.js';
import { SupervisorCore } from '../../dist/supervisor/core.js';
import { AgentError } from '../../dist/protocol/errors.js';
import { acquireLock } from '../../dist/supervisor/main.js';
import { currentBootTime } from '../../dist/jobs/health.js';
import { SUPERVISOR_PROTOCOL } from '../../dist/jobs/protocol.js';

const roots = [];
after(() => {
  for (const root of roots) fs.rmSync(root, { recursive: true, force: true });
});

function root() {
  const value = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-supervisor-'));
  roots.push(value);
  return value;
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

function request(jobId, overrides = {}) {
  return {
    version: 1,
    jobId,
    sessionID: 'ses_core',
    workspace: 'core',
    directory: '/tmp',
    host: { alias: 'node', ssh: 'test@127.0.0.1', port: 22, root: '/tmp' },
    argv: ['true'],
    env: {},
    agentPath: 'fleet-agent',
    requestedAt: 100,
    ...overrides,
  };
}

function record(jobId, overrides = {}) {
  return {
    version: 1,
    jobId,
    sessionID: 'ses_core',
    workspace: 'core',
    directory: '/tmp',
    host: { alias: 'node', ssh: 'test@127.0.0.1', port: 22, root: '/tmp' },
    argv: ['true'],
    state: 'running',
    startedAt: 100,
    updatedAt: 100,
    stdoutBytes: 0,
    stderrBytes: 0,
    stdoutTail: '',
    stderrTail: '',
    supervisor: { pid: process.pid, instance: 'old-instance', startedAt: 1, version: 'test' },
    ...overrides,
  };
}

function fakeExecutor(jobId, pending) {
  const calls = { connect: 0, start: 0, cancel: 0, close: 0, clientClose: 0, options: null, requests: [] };
  const client = {
    request: async (method, params) => {
      calls.requests.push([method, params]);
      if (method === 'store.unpin') return { released: true };
      throw new Error(`unexpected ${method}`);
    },
    close: () => { calls.clientClose += 1; },
  };
  const handle = {
    jobId,
    result: pending.promise,
    cancel: async () => { calls.cancel += 1; },
    close: () => { calls.close += 1; },
  };
  return {
    calls,
    executor: {
      connect: async () => { calls.connect += 1; return client; },
      start: async (_client, options) => { calls.start += 1; calls.options = options; return handle; },
    },
  };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 20));

describe('detached supervisor core', () => {
  test('claims a request, runs it, and records the terminal result', async () => {
    const store = new JobStore(root());
    store.ensure();
    const pending = deferred();
    const { calls, executor } = fakeExecutor('remote-1', pending);
    const core = new SupervisorCore({ store, instance: 'inst', startedAt: 1, version: 'test', executor });
    const jobId = 'job-aaaaaaaaaaaaaaaaaaaaaaaa';
    store.createRequest(request(jobId, {
      target: 'scratch',
      expectedManifestDigest: 'sha256:manifest',
      owner: 'session:core',
      preferReplica: 1,
      maxReplicas: 6,
      idleMs: 3_600_000,
      pinId: 'pin-1',
      pinExpiresAt: 5_000_000,
      syncPolicy: { excludes: ['secret/'] },
    }));
    await core.tick();
    await settle();
    assert.equal(calls.start, 1);
    assert.equal(calls.options.expectedManifestDigest, 'sha256:manifest');
    assert.equal(calls.options.owner, 'session:core');
    assert.equal(calls.options.preferReplica, 1);
    assert.equal(calls.options.maxReplicas, 6);
    assert.equal(calls.options.idleMs, 3_600_000);
    assert.deepEqual(calls.options.syncPolicy, { excludes: ['secret/'] });
    assert.equal(calls.options.unmanaged, true);
    assert.deepEqual(
      calls.requests.filter(([method]) => method === 'store.unpin').map(([, params]) => params.pinId),
      ['pin-1'],
    );
    const running = store.readJob(jobId);
    assert.equal(running.state, 'running');
    assert.equal(running.remoteJobId, 'remote-1');
    assert.equal(core.activeCount(), 1);

    pending.resolve({
      jobId: 'remote-1',
      state: 'succeeded',
      exitCode: 0,
      signal: null,
      stdout: Buffer.from('hello'),
      stderr: Buffer.alloc(0),
    });
    await settle();
    const done = store.readJob(jobId);
    assert.equal(done.state, 'succeeded');
    assert.equal(done.exitCode, 0);
    assert.equal(done.stdoutTail, 'hello');
    assert.equal(core.activeCount(), 0);
    assert.ok(calls.close >= 1);
  });

  test('a cancel marker stops a running job and writes the cancelled state', async () => {
    const store = new JobStore(root());
    store.ensure();
    const pending = deferred();
    const { calls, executor } = fakeExecutor('remote-2', pending);
    const core = new SupervisorCore({ store, instance: 'inst', startedAt: 1, version: 'test', executor });
    const jobId = 'job-bbbbbbbbbbbbbbbbbbbbbbbb';
    store.createRequest(request(jobId));
    await core.tick();
    await settle();
    store.writeCancel(jobId);
    await core.tick();
    await settle();
    assert.equal(calls.cancel, 1);
    assert.equal(store.readJob(jobId).state, 'cancel-requested');

    pending.resolve({ jobId: 'remote-2', state: 'cancelled', exitCode: null, signal: 15, stdout: Buffer.alloc(0), stderr: Buffer.alloc(0) });
    await settle();
    assert.equal(store.readJob(jobId).state, 'cancelled');
    assert.equal(store.listCancelIds().length, 0);
  });

  test('recovery interrupts old work but leaves unclaimed requests for the successor', async () => {
    const store = new JobStore(root());
    store.ensure();
    const jobId = 'job-cccccccccccccccccccccccc';
    store.writeJob(record(jobId, { state: 'running', supervisor: { pid: process.pid, instance: 'old', startedAt: 1, version: 'test' } }));
    const pendingId = 'job-dddddddddddddddddddddddd';
    store.createRequest(request(pendingId));
    const claimedId = 'job-eeeeeeeeeeeeeeeeeeeeeeee';
    store.createRequest(request(claimedId));
    store.claimRequest(claimedId);
    const core = new SupervisorCore({ store, instance: 'new', startedAt: 2, version: 'test', executor: fakeExecutor('unused', deferred()).executor });
    await core.recover();
    assert.equal(store.readJob(jobId).state, 'interrupted');
    // An unclaimed request was never acknowledged as started; the draining
    // successor may still process it. A claimed request must not be resumed.
    assert.equal(store.readJob(pendingId), null);
    assert.equal(store.readJob(claimedId).state, 'interrupted');
    assert.deepEqual(store.listRequestIds(), [pendingId]);
    assert.deepEqual(store.listClaimedIds(), []);
  });

  test('lock loss stops claims before a request is taken', async () => {
    const store = new JobStore(root());
    store.ensure();
    const lock = {
      protocol: 2,
      version: 'test',
      instance: 'locked',
      pid: process.pid,
      startedAt: 1,
      bootTime: currentBootTime(),
    };
    assert.equal(store.createLock(lock), true);
    const core = new SupervisorCore({
      store,
      instance: 'locked',
      startedAt: 1,
      version: 'test',
      executor: fakeExecutor('unused', deferred()).executor,
      requireLock: true,
    });
    const jobId = 'job-999999999999999999999999';
    store.createRequest(request(jobId));
    store.releaseLock('locked');
    await core.tick();
    assert.equal(store.readJob(jobId), null);
    assert.deepEqual(store.listRequestIds(), [jobId]);
  });

  test('drain finishes accepted work but never claims a new request', async () => {
    const store = new JobStore(root());
    store.ensure();
    const pending = deferred();
    const { calls, executor } = fakeExecutor('remote-drain', pending);
    const core = new SupervisorCore({ store, instance: 'inst', startedAt: 1, version: 'test', executor });
    const runningId = 'job-111111111111111111111111';
    store.createRequest(request(runningId));
    await core.tick();
    await settle();
    assert.equal(calls.start, 1);
    assert.equal(core.activeCount(), 1);

    core.beginDrain();
    const lateId = 'job-222222222222222222222222';
    store.createRequest(request(lateId));
    await core.tick();
    await settle();
    assert.equal(calls.start, 1, 'a draining supervisor must not start a new request');
    assert.equal(store.readJob(lateId), null);
    assert.deepEqual(store.listRequestIds(), [lateId]);
    assert.equal(core.idle(), false);

    pending.resolve({
      jobId: 'remote-drain',
      state: 'succeeded',
      exitCode: 0,
      signal: null,
      stdout: Buffer.alloc(0),
      stderr: Buffer.alloc(0),
    });
    await settle();
    assert.equal(core.idle(), true);
  });

  test('queues beyond the active limit and starts the next job when a slot frees', async () => {
    const store = new JobStore(root());
    store.ensure();
    const first = deferred();
    const second = deferred();
    let sequence = 0;
    const handles = [fakeExecutor('remote-a', first), fakeExecutor('remote-b', second)];
    const executor = {
      connect: async () => ({ close: () => {} }),
      start: async () => {
        const value = handles[sequence++];
        return value.executor.start();
      },
    };
    const core = new SupervisorCore({ store, instance: 'inst', startedAt: 1, version: 'test', executor, maxActive: 1 });
    store.createRequest(request('job-eeeeeeeeeeeeeeeeeeeeeeee'));
    store.createRequest(request('job-ffffffffffffffffffffffff', { sessionID: 'ses_second' }));
    await core.tick();
    await settle();
    assert.equal(sequence, 1);
    assert.equal(store.readJob('job-ffffffffffffffffffffffff').state, 'queued');

    first.resolve({ jobId: 'remote-a', state: 'succeeded', exitCode: 0, signal: null, stdout: Buffer.alloc(0), stderr: Buffer.alloc(0) });
    await settle();
    await core.tick();
    await settle();
    assert.equal(sequence, 2);
    assert.equal(store.readJob('job-ffffffffffffffffffffffff').state, 'running');
    second.resolve({ jobId: 'remote-b', state: 'succeeded', exitCode: 0, signal: null, stdout: Buffer.alloc(0), stderr: Buffer.alloc(0) });
    await settle();
  });

  test('shutdown cancels active work and leaves an interrupted record', async () => {
    const store = new JobStore(root());
    store.ensure();
    const pending = deferred();
    const { calls, executor } = fakeExecutor('remote-3', pending);
    const core = new SupervisorCore({ store, instance: 'inst', startedAt: 1, version: 'test', executor });
    const jobId = 'job-999999999999999999999999';
    store.createRequest(request(jobId));
    await core.tick();
    for (let attempt = 0; attempt < 50; attempt += 1) {
      if (store.readJob(jobId)?.state === 'running' && core.activeCount() === 1) break;
      await settle();
    }
    assert.equal(core.activeCount(), 1);
    await core.shutdown(50);
    assert.equal(calls.cancel, 1);
    assert.equal(store.readJob(jobId).state, 'interrupted');
    pending.resolve({ jobId: 'remote-3', state: 'succeeded', exitCode: 0, signal: null, stdout: Buffer.alloc(0), stderr: Buffer.alloc(0) });
    await settle();
    assert.equal(store.readJob(jobId).state, 'interrupted');
  });
});

describe('supervisor pool exhaustion retries', () => {
  function exhaustion(message = 'all replicas are claimed') {
    return new AgentError('REPLICA_POOL_EXHAUSTED', `${message} (holders: [{"replicaId":0,"owner":"other"}])`, true, {
      holders: [{ replicaId: 0, owner: 'other' }],
      maxReplicas: 1,
    });
  }

  function requeueHarness({ failures = 2, error = exhaustion(), pin = true, cancelOnStart = false } = {}) {
    const store = new JobStore(root());
    store.ensure();
    const jobId = 'job-aaaaaaaaaaaaaaaaaaaaaaaa';
    let now = 1_000_000;
    const calls = { start: 0, options: null, requests: [], connect: 0 };
    const pending = deferred();
    const client = {
      request: async (method, params) => {
        calls.requests.push([method, params]);
        if (method === 'store.unpin') return { released: true };
        throw new Error(`unexpected ${method}`);
      },
      close() {},
    };
    const handle = {
      jobId: 'remote-requeue',
      result: pending.promise,
      cancel: async () => {},
      close: () => {},
    };
    const executor = {
      connect: async () => { calls.connect += 1; return client; },
      start: async (_client, options) => {
        calls.start += 1;
        calls.options = options;
        if (cancelOnStart && calls.start === 1) store.writeCancel(jobId);
        if (calls.start <= failures) throw error;
        return handle;
      },
    };
    const core = new SupervisorCore({
      store,
      instance: 'inst',
      startedAt: 1,
      version: 'test',
      executor,
      now: () => now,
    });
    store.createRequest(request(jobId, {
      requestedAt: now,
      pinId: pin ? 'pin-requeue' : undefined,
      maxReplicas: 2,
      idleMs: 7_200_000,
    }));
    return {
      store,
      calls,
      core,
      jobId,
      pending,
      advance: (ms) => { now += ms; },
      now: () => now,
    };
  }

  test('retries with backoff and reaches running without a terminal failure', async () => {
    const harness = requeueHarness({ failures: 2 });
    await harness.core.tick();
    await settle();
    assert.equal(harness.calls.start, 1);
    assert.equal(harness.store.readJob(harness.jobId).state, 'queued');
    assert.equal(harness.store.readJob(harness.jobId).requeueCount, 1);
    assert.equal(harness.calls.requests.some(([method]) => method === 'store.unpin'), false);

    harness.advance(999);
    await harness.core.tick();
    await settle();
    assert.equal(harness.calls.start, 1, 'the first backoff has not elapsed');

    harness.advance(1);
    await harness.core.tick();
    await settle();
    assert.equal(harness.calls.start, 2);
    assert.equal(harness.store.readJob(harness.jobId).requeueCount, 2);

    harness.advance(1_999);
    await harness.core.tick();
    await settle();
    assert.equal(harness.calls.start, 2, 'the second backoff has not elapsed');

    harness.advance(1);
    await harness.core.tick();
    await settle();
    assert.equal(harness.calls.start, 3);
    const running = harness.store.readJob(harness.jobId);
    assert.equal(running.state, 'running');
    assert.equal(running.requeueCount, 2);
    assert.equal(harness.calls.options.maxReplicas, 2);
    assert.equal(harness.calls.options.idleMs, 7_200_000);
    assert.deepEqual(
      harness.calls.requests.filter(([method]) => method === 'store.unpin').map(([, params]) => params.pinId),
      ['pin-requeue'],
    );

    harness.pending.resolve({
      jobId: 'remote-requeue',
      state: 'succeeded',
      exitCode: 0,
      signal: null,
      stdout: Buffer.alloc(0),
      stderr: Buffer.alloc(0),
    });
    await settle();
    assert.equal(harness.store.readJob(harness.jobId).state, 'succeeded');
  });

  test('the retry window expires into a failure with the holders text', async () => {
    const harness = requeueHarness({ failures: 99 });
    await harness.core.tick();
    await settle();
    assert.equal(harness.store.readJob(harness.jobId).state, 'queued');
    harness.advance(10 * 60 * 1000);
    await harness.core.tick();
    await settle();
    const failed = harness.store.readJob(harness.jobId);
    assert.equal(failed.state, 'failed');
    assert.equal(typeof failed.endedAt, 'number');
    assert.match(failed.error, /holders/);
    assert.equal(harness.calls.start, 1, 'the deadline must not start another attempt');
    assert.deepEqual(
      harness.calls.requests.filter(([method]) => method === 'store.unpin').map(([, params]) => params.pinId),
      ['pin-requeue'],
    );
  });

  test('cancelling during backoff marks the job cancelled and unpins', async () => {
    const harness = requeueHarness({ failures: 99 });
    await harness.core.tick();
    await settle();
    assert.equal(harness.store.readJob(harness.jobId).state, 'queued');
    harness.store.writeCancel(harness.jobId);
    await harness.core.tick();
    await settle();
    assert.equal(harness.store.readJob(harness.jobId).state, 'cancelled');
    assert.equal(harness.store.listCancelIds().length, 0);
    assert.deepEqual(
      harness.calls.requests.filter(([method]) => method === 'store.unpin').map(([, params]) => params.pinId),
      ['pin-requeue'],
    );
    harness.advance(30_000);
    await harness.core.tick();
    await settle();
    assert.equal(harness.calls.start, 1, 'a cancelled job must not be retried');
  });

  test('cancellation during a start attempt wins over exhaustion', async () => {
    const harness = requeueHarness({ failures: 99, cancelOnStart: true });
    await harness.core.tick();
    await settle();
    const record = harness.store.readJob(harness.jobId);
    assert.equal(record.state, 'cancelled');
    assert.equal(record.requeueCount, undefined);
    assert.equal(harness.store.listCancelIds().length, 0);
    assert.equal(harness.calls.start, 1);
    assert.deepEqual(
      harness.calls.requests.filter(([method]) => method === 'store.unpin').map(([, params]) => params.pinId),
      ['pin-requeue'],
    );
    harness.advance(30_000);
    await harness.core.tick();
    await settle();
    assert.equal(harness.calls.start, 1, 'a cancelled job must never be retried');
  });

  test('other agent errors fail immediately and unpin', async () => {
    const harness = requeueHarness({ failures: 1, error: new AgentError('BLOB_MISSING', 'blob is missing') });
    await harness.core.tick();
    await settle();
    assert.equal(harness.calls.start, 1);
    const failed = harness.store.readJob(harness.jobId);
    assert.equal(failed.state, 'failed');
    assert.match(failed.error, /blob is missing/);
    assert.equal(failed.requeueCount, undefined);
    assert.deepEqual(
      harness.calls.requests.filter(([method]) => method === 'store.unpin').map(([, params]) => params.pinId),
      ['pin-requeue'],
    );
  });
});

describe('supervisor replica-capacity admission', () => {
  function capacityExecutor(startBehavior = async () => {}) {
    const calls = { connect: 0, start: 0, started: [], startedIds: [] };
    const pendings = [];
    const client = {
      request: async (method) => {
        if (method === 'store.unpin') return { released: true };
        throw new Error(`unexpected ${method}`);
      },
      close() {},
    };
    const executor = {
      connect: async () => { calls.connect += 1; return client; },
      start: async (_client, options) => {
        calls.start += 1;
        calls.started.push(options.workspaceId);
        await startBehavior(calls.start, options);
        const pending = deferred();
        pendings.push(pending);
        return {
          jobId: `remote-${calls.start}`,
          result: pending.promise,
          cancel: async () => {},
          close: () => {},
        };
      },
    };
    return { calls, pendings, executor };
  }

  const success = (jobId) => ({
    jobId,
    state: 'succeeded',
    exitCode: 0,
    signal: null,
    stdout: Buffer.alloc(0),
    stderr: Buffer.alloc(0),
  });

  test('holds jobs above maxReplicas without blocking another workspace key', async () => {
    const store = new JobStore(root());
    store.ensure();
    const { calls, pendings, executor } = capacityExecutor();
    const core = new SupervisorCore({ store, instance: 'inst', startedAt: 1, version: 'test', executor });
    const ids = Array.from({ length: 4 }, (_, index) => `job-${index.toString(16).padStart(24, '0')}`);
    for (const jobId of ids) {
      store.createRequest(request(jobId, { workspace: 'a', maxReplicas: 2 }));
    }
    await core.tick();
    await settle();
    assert.equal(calls.connect, 2, 'only maxReplicas jobs on one key may start');
    assert.equal(calls.start, 2);
    assert.equal(core.activeCount(), 2);
    const waiting = store.readJob(ids[2]).waiting;
    assert.equal(waiting.reason, 'replica-capacity');
    assert.equal(typeof waiting.since, 'number');

    pendings[0].resolve(success('remote-1'));
    await settle();
    assert.equal(calls.connect, 3, 'a finished job frees one slot on the same key');
    for (const pending of pendings.slice(1)) pending.resolve(success('remote-x'));
    await settle();
  });

  test('another key starts while one key is at capacity', async () => {
    const store = new JobStore(root());
    store.ensure();
    const { calls, pendings, executor } = capacityExecutor();
    const core = new SupervisorCore({ store, instance: 'inst', startedAt: 1, version: 'test', executor });
    store.createRequest(request('job-100000000000000000000000', { workspace: 'a', maxReplicas: 1 }));
    store.createRequest(request('job-200000000000000000000000', { workspace: 'a', maxReplicas: 1 }));
    store.createRequest(request('job-300000000000000000000000', { workspace: 'b', maxReplicas: 1 }));
    await core.tick();
    await settle();
    assert.equal(calls.connect, 2);
    assert.deepEqual([...calls.started].sort(), ['a', 'b']);
    for (const pending of pendings) pending.resolve(success('remote-x'));
    await settle();
  });

  test('a job queued behind the global cap keeps a fresh admission window', async () => {
    const store = new JobStore(root());
    store.ensure();
    let now = 1_000_000;
    const { calls, pendings, executor } = capacityExecutor();
    const core = new SupervisorCore({
      store,
      instance: 'inst',
      startedAt: 1,
      version: 'test',
      executor,
      now: () => now,
      maxActive: 2,
    });
    const first = 'job-710000000000000000000000';
    const second = 'job-720000000000000000000000';
    const blockedFirst = 'job-730000000000000000000000';
    const blockedSecond = 'job-740000000000000000000000';
    store.createRequest(request(first, { workspace: 'a', maxReplicas: 2, requestedAt: now }));
    store.createRequest(request(second, { workspace: 'c', maxReplicas: 2, requestedAt: now }));
    store.createRequest(request(blockedFirst, { workspace: 'b', maxReplicas: 1, requestedAt: now }));
    store.createRequest(request(blockedSecond, { workspace: 'b', maxReplicas: 1, requestedAt: now }));
    await core.tick();
    await settle();
    assert.equal(calls.start, 2, 'the global cap holds both b jobs');
    assert.equal(store.readJob(blockedFirst).state, 'queued');
    assert.equal(store.readJob(blockedSecond).state, 'queued');

    // Well past the admission window, but neither b job has been attempted yet.
    now += 10 * 60 * 1000 + 1_000;
    pendings[0].resolve(success('remote-a'));
    await settle();
    assert.equal(calls.start, 3, 'the first b job starts in the freed slot');
    assert.equal(store.readJob(blockedFirst).state, 'running');

    pendings[1].resolve(success('remote-c'));
    await settle();
    const waiting = store.readJob(blockedSecond);
    assert.equal(waiting.state, 'queued', 'a queued b job must not inherit the request age');
    assert.equal(waiting.waiting.reason, 'replica-capacity');
    assert.equal(waiting.waiting.since, now);

    pendings[2].resolve(success('remote-b'));
    await settle();
    assert.equal(calls.start, 4, 'the second b job starts once the key frees');
    assert.equal(store.readJob(blockedSecond).state, 'running');

    pendings[3].resolve(success('remote-b2'));
    await settle();
    assert.equal(store.readJob(blockedSecond).state, 'succeeded');
  });

  test('a reason change from pool exhaustion to capacity does not restart the window', async () => {
    const store = new JobStore(root());
    store.ensure();
    let now = 1_000_000;
    const exhaustion = new AgentError('REPLICA_POOL_EXHAUSTED', 'all replicas are claimed', true, {
      holders: [{ replicaId: 0, owner: 'other' }],
      maxReplicas: 1,
    });
    const { pendings, executor } = capacityExecutor(async (_call, options) => {
      if (options.owner === 'fail') throw exhaustion;
    });
    const core = new SupervisorCore({
      store,
      instance: 'inst',
      startedAt: 1,
      version: 'test',
      executor,
      now: () => now,
    });
    const failingId = 'job-500000000000000000000000';
    const runningId = 'job-600000000000000000000000';
    store.createRequest(request(failingId, {
      workspace: 'flip',
      owner: 'fail',
      maxReplicas: 1,
      requestedAt: now,
    }));
    store.createRequest(request(runningId, {
      workspace: 'flip',
      owner: 'run',
      maxReplicas: 1,
      requestedAt: now,
    }));
    await core.tick();
    await settle();
    // The failing job carries a pool-exhausted wait; the other job is now active on the key.
    const exhausted = store.readJob(failingId);
    assert.equal(exhausted.state, 'queued');
    assert.equal(exhausted.waiting.reason, 'pool-exhausted');
    assert.equal(exhausted.waiting.since, now);
    assert.equal(store.readJob(runningId).state, 'running');

    now += 1_000;
    await core.tick();
    await settle();
    const blocked = store.readJob(failingId);
    assert.equal(blocked.state, 'queued');
    assert.equal(blocked.waiting.reason, 'replica-capacity');
    assert.equal(blocked.waiting.since, 1_000_000, 'the wait restarted at the reason change');

    // Exactly the original ten-minute window: a reset to the capacity reason would still be 1 s
    // short and leave the job queued.
    now = 1_600_000;
    await core.tick();
    await settle();
    assert.equal(store.readJob(failingId).state, 'failed');
    for (const pending of pendings) pending.resolve(success('remote-flip'));
    await settle();
  });

  test('the retry window starts at the first attempt, not requestedAt', async () => {
    const store = new JobStore(root());
    store.ensure();
    let now = 1_000_000;
    let failing = true;
    const exhaustion = () => new AgentError('REPLICA_POOL_EXHAUSTED', 'all replicas are claimed', true, {
      holders: [{ replicaId: 0, owner: 'other' }],
      maxReplicas: 1,
    });
    const { calls, pendings, executor } = capacityExecutor(async () => {
      if (failing) throw exhaustion();
    });
    const core = new SupervisorCore({
      store,
      instance: 'inst',
      startedAt: 1,
      version: 'test',
      executor,
      now: () => now,
    });
    const jobId = 'job-400000000000000000000000';
    // Requested long before the first attempt: a requestedAt-based window would already have expired.
    store.createRequest(request(jobId, { requestedAt: 100, maxReplicas: 1 }));
    await core.tick();
    await settle();
    assert.equal(calls.start, 1);
    assert.equal(store.readJob(jobId).state, 'queued');
    assert.equal(store.readJob(jobId).waiting.reason, 'pool-exhausted');

    now += 2_000;
    await core.tick();
    await settle();
    assert.equal(calls.start, 2, 'the retry window runs from the first attempt');

    failing = false;
    now += 4_000;
    await core.tick();
    await settle();
    assert.equal(store.readJob(jobId).state, 'running');
    pendings[pendings.length - 1].resolve(success('remote-final'));
    await settle();
  });
});

describe('supervisor protocol coexistence', () => {
  function lock(protocol, pid) {
    return {
      protocol,
      version: 'test',
      instance: `instance-${protocol}-${pid}`,
      pid,
      startedAt: 1,
      bootTime: currentBootTime(),
    };
  }

  test('a dead protocol-1 lock is cleared and replaced by the current protocol', () => {
    const store = new JobStore(root());
    store.ensure();
    const old = lock(1, 2_147_483_647);
    assert.equal(store.createLock(old), true);
    assert.equal(acquireLock(store, lock(SUPERVISOR_PROTOCOL, process.pid), Date.now()), true);
    assert.equal(store.readLock().protocol, SUPERVISOR_PROTOCOL);
  });

  test('a live protocol-1 lock is left in place', () => {
    const store = new JobStore(root());
    store.ensure();
    const old = lock(1, process.pid);
    assert.equal(store.createLock(old), true);
    assert.equal(acquireLock(store, lock(SUPERVISOR_PROTOCOL, process.pid), Date.now()), false);
    assert.equal(store.readLock().protocol, 1);
  });
});
