import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, test } from 'node:test';
import { AgentError } from '../../dist/protocol/errors.js';
import { backgroundPinTtlMs, prepareBackgroundRun } from '../../dist/run.js';
import { scanWorkspace } from '../../dist/protocol/workspace.js';
import { compileMatcherAst } from '../../dist/protocol/matcher.js';
import { BackgroundJobs } from '../../dist/plugin/background.js';

function poolClient(calls, { pinError } = {}) {
  const client = {
    info: { capabilities: { 'workspace.replicas': 1, 'workspace.policy': 1, 'workspace.invariant': 1 } },
    request: async (method, params) => {
      calls.push([method, params]);
      if (method === 'policy.compile') return { ast: { version: 1, patterns: [] }, matcherDigest: `sha256:${'0'.repeat(64)}` };
      if (method === 'workspace.open') {
        return { generation: 1, manifestDigest: 'sha256:old', recovery: false, root: '/replica', state: 'READY' };
      }
      if (method === 'replica.claim') {
        return {
          claimId: 'claim-1',
          replicaId: 1,
          root: '/replica',
          generation: 2,
          manifestDigest: 'sha256:old',
          created: false,
          verified: false,
          matcherDigest: `sha256:${'0'.repeat(64)}`,
        };
      }
      if (method === 'store.pin') {
        if (pinError) throw pinError;
        return { pinId: 'pin-1', expiresAt: 5_000_000 };
      }
      if (method === 'replica.release') return { released: true };
      throw new Error(`unexpected ${method}`);
    },
    close() {},
  };
  return client;
}

const source = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-background-source-'));
fs.writeFileSync(path.join(source, 'file.txt'), 'background\n');
const config = {
  name: 'background',
  dir: source,
  hosts: {},
  excludes: [],
  env: {},
  shell: 'bash',
};
const host = { alias: 'node', transport: { kind: 'ssh', ssh: 'u@h', port: 22 }, root: '/replica', tags: [], maxReplicas: 4, replicaIdleHours: 168 };

function summary(manifestDigest = 'sha256:desired') {
  return {
    planDigest: 'sha256:plan',
    planToken: 'fleet-plan-v2:test',
    changes: [],
    needed: [],
    generation: 3,
    manifestDigest,
    replicaId: 1,
    mode: 'noop',
  };
}

describe('background preparation', () => {
  test('claims once, syncs, pins the committed manifest, then releases', async () => {
    const calls = [];
    const client = poolClient(calls);
    const operations = {
      sync: async (_client, options) => {
        calls.push(['sync', options]);
        return summary();
      },
    };
    const result = await prepareBackgroundRun(client, config, host, {
      argv: ['true'],
      sync: 'apply',
      owner: 'session:test',
      maxReplicas: 6,
      idleMs: 3_600_000,
      timeoutMs: 2 * 3_600_000,
    }, operations);
    assert.deepEqual(calls.map(([method]) => method), [
      'policy.compile',
      'workspace.open',
      'replica.claim',
      'sync',
      'store.pin',
      'replica.release',
    ]);
    const claim = calls.find(([method]) => method === 'replica.claim')[1];
    assert.equal(claim.maxReplicas, 6);
    assert.equal(claim.idleMs, 3_600_000);
    const desired = await scanWorkspace(source, compileMatcherAst({ version: 1, patterns: [] }));
    assert.equal(claim.desiredManifestDigest, desired.digest);
    const pin = calls.find(([method]) => method === 'store.pin')[1];
    assert.equal(pin.manifestDigest, 'sha256:desired');
    assert.equal(pin.ttlMs, backgroundPinTtlMs(2 * 3_600_000));
    assert.equal(result.pin.pinId, 'pin-1');
    assert.equal(result.sync.manifestDigest, 'sha256:desired');
  });

  test('a pin failure aborts preparation and still releases the claim', async () => {
    const calls = [];
    const client = poolClient(calls, { pinError: new AgentError('MANIFEST_MISMATCH', 'manifest is not in the store') });
    await assert.rejects(prepareBackgroundRun(client, config, host, {
      argv: ['true'],
      sync: 'apply',
      owner: 'session:test',
    }, {
      sync: async (_client, options) => {
        calls.push(['sync', options]);
        return summary();
      },
    }), /manifest is not in the store/);
    assert.equal(calls.some(([method]) => method === 'store.pin'), true);
    assert.equal(calls.at(-1)[0], 'replica.release');
  });

  test('a plan prepares without a claim or a pin', async () => {
    const calls = [];
    const client = poolClient(calls);
    const result = await prepareBackgroundRun(client, config, host, {
      argv: ['true'],
      sync: 'plan',
      owner: 'session:test',
    }, {
      sync: async () => ({ ...summary(), changes: [{ action: 'update', path: 'a' }] }),
    });
    assert.equal(result.pin, null);
    assert.equal(result.required, true);
    assert.deepEqual(calls, []);
  });

  test('pin ttl covers the effective timeout and caps at seven days', () => {
    assert.equal(backgroundPinTtlMs(undefined), 25 * 3_600_000);
    assert.equal(backgroundPinTtlMs(30 * 60_000), 24 * 3_600_000);
    assert.equal(backgroundPinTtlMs(3 * 24 * 3_600_000), (3 * 24 + 1) * 3_600_000);
    assert.equal(backgroundPinTtlMs(10 * 24 * 3_600_000), 7 * 24 * 3_600_000);
  });
});

