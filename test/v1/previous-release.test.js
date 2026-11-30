import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { compileExcludes } from '../../dist/config.js';
import { supportsReplicaPool } from '../../dist/v1/claim.js';
import {
  connectProcess,
  downloadFile,
  execCommand,
  poolStatus,
  supportsMatcherPolicy,
  syncWorkspace,
} from '../../dist/v1/operations.js';

const binary = process.env.FLEET_AGENT_BIN ?? path.resolve('agent/target/debug/fleet-agent');
const previousBinary = process.env.FLEET_AGENT_PREV_BIN;
const available = fs.existsSync(binary);
const previousAvailable = typeof previousBinary === 'string' && fs.existsSync(previousBinary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-previous-release-'));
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

const skip = !available
  ? `agent binary not built at ${binary}`
  : !previousAvailable && 'set FLEET_AGENT_PREV_BIN to a v0.12.x agent binary';

describe('previous release (v0.12) against the current controller', { skip }, () => {
  test('connects through the capability probe with the replica pool and without the matcher policy', { timeout: 60_000 }, async () => {
    const client = await connectProcess(previousBinary);
    try {
      assert.match(client.info.agent.version, /^0\.12\./);
      assert.equal(supportsReplicaPool(client), true);
      assert.equal(supportsMatcherPolicy(client), false);
    } finally {
      client.close();
    }
  });

  test('sync, execute, noop, fetch and changed content run through the replica pool', { timeout: 60_000 }, async () => {
    const workspaceId = 'previous-release';
    const root = rootFor(workspaceId);
    const source = sourceTree(workspaceId, { 'artifact.txt': 'from the previous release\n' });
    const client = await connectProcess(previousBinary);
    try {
      const applied = await syncWorkspace(client, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        owner: 'session:previous-release',
      });
      assert.equal(typeof applied.replicaId, 'number', 'a replica-pool sync reports its replica');
      assert.equal(applied.mode, 'entries');
      assert.ok(applied.generation >= 1, `generation ${applied.generation}`);
      assert.match(applied.manifestDigest, /^sha256:[0-9a-f]{64}$/);

      // A lease-only 0.12 response would have no replica list. The owner is recorded only by
      // `replica.claim`, so both together prove the pool path rather than the legacy lease.
      const pool = await poolStatus(client, workspaceId, root);
      assert.ok(pool, 'a v0.12 agent advertises workspace.replicas');
      const replica = pool.replicas.find((entry) => entry.replicaId === applied.replicaId);
      assert.ok(replica, JSON.stringify(pool.replicas));
      assert.equal(replica.generation, applied.generation);
      assert.equal(replica.manifestDigest, applied.manifestDigest);
      assert.equal(replica.state, 'FREE');
      assert.equal(replica.lastOwner, 'session:previous-release');

      const executed = await execCommand(client, {
        workspaceId,
        root,
        argv: ['cat', 'artifact.txt'],
        expectedManifestDigest: applied.manifestDigest,
        syncPolicy: { excludes: [], preserve: [], deleteManaged: true },
        owner: 'session:previous-release-exec',
      });
      assert.equal(executed.state, 'succeeded', String(executed.stderr));
      assert.equal(executed.stdout.toString('utf8'), 'from the previous release\n');
      assert.equal(executed.replicaId, applied.replicaId);

      const noop = await syncWorkspace(client, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        owner: 'session:previous-release',
      });
      assert.equal(noop.mode, 'noop');
      assert.deepEqual(noop.changes, []);
      assert.equal(noop.generation, applied.generation);
      assert.equal(noop.manifestDigest, applied.manifestDigest);
      assert.equal(noop.replicaId, applied.replicaId);

      const destination = path.join(base, 'previous-release-fetch.txt');
      const fetched = await downloadFile(client, {
        workspaceId,
        root,
        path: 'artifact.txt',
        dest: destination,
        overwrite: true,
      });
      assert.equal(fs.readFileSync(destination, 'utf8'), 'from the previous release\n');
      assert.equal(fetched.replicaId, applied.replicaId);

      fs.writeFileSync(path.join(source, 'artifact.txt'), 'changed after the previous release\n');
      const changed = await syncWorkspace(client, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        owner: 'session:previous-release',
      });
      assert.ok(changed.generation > applied.generation, `${changed.generation} > ${applied.generation}`);
      assert.notEqual(changed.manifestDigest, applied.manifestDigest);
      assert.equal(changed.replicaId, applied.replicaId);

      const reread = await execCommand(client, {
        workspaceId,
        root,
        argv: ['cat', 'artifact.txt'],
        expectedManifestDigest: changed.manifestDigest,
        syncPolicy: { excludes: [], preserve: [], deleteManaged: true },
        owner: 'session:previous-release-reread',
      });
      assert.equal(reread.state, 'succeeded', String(reread.stderr));
      assert.equal(reread.stdout.toString('utf8'), 'changed after the previous release\n');
      assert.equal(reread.replicaId, changed.replicaId);
    } finally {
      client.close();
    }
  });
});
