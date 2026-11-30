/**
 * The 0.13 clean break, proven with a 0.12 binary as the fixture generator.
 *
 * - a 0.13 controller refuses a 0.12 agent after exactly one connection;
 * - a 0.13 agent refuses a 0.12 journal with STATE_TOO_OLD and touches nothing;
 * - 0.12 state data loads as adopted; a foreign path needs a grant and excluded content stays;
 * - a derived replica with a 0.12 journal is not wiped.
 */
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { acquireClaim } from '../../dist/v1/claim.js';
import {
  compileMatcherDigest,
  connectProcess,
  openWorkspace,
  syncWorkspace,
} from '../../dist/v1/operations.js';

const binary = process.env.FLEET_AGENT_BIN ?? path.resolve('agent/target/debug/fleet-agent');
const previousBinary = process.env.FLEET_AGENT_PREV_BIN;
const available = fs.existsSync(binary);
const previousAvailable = typeof previousBinary === 'string' && fs.existsSync(previousBinary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-migration-'));
const stateRoot = path.join(base, 'state');
process.env.FLEET_AGENT_STATE_DIR = stateRoot;
fs.mkdirSync(stateRoot, { recursive: true });
after(() => fs.rmSync(base, { recursive: true, force: true }));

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

function stateOf(name) {
  return path.join(stateRoot, name);
}

/** Byte-level snapshot of a directory tree, including file modes and contents. */
function snapshot(dir) {
  const entries = [];
  const walk = (current, relative) => {
    let names;
    try {
      names = fs.readdirSync(current, { withFileTypes: true }).sort((a, b) => Buffer.compare(Buffer.from(a.name), Buffer.from(b.name)));
    } catch (error) {
      if (error.code === 'ENOENT') return;
      throw error;
    }
    for (const child of names) {
      if (relative === '' && (child.name === 'installation-id' || child.name === '.registry.lock')) continue;
      const absolute = path.join(current, child.name);
      const key = relative === '' ? child.name : `${relative}/${child.name}`;
      const metadata = fs.lstatSync(absolute);
      if (metadata.isSymbolicLink()) {
        entries.push([key, 'symlink', fs.readlinkSync(absolute)]);
      } else if (metadata.isDirectory()) {
        entries.push([key, 'dir', metadata.mode & 0o777]);
        walk(absolute, key);
      } else {
        entries.push([key, 'file', metadata.mode & 0o777, crypto.createHash('sha256').update(fs.readFileSync(absolute)).digest('hex')]);
      }
    }
  };
  walk(dir, '');
  return JSON.stringify(entries);
}

describe('protocol 1.3 clean break', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('a 0.13 controller refuses a 0.12 agent after exactly one connection', { skip: !previousAvailable && 'set FLEET_AGENT_PREV_BIN', timeout: 60_000 }, async () => {
    const counter = path.join(base, 'connects');
    fs.writeFileSync(counter, '');
    const wrapper = path.join(base, 'old-agent-wrapper.sh');
    fs.writeFileSync(wrapper, `#!/bin/sh\nprintf x >> '${counter}'\nexec '${previousBinary}' "$@"\n`);
    fs.chmodSync(wrapper, 0o700);
    const before = snapshot(stateRoot);
    // The 0.12 binary writes its own installation id on any start. Point it at a throwaway
    // directory so the managed state directory stays byte-identical.
    const oldState = path.join(base, 'old-agent-state');
    fs.mkdirSync(oldState, { recursive: true });
    const previousState = process.env.FLEET_AGENT_STATE_DIR;
    process.env.FLEET_AGENT_STATE_DIR = oldState;
    try {
      await assert.rejects(
        connectProcess(wrapper),
        (error) => error.code === 'UNSUPPORTED_PROTOCOL',
      );
    } finally {
      process.env.FLEET_AGENT_STATE_DIR = previousState;
    }
    assert.equal(fs.readFileSync(counter, 'utf8'), 'x', 'exactly one connection attempt');
    assert.equal(snapshot(stateRoot), before, 'a refused handshake writes no state');
  });

  test('a 0.12 applying journal is STATE_TOO_OLD and is neither resumed nor deleted', { timeout: 60_000 }, async () => {
    const workspaceId = 'old-journal';
    const root = rootFor(workspaceId);
    const source = sourceTree(workspaceId, { 'a.txt': 'a\n', 'b.txt': 'b\n' });
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, { workspaceId, source, root, excludes: [], mode: 'apply' });
    } finally {
      client.close();
    }
    const state = stateOf(workspaceId);
    fs.writeFileSync(path.join(state, 'journal.json'), JSON.stringify({
      txnId: 'txn-012',
      workspace: workspaceId,
      baseGeneration: 0,
      phase: 'applying',
      policy: { excludes: [], preserve: [], deleteManaged: true },
      leaseId: 'lease-012',
      replicaId: 0,
      entries: [],
      changes: [],
      needed: [],
      startedAt: 1,
    }));
    const tree = snapshot(root);
    const before = snapshot(state);

    const check = await connectProcess(binary);
    try {
      await assert.rejects(
        openWorkspace(check, workspaceId, root),
        (error) => error.code === 'STATE_TOO_OLD',
      );
    } finally {
      check.close();
    }
    assert.equal(snapshot(root), tree, 'the tree is untouched');
    assert.equal(snapshot(state), before, 'state and journal are untouched');
  });

  test('a 0.12 adopted state loads; a foreign path needs a grant and excluded content stays', { timeout: 60_000 }, async () => {
    const workspaceId = 'old-adopted';
    const root = rootFor(workspaceId);
    const source = sourceTree(workspaceId, { 'keep.txt': 'keep\n', 'local.cfg': 'from source\n' });
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, {
        workspaceId,
        source,
        root,
        excludes: ['local.cfg'],
        mode: 'apply',
      });
    } finally {
      client.close();
    }

    // Downgrade the state shape to 0.12: no origin, ownership, policy or root identity.
    const stateFile = path.join(stateOf(workspaceId), 'state.json');
    const state = JSON.parse(fs.readFileSync(stateFile, 'utf8'));
    delete state.origin;
    delete state.ownership;
    delete state.policy;
    delete state.rootIdentity;
    delete state.policyDigest;
    fs.writeFileSync(stateFile, JSON.stringify(state));
    fs.rmSync(path.join(stateOf(workspaceId), 'stat.json'), { force: true });

    fs.writeFileSync(path.join(root, 'foreign.txt'), 'foreign\n');
    fs.writeFileSync(path.join(root, 'local.cfg'), 'HOST EDIT\n');
    fs.writeFileSync(path.join(source, 'new.txt'), 'new\n');

    const fresh = await connectProcess(binary);
    try {
      await assert.rejects(
        syncWorkspace(fresh, {
          workspaceId,
          source,
          root,
          excludes: ['local.cfg'],
          mode: 'apply',
        }),
        (error) => {
          assert.equal(error.code, 'OWNERSHIP_REQUIRED');
          assert.ok(error.details.paths.some((entry) => entry.path === 'foreign.txt'));
          return true;
        },
      );
      assert.equal(fs.readFileSync(path.join(root, 'local.cfg'), 'utf8'), 'HOST EDIT\n');
      const applied = await syncWorkspace(fresh, {
        workspaceId,
        source,
        root,
        excludes: ['local.cfg'],
        mode: 'apply',
        grantOwnership: true,
      });
      assert.ok(applied.generation >= 1);
      assert.equal(fs.existsSync(path.join(root, 'foreign.txt')), false);
      assert.equal(fs.readFileSync(path.join(root, 'local.cfg'), 'utf8'), 'HOST EDIT\n');
      assert.equal(fs.readFileSync(path.join(root, 'new.txt'), 'utf8'), 'new\n');
      const loaded = JSON.parse(fs.readFileSync(stateFile, 'utf8'));
      assert.equal(loaded.origin, 'adopted', 'old state loads as adopted');
      assert.ok(loaded.rootIdentity, 'the next commit records the root identity');
    } finally {
      fresh.close();
    }
  });

  test('a derived replica with a 0.12 journal is not wiped', { timeout: 60_000 }, async () => {
    const workspaceId = 'old-derived';
    const root = rootFor(workspaceId);
    const source = sourceTree(workspaceId, { 'a.txt': 'derived\n' });
    const client = await connectProcess(binary);
    let claim;
    try {
      const matcherDigest = await compileMatcherDigest(client, []);
      await openWorkspace(client, workspaceId, root, true);
      const zero = await acquireClaim(client, {
        workspaceId,
        root,
        excludes: [],
        matcherDigest,
        prefer: 0,
        maxReplicas: 2,
      });
      claim = await acquireClaim(client, {
        workspaceId,
        root,
        excludes: [],
        matcherDigest,
        maxReplicas: 2,
      });
      assert.equal(claim.replicaId, 1);
      await zero.release();
      const applied = await syncWorkspace(client, {
        workspaceId,
        source,
        root,
        excludes: [],
        mode: 'apply',
        claim: claim,
      });
      assert.ok(applied.generation >= 1);
    } finally {
      await claim?.release();
      client.close();
    }
    const derivedState = path.join(stateOf(workspaceId), 'replicas', '1');
    const derivedRoot = path.join(base, 'roots', `${workspaceId}.fleet`, 'replicas', '1');
    fs.writeFileSync(path.join(derivedState, 'journal.json'), JSON.stringify({
      txnId: 'txn-012',
      workspace: workspaceId,
      baseGeneration: 1,
      phase: 'applying',
      policy: { excludes: [], preserve: [], deleteManaged: true },
      leaseId: 'lease-012',
      replicaId: 1,
      entries: [],
      changes: [],
      needed: [],
      startedAt: 1,
    }));
    const tree = snapshot(derivedRoot);
    const state = snapshot(derivedState);

    const fresh = await connectProcess(binary);
    try {
      await openWorkspace(fresh, workspaceId, root);
      await assert.rejects(
        acquireClaim(fresh, {
          workspaceId,
          root,
          excludes: [],
          matcherDigest: await compileMatcherDigest(fresh, []),
          prefer: 1,
          createDerived: false,
        }),
        (error) => error.code === 'STATE_TOO_OLD',
      );
    } finally {
      fresh.close();
    }
    assert.equal(snapshot(derivedRoot), tree, 'the derived tree is not wiped');
    assert.equal(snapshot(derivedState), state, 'the derived state is not wiped');
  });
});
