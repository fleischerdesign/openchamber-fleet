import crypto from 'node:crypto';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { AgentError } from '../../dist/protocol/errors.js';
import { compileMatcherDigest, connectProcess, openWorkspace, recoverWorkspace } from '../../dist/protocol/operations.js';

const binary = process.env.TUG_AGENT_BIN ?? path.resolve('agent/target/debug/tug-agent');
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-v1-fail-'));
const state = path.join(base, 'state');
const root = path.join(base, 'replica');
process.env.TUG_AGENT_STATE_DIR = state;
fs.mkdirSync(state, { recursive: true });
after(() => fs.rmSync(base, { recursive: true, force: true }));

async function claim(client, operationId, workspaceId = 'fail-demo', extra = {}) {
  const matcherDigest = await compileMatcherDigest(client, []);
  return client.request('replica.claim', {
    workspaceId,
    operationId,
    excludes: [],
    matcherDigest,
    ...extra,
  });
}

/** Release a claim before closing; a later test on the same workspace must not race the exit. */
async function release(client, claimId) {
  if (claimId === undefined) return;
  await client.request('replica.release', { claimId });
}

/** Poll until a claim is granted, so death-release is proven without a fixed sleep. */
async function claimUntilGranted(client, operationId, workspaceId, extra, timeoutMs = 5_000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    try {
      return await claim(client, operationId, workspaceId, extra);
    } catch (error) {
      if (!(error instanceof AgentError) || error.code !== 'REPLICA_POOL_EXHAUSTED' || Date.now() >= deadline) {
        throw error;
      }
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  }
}

describe('two controllers (WS-03)', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('the second claim is refused and released when the first connection dies', async () => {
    const first = await connectProcess(binary);
    const second = await connectProcess(binary);
    try {
      await openWorkspace(first, 'fail-demo', root, true);
      await openWorkspace(second, 'fail-demo', root, true);
      await claim(first, 'op-first', 'fail-demo', { maxReplicas: 1 });
      await assert.rejects(claim(second, 'op-second', 'fail-demo', { maxReplicas: 1 }), (error) => error instanceof AgentError && error.code === 'REPLICA_POOL_EXHAUSTED');

      first.close();
      const granted = await claimUntilGranted(second, 'op-second', 'fail-demo', { maxReplicas: 1 });
      assert.ok(granted.claimId);
      await release(second, granted.claimId);
    } finally {
      second.close();
      first.close();
    }
  });
});

describe('recovery after a dead controller (FAIL-01)', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('an unfinished transaction is reported and can be aborted after a restart', async () => {
    const first = await connectProcess(binary);
    const workspace = await openWorkspace(first, 'fail-demo', root, true);
    const crashLease = await claim(first, 'op-crash');
    const matcherDigest = await compileMatcherDigest(first, []);
    const begin = await first.request('sync.begin', {
      workspaceId: 'fail-demo',
      claimId: crashLease.claimId,
      baseGeneration: workspace.generation,
      policy: { excludes: [] },
      matcherDigest,
    });
    await first.request('sync.entries', {
      txnId: begin.txnId,
      entries: [{ path: 'x.txt', type: 'file', mode: '0644', size: 1, mtimeMs: 0 }],
    });
    await first.request('sync.plan', { txnId: begin.txnId });
    first.close();
    await new Promise((resolve) => setTimeout(resolve, 500));

    const second = await connectProcess(binary);
    try {
      const reopened = await openWorkspace(second, 'fail-demo', root, true);
      assert.equal(reopened.recovery, true);
      await assert.rejects(claim(second, 'op-after', 'fail-demo', { prefer: 0, maxReplicas: 1, createDerived: false }), (error) => error instanceof AgentError && error.code === 'RECOVERY_REQUIRED');

      const inspected = await second.request('sync.inspect', { workspaceId: 'fail-demo' });
      assert.equal(inspected.state, 'RECOVERY');
      assert.equal(inspected.txnId, begin.txnId);

      const recoveryLease = await second.request('workspace.lease', { workspaceId: 'fail-demo', operationId: 'op-recover', ttlMs: 60_000, recovery: true, txnId: begin.txnId });
      await second.request('sync.abort', { txnId: begin.txnId, leaseId: recoveryLease.leaseId });
      await second.request('workspace.release', { leaseId: recoveryLease.leaseId });
      const status = await second.request('workspace.status', { workspaceId: 'fail-demo' });
      assert.equal(status.recovery, false);
      assert.equal(status.generation, workspace.generation);
      const after = await claim(second, 'op-after', 'fail-demo', { prefer: 0, maxReplicas: 1, createDerived: false });
      assert.ok(after.claimId);
      await release(second, after.claimId);
    } finally {
      second.close();
    }
  });
});