describe('background routing', () => {
  function input(extra = {}) {
    return {
      config,
      host: { ...host },
      sessionID: 'ses_test',
      argv: ['true'],
      agentPath: 'fleet-agent',
      ...extra,
    };
  }

  test('an unavailable supervisor unpins before the in-process fallback starts', async () => {
    const calls = [];
    const client = {
      request: async (method, params) => {
        calls.push([method, params]);
        if (method === 'store.unpin') return { released: true };
        throw new Error(`unexpected ${method}`);
      },
      close() {},
    };
    const supervised = { start: async () => null };
    const inProcess = {
      start: async () => {
        calls.push(['inProcess', null]);
        return { jobId: 'job-1', state: 'running' };
      },
    };
    const jobs = new BackgroundJobs({ location: { directory: '/tmp' } }, 'fleet-agent', {
      supervised,
      inProcess,
      connect: async () => client,
    });
    const result = await jobs.start(input({ pinId: 'pin-1', pinExpiresAt: 5_000_000 }));
    assert.equal(result.jobId, 'job-1');
    assert.deepEqual(calls.map(([method]) => method), ['store.unpin', 'inProcess']);
    assert.equal(calls[0][1].pinId, 'pin-1');
  });

  test('a failed unpin is logged and does not change the fallback outcome', async () => {
    const warnings = [];
    const calls = [];
    const client = {
      request: async (method) => {
        calls.push(method);
        if (method === 'store.unpin') throw new Error('store is busy');
        throw new Error(`unexpected ${method}`);
      },
      close() {},
    };
    const supervised = { start: async () => null };
    const inProcess = {
      start: async () => {
        calls.push('inProcess');
        return { jobId: 'job-fallback', state: 'running' };
      },
    };
    const jobs = new BackgroundJobs({ location: { directory: '/tmp' } }, 'fleet-agent', {
      supervised,
      inProcess,
      connect: async () => client,
      warn: (message) => warnings.push(message),
    });
    const result = await jobs.start(input({ pinId: 'pin-failed' }));
    assert.equal(result.jobId, 'job-fallback');
    assert.deepEqual(calls, ['store.unpin', 'inProcess']);
    assert.equal(warnings.length, 1);
    assert.match(warnings[0], /pin-failed/);
    assert.match(warnings[0], /store is busy/);
  });

  test('a supervisor error unpins and does not start an in-process job', async () => {
    const calls = [];
    const client = {
      request: async (method, params) => {
        calls.push([method, params]);
        return { released: true };
      },
      close() {},
    };
    const supervised = { start: async () => { throw new Error('spool unavailable'); } };
    const inProcess = { start: async () => { calls.push(['inProcess', null]); return { jobId: 'unexpected' }; } };
    const jobs = new BackgroundJobs({ location: { directory: '/tmp' } }, 'fleet-agent', {
      supervised,
      inProcess,
      connect: async () => client,
    });
    await assert.rejects(jobs.start(input({ pinId: 'pin-2' })), /spool unavailable/);
    assert.deepEqual(calls.map(([method]) => method), ['store.unpin']);
  });
});
