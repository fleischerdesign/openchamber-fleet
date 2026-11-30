import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { compileExcludes } from '../../dist/config.js';
import { supportsInvariant } from '../../dist/v1/claim.js';
import { connectProcess, syncWorkspace } from '../../dist/v1/operations.js';
import { runWorkspace } from '../../dist/run.js';

const binary = process.env.FLEET_AGENT_BIN ?? path.resolve('agent/target/debug/fleet-agent');
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-invariant-'));
const state = path.join(base, 'state');
process.env.FLEET_AGENT_STATE_DIR = state;
fs.mkdirSync(state, { recursive: true });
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

describe('invariant core controller', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('adopts, lists foreign paths, refuses an ungranted apply, grants once and sweeps dirty replicas', { timeout: 60_000 }, async () => {
    const workspaceId = 'invariant-core';
    const root = rootFor(workspaceId);
    fs.mkdirSync(root, { recursive: true });
    fs.writeFileSync(path.join(root, 'existing.txt'), 'existing\n');
    const source = sourceTree(workspaceId, { 'app.txt': 'app\n' });
    const client = await connectProcess(binary);
    try {
      assert.equal(supportsInvariant(client), true);
      assert.equal(client.info.capabilities['workspace.invariant@1'], 1);

      const preview = await syncWorkspace(client, matcher, {
        mode: 'plan', workspaceId, source, root, excludes: [], adopt: true,
      });
      assert.ok(
        preview.changes.some((change) => change.path === 'existing.txt' && change.action === 'delete'),
        JSON.stringify(preview.changes),
      );

      const adopted = await syncWorkspace(client, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
        planToken: preview.planToken,
      });
      assert.equal(adopted.mode, 'entries', JSON.stringify(adopted));
      assert.ok(adopted.generation >= 1);
      assert.equal(fs.existsSync(path.join(root, 'existing.txt')), false);
      assert.equal(fs.readFileSync(path.join(root, 'app.txt'), 'utf8'), 'app\n');

      // A path created after M0 is foreign. The plan lists it; an apply without a grant refuses.
      fs.writeFileSync(path.join(root, 'late.txt'), 'late\n');
      const foreignPlan = await syncWorkspace(client, matcher, {
        mode: 'plan', workspaceId, source, root, excludes: [],
      });
      assert.equal(foreignPlan.ownershipRequired, true);
      assert.deepEqual(foreignPlan.foreign, [{ path: 'late.txt', type: 'file', action: 'delete' }]);
      assert.equal(typeof foreignPlan.foreignDigest, 'string');

      await assert.rejects(syncWorkspace(client, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [],
      }), (error) => {
        assert.equal(error.code, 'OWNERSHIP_REQUIRED');
        assert.equal(error.details.count, 1);
        assert.equal(error.details.paths[0].path, 'late.txt');
        assert.equal(error.details.paths[0].action, 'delete');
        assert.equal(error.details.replicaId, 0);
        assert.equal(error.details.truncated, false);
        return true;
      });
      assert.equal(fs.existsSync(path.join(root, 'late.txt')), true, 'the ungranted apply must not mutate');

      const granted = await syncWorkspace(client, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [],
        grantOwnership: true,
        planToken: foreignPlan.planToken,
      });
      assert.equal(granted.generation, adopted.generation, 'a pure sweep keeps the generation');
      assert.equal(granted.manifestDigest, adopted.manifestDigest);
      assert.deepEqual(granted.foreign, [{ path: 'late.txt', type: 'file', action: 'delete' }]);
      assert.deepEqual(granted.sweepSkipped, []);
      assert.equal(fs.existsSync(path.join(root, 'late.txt')), false);

      const noop = await syncWorkspace(client, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [],
      });
      assert.equal(noop.mode, 'noop');
      assert.equal(noop.generation, adopted.generation);
      assert.deepEqual(noop.changes, []);

      // The durable grant covers a later dirty path under the same matcher. A sync:never exec
      // establishes the invariant before it starts the command.
      fs.writeFileSync(path.join(root, 'dirty.txt'), 'dirty\n');
      const run = await runWorkspace(client, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['cat', 'app.txt'],
        sync: 'never',
        owner: 'session:invariant-dirty',
      });
      assert.equal(run.state, 'succeeded', String(run.exec?.stderr));
      assert.equal(run.exec.stdout.toString('utf8'), 'app\n');
      assert.equal(fs.existsSync(path.join(root, 'dirty.txt')), false);
    } finally {
      client.close();
    }
  });

  test('a raw legacy lease keeps the claim contract and never sweeps a foreign path', { timeout: 60_000 }, async () => {
    const workspaceId = 'invariant-legacy-lease';
    const root = rootFor(workspaceId);
    fs.mkdirSync(root, { recursive: true });
    fs.writeFileSync(path.join(root, 'kept.txt'), 'kept\n');
    const client = await connectProcess(binary);
    try {
      const opened = (await client.request('workspace.open', {
        workspaceId, root, adopt: true,
      }));
      assert.equal(opened.state, 'READY');
      const lease = (await client.request('workspace.lease', {
        workspaceId, operationId: 'legacy-controller', ttlMs: 60_000,
      }));
      const commitEmpty = async (generation) => {
        const begin = await client.request('sync.begin', {
          workspaceId,
          leaseId: lease.leaseId,
          baseGeneration: generation,
          // The 0.12 wire shape: no matcherDigest.
          policy: { excludes: [], preserve: [], deleteManaged: true },
        });
        assert.equal(begin.mode, 'entries');
        await client.request('sync.entries', { txnId: begin.txnId, entries: [] });
        const plan = await client.request('sync.plan', { txnId: begin.txnId });
        assert.equal(plan.foreign, 0, JSON.stringify(plan));
        assert.equal(plan.ownershipRequired, false, JSON.stringify(plan));
        return client.request('sync.commit', {
          txnId: begin.txnId,
          leaseId: lease.leaseId,
          planDigest: plan.planDigest,
        });
      };
      const first = await commitEmpty(0);
      assert.equal(first.generation, 1, JSON.stringify(first));
      assert.equal(fs.existsSync(path.join(root, 'kept.txt')), false);

      fs.writeFileSync(path.join(root, 'foreign.txt'), 'foreign\n');
      const second = await commitEmpty(1);
      assert.equal(second.generation, 1, 'no changes, no generation bump');
      assert.equal(
        fs.existsSync(path.join(root, 'foreign.txt')),
        true,
        'a legacy lease never sweeps a path outside the manifest',
      );
    } finally {
      client.close();
    }
  });

  test('a default claim keeps today\'s contract and does not sweep on exec', { timeout: 60_000 }, async () => {
    const workspaceId = 'invariant-default-claim';
    const root = rootFor(workspaceId);
    const client = await connectProcess(binary);
    try {
      const opened = (await client.request('workspace.open', {
        workspaceId, root,
      }));
      assert.equal(opened.state, 'READY');
      const claim = (await client.request('replica.claim', {
        workspaceId,
        operationId: 'old-controller',
        prefer: 0,
        createDerived: false,
      }));
      assert.equal(claim.contract, 'claim');
      assert.equal(claim.replicaId, 0);
      fs.writeFileSync(path.join(root, 'foreign.txt'), 'foreign\n');
      const started = (await client.request('exec.start', {
        workspaceId,
        claimId: claim.claimId,
        argv: ['true'],
      }));
      assert.equal(typeof started.jobId, 'string');
      assert.equal(
        fs.existsSync(path.join(root, 'foreign.txt')),
        true,
        'the default contract does not sweep on exec',
      );
      await client.request('replica.release', { claimId: claim.claimId }).catch(() => {});
    } finally {
      client.close();
    }
  });
});