describe('refusals (SYNC-06, SYNC-07, WS-04)', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('a commit with the wrong plan digest is refused', async () => {
    const client = await connectProcess(binary);
    try {
      const workspace = await openWorkspace(client, 'fail-demo', root, true);
      const planLease = await claim(client, 'op-plan');
      const matcherDigest = await compileMatcherDigest(client, []);
      const begin = await client.request('sync.begin', { workspaceId: 'fail-demo', claimId: planLease.claimId, baseGeneration: workspace.generation, policy: { excludes: [] }, matcherDigest });
      await client.request('sync.entries', { txnId: begin.txnId, entries: [] });
      await client.request('sync.plan', { txnId: begin.txnId });
      await assert.rejects(
        client.request('sync.commit', { txnId: begin.txnId, claimId: planLease.claimId, planDigest: 'sha256:' + '0'.repeat(64) }),
        (error) => error instanceof AgentError && error.code === 'PLAN_MISMATCH',
      );
      await client.request('sync.abort', { txnId: begin.txnId, claimId: planLease.claimId });
      await release(client, planLease.claimId);
    } finally {
      client.close();
    }
  });

  test('a blob whose bytes do not match its digest is refused', async () => {
    const client = await connectProcess(binary);
    try {
      const workspace = await openWorkspace(client, 'fail-demo', root, true);
      const blobLease = await claim(client, 'op-blob');
      const matcherDigest = await compileMatcherDigest(client, []);
      const digest = 'sha256:' + '1'.repeat(64);
      const begin = await client.request('sync.begin', { workspaceId: 'fail-demo', claimId: blobLease.claimId, baseGeneration: workspace.generation, policy: { excludes: [] }, matcherDigest });
      await client.request('sync.entries', {
        txnId: begin.txnId,
        entries: [{ path: 'blob.txt', type: 'file', mode: '0644', size: 3, mtimeMs: 0, digest }],
      });
      await client.request('sync.plan', { txnId: begin.txnId });
      const put = await client.request('blob.put', { txnId: begin.txnId, digest, size: 3 });
      await assert.rejects(client.upload(put.streamId, Buffer.from('abc')), (error) => error instanceof AgentError && error.code === 'BLOB_CORRUPT');
      await client.request('sync.abort', { txnId: begin.txnId, claimId: blobLease.claimId });
      await release(client, blobLease.claimId);
    } finally {
      client.close();
    }
  });

  test('exec refuses an unexpected generation', async () => {
    const client = await connectProcess(binary);
    try {
      await openWorkspace(client, 'fail-demo', root, true);
      const genLease = await claim(client, 'op-gen');
      await assert.rejects(
        client.request('exec.start', {
          workspaceId: 'fail-demo',
          claimId: genLease.claimId,
          expectedGeneration: 999,
          argv: ['true'],
        }),
        (error) => error instanceof AgentError && error.code === 'GENERATION_MISMATCH',
      );
      await release(client, genLease.claimId);
    } finally {
      client.close();
    }
  });
});

async function stageTransaction(client, workspaceId, rootDir, content) {
  const workspace = await openWorkspace(client, workspaceId, rootDir, true);
  const granted = await claim(client, `op-${workspaceId}`, workspaceId);
  const lease = granted.claimId;
  const matcherDigest = await compileMatcherDigest(client, []);
  const begin = await client.request('sync.begin', {
    workspaceId,
    claimId: lease,
    baseGeneration: workspace.generation,
    policy: { excludes: [] },
    matcherDigest,
  });
  const digest = `sha256:${crypto.createHash('sha256').update(content).digest('hex')}`;
  await client.request('sync.entries', {
    txnId: begin.txnId,
    entries: [{ path: 'file.txt', type: 'file', mode: '0644', size: content.length, mtimeMs: 0, digest }],
  });
  await client.request('sync.plan', { txnId: begin.txnId });
  const put = await client.request('blob.put', { txnId: begin.txnId, digest, size: content.length });
  await client.upload(put.streamId, content);
  return { txnId: begin.txnId, lease };
}

