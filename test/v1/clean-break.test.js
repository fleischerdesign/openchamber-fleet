/** Protocol 1.3 has one managed-sync contract; every removed 1.2 field is refused. */
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import {
  compileMatcherDigest,
  connectProcess,
  openWorkspace,
} from '../../dist/v1/operations.js';

const binary = process.env.FLEET_AGENT_BIN ?? path.resolve('agent/target/debug/fleet-agent');
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-clean-break-'));
process.env.FLEET_AGENT_STATE_DIR = path.join(base, 'state');
fs.mkdirSync(process.env.FLEET_AGENT_STATE_DIR, { recursive: true });
after(() => fs.rmSync(base, { recursive: true, force: true }));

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

      const contract = await client.request('replica.claim', {
        workspaceId: 'clean-break',
        operationId: 'contract',
        contract: 'invariant',
        excludes: [],
        matcherDigest,
      }).catch((error) => error);
      assert.equal(contract.code, 'INVALID_REQUEST');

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
        { policy: { excludes: [], preserve: ['x'] } },
        { policy: { excludes: [], deleteManaged: false } },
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
