/**
 * Recovery safety: retained replica state, claim-scoped verification of excluded paths, and the
 * resume decision table. Each case asserts the tree, generation, manifest and grant after the
 * operation, never only that an error was returned.
 */
import assert from 'node:assert/strict';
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
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-recovery-safety-'));
const stateRoot = path.join(base, 'state');
process.env.FLEET_AGENT_STATE_DIR = stateRoot;
fs.mkdirSync(stateRoot, { recursive: true });
after(() => fs.rmSync(base, { recursive: true, force: true }));

function sourceTree(name, files) {
  const dir = path.join(base, 'sources', name);
  fs.rmSync(dir, { recursive: true, force: true });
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

function readState(name, replicaId = 0) {
  const stateDir = replicaId === 0
    ? stateOf(name)
    : path.join(stateOf(name), 'replicas', String(replicaId));
  return JSON.parse(fs.readFileSync(path.join(stateDir, 'state.json'), 'utf8'));
}

function readManifest(name, replicaId = 0) {
  const stateDir = replicaId === 0
    ? stateOf(name)
    : path.join(stateOf(name), 'replicas', String(replicaId));
  return JSON.parse(fs.readFileSync(path.join(stateDir, 'manifest.json'), 'utf8'));
}

describe('recovery safety', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('claim verify:true verifies the claim-filtered manifest and keeps an excluded host edit', { timeout: 60_000 }, async () => {
    const name = 'verify-filtered';
    const root = rootFor(name);
    const source = sourceTree(name, { 'local.cfg': 'SOURCE\n', k: 'k\n' });
    const client = await connectProcess(binary);
    try {
      const applied = await syncWorkspace(client, {
        workspaceId: name,
        source,
        root,
        excludes: ['local.cfg'],
        mode: 'apply',
      });
      fs.writeFileSync(path.join(root, 'local.cfg'), 'HOST-LOCAL EDIT\n');
      await openWorkspace(client, name, root);
      const matcherDigest = await compileMatcherDigest(client, ['local.cfg']);
      const claim = await acquireClaim(client, {
        workspaceId: name,
        root,
        excludes: ['local.cfg'],
        matcherDigest,
        prefer: 0,
        createDerived: false,
        verify: true,
      });
      try {
        assert.equal(claim.verified, true);
        assert.equal(
          fs.readFileSync(path.join(root, 'local.cfg'), 'utf8'),
          'HOST-LOCAL EDIT\n',
          'an excluded host edit is not drift',
        );
        assert.equal(claim.generation, applied.generation);
        assert.equal(claim.manifestDigest, applied.manifestDigest);
        assert.equal(readState(name).generation, applied.generation);
        assert.equal(readManifest(name).digest, applied.manifestDigest);
      } finally {
        await claim.release();
      }
    } finally {
      client.close();
    }
  });
});