describe('crash during apply (SYNC-08)', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('a killed agent leaves RECOVERY and a forward recovery commits', async () => {
    const crashRoot = path.join(base, 'crash-replica');
    const content = Buffer.from('crash payload');
    process.env.TUG_AGENT_FAULT = 'crash:applying';
    let first;
    let txnId;
    let lease;
    try {
      first = await connectProcess(binary);
      ({ txnId, lease } = await stageTransaction(first, 'fail-crash', crashRoot, content));
      const plan = await first.request('sync.inspect', { workspaceId: 'fail-crash' });
      await assert.rejects(first.request('sync.commit', { txnId, claimId: lease, planDigest: plan.planDigest }));
    } finally {
      first?.close();
      delete process.env.TUG_AGENT_FAULT;
    }
    await new Promise((resolve) => setTimeout(resolve, 200));

    const second = await connectProcess(binary);
    try {
      const reopened = await openWorkspace(second, 'fail-crash', crashRoot, true);
      assert.equal(reopened.recovery, true);
      const inspected = await second.request('sync.inspect', { workspaceId: 'fail-crash' });
      assert.equal(inspected.state, 'RECOVERY');
      assert.equal(inspected.phase, 'applying');
      await assert.rejects(
        claim(second, 'op-after', 'fail-crash', { prefer: 0, maxReplicas: 1, createDerived: false }),
        (error) => error instanceof AgentError && error.code === 'RECOVERY_REQUIRED',
      );
      const recoveryLease = await second.request('workspace.lease', { workspaceId: 'fail-crash', operationId: 'op-crash-recover', ttlMs: 60_000, recovery: true, txnId });
      await assert.rejects(
        second.request('sync.abort', { txnId, leaseId: recoveryLease.leaseId }),
        (error) => error instanceof AgentError && error.code === 'RECOVERY_REQUIRED',
      );
      await second.request('workspace.release', { leaseId: recoveryLease.leaseId });
      const resumed = await recoverWorkspace(second, 'fail-crash', crashRoot, 'recover');
      assert.equal(resumed.generation, 1);
      assert.equal(resumed.recovered, true);
      assert.equal(fs.readFileSync(path.join(crashRoot, 'file.txt'), 'utf8'), 'crash payload');
      const after = await claim(second, 'op-after', 'fail-crash', { prefer: 0, maxReplicas: 1, createDerived: false });
      assert.ok(after.claimId);
    } finally {
      second.close();
    }
  });
});

describe('disk full during apply', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('a simulated ENOSPC leaves RECOVERY and recovers forward', async () => {
    const fullRoot = path.join(base, 'full-replica');
    const content = Buffer.from('full payload');
    process.env.TUG_AGENT_FAULT = 'disk-full:applying';
    let first;
    let txnId;
    let lease;
    try {
      first = await connectProcess(binary);
      ({ txnId, lease } = await stageTransaction(first, 'fail-full', fullRoot, content));
      const plan = await first.request('sync.inspect', { workspaceId: 'fail-full' });
      await assert.rejects(
        first.request('sync.commit', { txnId, claimId: lease, planDigest: plan.planDigest }),
        (error) => error instanceof AgentError && error.code === 'DISK_FULL',
      );
    } finally {
      first?.close();
      delete process.env.TUG_AGENT_FAULT;
    }
    await new Promise((resolve) => setTimeout(resolve, 150));

    const second = await connectProcess(binary);
    try {
      const reopened = await openWorkspace(second, 'fail-full', fullRoot, true);
      assert.equal(reopened.recovery, true);
      const resumed = await recoverWorkspace(second, 'fail-full', fullRoot, 'recover');
      assert.equal(resumed.generation, 1);
      assert.equal(fs.readFileSync(path.join(fullRoot, 'file.txt'), 'utf8'), 'full payload');
    } finally {
      second.close();
    }
  });
});
