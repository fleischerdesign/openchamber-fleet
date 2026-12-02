/** Protocol 1.3 has one managed-sync contract; every removed 1.2 field is refused. */
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { after, describe, test } from 'node:test';
import {
  compileMatcherDigest,
  connectProcess,
  openWorkspace,
} from '../../dist/protocol/operations.js';
import { encodeControl, FrameDecoder } from '../../dist/protocol/frame.js';

const binary = process.env.FLEET_AGENT_BIN ?? path.resolve('agent/target/debug/fleet-agent');
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-clean-break-'));
process.env.FLEET_AGENT_STATE_DIR = path.join(base, 'state');
fs.mkdirSync(process.env.FLEET_AGENT_STATE_DIR, { recursive: true });
after(() => fs.rmSync(base, { recursive: true, force: true }));

async function raceWithTimeout(promise, ms, message) {
  let timer;
  try {
    return await Promise.race([
      promise,
      new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(message)), ms); }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

describe('protocol 1.3 clean break', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('handshake reports 1.3 and the one-contract capabilities', async () => {
    const client = await connectProcess(binary);
    try {
      assert.equal(client.info.protocol.major, 1);
      assert.equal(client.info.protocol.minor, 3);
      for (const name of ['workspace.replicas@1', 'workspace.policy@1', 'workspace.invariant@1']) {
        assert.equal(client.info.capabilities[name] ?? client.info.capabilities[name.split('@')[0]], 1, name);
      }
    } finally {
      client.close();
    }
  });

  test('minor 3 is pinned exactly: minor 2 and minor 4 are refused and close', { timeout: 30_000 }, async () => {
    for (const minor of [2, 4]) {
      const child = spawn(binary, ['stdio'], { env: process.env });
      try {
        const decoder = new FrameDecoder();
        let settleError;
        const errorSeen = new Promise((resolve) => { settleError = resolve; });
        // Attach before the write: the agent may exit before the assertion resumes.
        const exited = once(child, 'exit');
        child.stdout.on('data', (chunk) => {
          for (const frame of decoder.feed(chunk)) {
            if (frame.kind !== 1) continue;
            const message = JSON.parse(frame.payload.toString('utf8'));
            if (message.error) settleError(message.error);
          }
        });
        child.stdin.write(encodeControl({
          jsonrpc: '2.0',
          id: '1',
          method: 'session.initialize',
          params: {
            protocol: { major: 1, minor },
            client: { name: 'clean-break', version: 'test', instance: 'test' },
            capabilities: [],
          },
        }));
        const error = await raceWithTimeout(errorSeen, 5_000, `minor ${minor} did not answer`);
        assert.equal(error.code, 'UNSUPPORTED_PROTOCOL', `minor ${minor}`);
        await raceWithTimeout(exited, 5_000, `minor ${minor} did not close`);
      } finally {
        // A failed assertion must not leak a live agent into the test process.
        try { child.stdin.destroy(); } catch { /* already closed */ }
        try { child.kill('SIGKILL'); } catch { /* already gone */ }
      }
    }
  });

  test('removed claim and transaction fields are refused without a fallback', { timeout: 60_000 }, async () => {
    const root = path.join(base, 'root');
    const client = await connectProcess(binary);
    try {
      await openWorkspace(client, 'clean-break', root, true);
      const matcherDigest = await compileMatcherDigest(client, []);
      const missing = await client.request('replica.claim', {
        workspaceId: 'clean-break',
        operationId: 'missing',
      }).catch((error) => error);
      assert.equal(missing.code, 'INVALID_REQUEST');

      for (const removed of [
        { contract: 'invariant' },
        { leaseId: 'x' },
        { preserve: ['a'] },
        { deleteManaged: false },
        { policy: { preserve: ['a'] } },
        { policy: { excludes: [], preserve: ['a'] } },
        { policy: { excludes: [], contract: 'invariant' } },
        { policy: { excludes: [], leaseId: 'x' } },
        { policy: { excludes: [], bogus: true } },
      ]) {
        const refused = await client.request('replica.claim', {
          workspaceId: 'clean-break',
          operationId: 'removed',
          excludes: [],
          matcherDigest,
          ...removed,
        }).catch((error) => error);
        assert.equal(refused.code, 'INVALID_REQUEST', JSON.stringify(removed));
      }

      const claim = await client.request('replica.claim', {
        workspaceId: 'clean-break',
        operationId: 'claim',
        excludes: [],
        matcherDigest,
      });

      const leaseOnly = await client.request('sync.begin', {
        leaseId: claim.claimId,
        baseGeneration: 0,
        policy: { excludes: [] },
        matcherDigest,
      }).catch((error) => error);
      assert.equal(leaseOnly.code, 'INVALID_REQUEST');

      for (const params of [
        { contract: 'invariant' },
        { preserve: ['a'] },
        { deleteManaged: false },
        { policy: { excludes: [], preserve: ['x'] } },
        { policy: { excludes: [], deleteManaged: false } },
        { policy: { excludes: [], contract: 'invariant' } },
        { policy: { excludes: [], leaseId: 'x' } },
        { policy: { excludes: [], bogus: true } },
        { matcherDigest: undefined },
      ]) {
        const refused = await client.request('sync.begin', {
          claimId: claim.claimId,
          baseGeneration: 0,
          policy: { excludes: [] },
          matcherDigest,
          ...params,
        }).catch((error) => error);
        assert.equal(refused.code, 'INVALID_REQUEST', JSON.stringify(params));
      }

      const mismatched = await client.request('sync.begin', {
        claimId: claim.claimId,
        baseGeneration: 0,
        policy: { excludes: [] },
        matcherDigest: `sha256:${'0'.repeat(64)}`,
      }).catch((error) => error);
      assert.equal(mismatched.code, 'POLICY_MISMATCH');

      for (const removed of [
        { contract: 'x' },
        { leaseId: 'x' },
        { preserve: ['a'] },
        { deleteManaged: false },
        { policy: { preserve: ['a'] } },
        { policy: { excludes: [], contract: 'invariant' } },
        { policy: { excludes: [], leaseId: 'x' } },
        { policy: { excludes: [], bogus: true } },
      ]) {
        const refused = await client.request('exec.start', {
          workspaceId: 'clean-break',
          claimId: claim.claimId,
          argv: ['true'],
          ...removed,
        }).catch((error) => error);
        assert.equal(refused.code, 'INVALID_REQUEST', JSON.stringify(removed));
      }

      for (const removed of [
        { contract: 'x' },
        { preserve: ['a'] },
        { deleteManaged: false },
        { policy: { excludes: [], preserve: ['a'] } },
        { policy: { excludes: [], contract: 'invariant' } },
        { policy: { excludes: [], leaseId: 'x' } },
        { policy: { excludes: [], bogus: true } },
      ]) {
        const refused = await client.request('sync.previewBegin', {
          workspaceId: 'clean-break',
          root,
          policy: { excludes: [] },
          matcherDigest,
          ...removed,
        }).catch((error) => error);
        assert.equal(refused.code, 'INVALID_REQUEST', JSON.stringify(removed));
      }

      // `leaseId` stays as the recovery-lock handle for abort/recover; it is not a sync contract.
      const abortAlias = await client.request('sync.abort', {
        txnId: 'no-such-transaction',
        leaseId: claim.claimId,
      }).catch((error) => error);
      assert.equal(abortAlias.code, 'OPERATION_UNKNOWN');

      const adminLease = await client.request('workspace.lease', {
        workspaceId: 'clean-break',
        operationId: 'not-recovery',
        ttlMs: 60_000,
      }).catch((error) => error);
      assert.equal(adminLease.code, 'INVALID_REQUEST');
      await client.request('replica.release', { claimId: claim.claimId });
    } finally {
      client.close();
    }
  });
});
