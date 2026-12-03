import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { compileExcludes } from '../../dist/config.js';
import { acquireClaim } from '../../dist/protocol/claim.js';
import {
  compileMatcherDigest,
  connectProcess,
  downloadFile,
  execCommand,
  openWorkspace,
  poolStatus,
  syncWorkspace,
  uploadFile,
} from '../../dist/protocol/operations.js';
import { prepareBackgroundRun, runWorkspace } from '../../dist/run.js';

const binary = process.env.TUG_AGENT_BIN ?? path.resolve('agent/target/debug/tug-agent');
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-legacy-state-'));
const state = path.join(base, 'state');
process.env.TUG_AGENT_STATE_DIR = state;
fs.mkdirSync(state, { recursive: true });
after(() => fs.rmSync(base, { recursive: true, force: true }));

const matcher = compileExcludes([]);

/// Delete `policyDigest` without a JSON round-trip.
///
/// `state.json` carries nanosecond identities (`rootIdentity.birthNs`) above
/// `Number.MAX_SAFE_INTEGER`; `JSON.parse`/`stringify` would round them and turn the next root
/// check into a spurious `ROOT_MISMATCH`. The legacy state this test simulates only lacks the
/// field, so remove it textually and keep every other byte.
function stripPolicyDigest(stateFile) {
  const text = fs.readFileSync(stateFile, 'utf8');
  const next = text.replace(/,\s*"policyDigest":\s*(?:"sha256:[0-9a-f]+"|null)/, '');
  assert.notEqual(next, text, 'the state recorded a policyDigest');
  fs.writeFileSync(stateFile, next);
}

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
    source: 'file',
  };
}

function hostFor(root) {
  return { alias: 'local', transport: { kind: 'ssh', ssh: 'local', port: 0 }, root };
}

function stateOf(workspaceId) {
  return path.join(state, workspaceId);
}

function generationOf(workspaceId) {
  return JSON.parse(fs.readFileSync(path.join(stateOf(workspaceId), 'state.json'), 'utf8')).generation;
}

describe('legacy replica state upgrades', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('a managed empty directory is removed with its last child', { timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-empty-dir';
    const root = rootFor('legacy-empty-dir');
    const withChild = sourceTree('legacy-empty-dir-full', { 'da/child.txt': 'child\n' });
    const withoutChild = sourceTree('legacy-empty-dir-empty', {});
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, {
        mode: 'apply', workspaceId, source: withChild, root, excludes: [], adopt: true,
      });
      assert.equal(fs.statSync(path.join(root, 'da')).isDirectory(), true);
      await syncWorkspace(client, {
        mode: 'apply', workspaceId, source: withoutChild, root, excludes: [], adopt: true,
      });
      assert.equal(fs.existsSync(path.join(root, 'da')), false);
    } finally {
      client.close();
    }
  });

  test('a stale stat baseline hashes and repairs a same-size rewrite', { timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-same-size';
    const root = rootFor('legacy-same-size');
    const source = sourceTree('legacy-same-size', { 'a.txt': 'GOOD' });
    const client = await connectProcess(binary);
    try {
      const first = await syncWorkspace(client, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
      const statFile = path.join(stateOf(workspaceId), 'stat.json');
      fs.writeFileSync(statFile, JSON.stringify({
        generation: 999,
        manifestDigest: `sha256:${'2'.repeat(64)}`,
        entries: [],
      }));
      fs.writeFileSync(path.join(root, 'a.txt'), 'BAD!');
      const repaired = await syncWorkspace(client, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
      assert.equal(fs.readFileSync(path.join(root, 'a.txt'), 'utf8'), 'GOOD');
      assert.equal(repaired.generation, first.generation);
      assert.equal(fs.existsSync(path.join(stateOf(workspaceId), 'journal.json')), false);
      assert.equal(fs.existsSync(path.join(stateOf(workspaceId), 'state.json')), true);
    } finally {
      client.close();
    }
  });

  test('adopt publishes an identical file and materializes a derived replica', { timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-adopt';
    const root = rootFor('legacy-adopt');
    const source = sourceTree('legacy-adopt', {
      'same.txt': 'identical\n',
      'new.txt': 'new file\n',
    });
    fs.mkdirSync(root, { recursive: true });
    fs.writeFileSync(path.join(root, 'same.txt'), 'identical\n');
    const client = await connectProcess(binary);
    try {
      const adopted = await syncWorkspace(client, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        adopt: true,
        owner: 'session:adopt',
      });
      assert.ok(adopted.generation >= 1);
      await openWorkspace(client, workspaceId, root, true);
      const listed = await poolStatus(client, workspaceId, root);
      assert.ok(listed);
      assert.ok(listed.store.manifests >= 1, JSON.stringify(listed.store));

      const holder = await acquireClaim(client, {
        excludes: [],
        matcherDigest: await compileMatcherDigest(client, []),
        workspaceId,
        root,
        owner: 'session:holder',
        prefer: 0,
      });
      try {
        const derived = await syncWorkspace(client, {
          mode: 'apply',
          workspaceId,
          source,
          root,
          excludes: [],
          owner: 'session:derived',
        });
        assert.ok(derived.replicaId >= 1);
        const derivedRoot = `${root}.tug/replicas/${derived.replicaId}`;
        assert.equal(fs.readFileSync(path.join(derivedRoot, 'same.txt'), 'utf8'), 'identical\n');
        assert.equal(fs.readFileSync(path.join(derivedRoot, 'new.txt'), 'utf8'), 'new file\n');
      } finally {
        await holder.release();
      }
    } finally {
      client.close();
    }
  });

  test('foreground never succeeds with a legacy digest manifest and no store', { timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-digest-unpublished';
    const root = rootFor('legacy-digest-unpublished');
    const source = sourceTree('legacy-digest-unpublished', { 'keep.txt': 'digest content\n' });
    fs.mkdirSync(root, { recursive: true });
    fs.writeFileSync(path.join(root, 'keep.txt'), 'digest content\n');
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
      const stateDir = stateOf(workspaceId);
      fs.rmSync(path.join(stateDir, 'blobs'), { recursive: true, force: true });
      fs.rmSync(path.join(stateDir, 'manifests'), { recursive: true, force: true });
      const stateFile = path.join(stateDir, 'state.json');
      const generation = JSON.parse(fs.readFileSync(stateFile, 'utf8')).generation;
      stripPolicyDigest(stateFile);
      const config = { ...workspaceConfig(workspaceId, source), excludes: ['.env'] };
      const result = await runWorkspace(client, config, hostFor(root), {
        argv: ['cat', 'keep.txt'], sync: 'never', owner: 'session:digest-never',
      });
      assert.equal(result.state, 'succeeded');
      assert.equal(result.exec.stdout.toString('utf8'), 'digest content\n');
      assert.equal(generationOf(workspaceId), generation);
      const full = await syncWorkspace(client, {
        mode: 'apply', workspaceId, source, root, excludes: ['.env'], adopt: true,
      });
      assert.equal(full.generation, generation);
    } finally {
      client.close();
    }
  });

  test('foreground never on excluded, unpublished state requires a full sync', { timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-excluded-never';
    const root = rootFor('legacy-excluded-never');
    const source = sourceTree('legacy-excluded-never', { 'keep.txt': 'keep\n', '.env': 'PINNED' });
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
      const stateDir = stateOf(workspaceId);
      fs.rmSync(path.join(stateDir, 'blobs'), { recursive: true, force: true });
      fs.rmSync(path.join(stateDir, 'manifests'), { recursive: true, force: true });
      const stateFile = path.join(stateDir, 'state.json');
      stripPolicyDigest(stateFile);
      fs.writeFileSync(path.join(root, '.env'), 'LOCAL');
      const config = { ...workspaceConfig(workspaceId, source), excludes: ['.env'] };
      await assert.rejects(runWorkspace(client, config, hostFor(root), {
        argv: ['cat', 'keep.txt'], sync: 'never', owner: 'session:excluded-never',
      }), (error) => {
        assert.equal(error.code, 'SYNC_REQUIRED');
        assert.match(error.message, /full sync once/);
        return true;
      });
      assert.equal(fs.readFileSync(path.join(root, '.env'), 'utf8'), 'LOCAL');
    } finally {
      client.close();
    }
  });

  test('a managed exec without a policy is refused; a never run restores a deleted managed file under the project policy', { timeout: 60_000 }, async () => {
    const workspaceId = 'policy-bound-exec';
    const root = rootFor(workspaceId);
    const source = sourceTree(workspaceId, {
      'keep.txt': 'still managed\n',
      'excluded.txt': 'pinned\n',
    });
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, {
        mode: 'apply', workspaceId, source, root, excludes: [],
      });
      const committed = JSON.parse(fs.readFileSync(path.join(stateOf(workspaceId), 'manifest.json'), 'utf8'));
      assert.equal(committed.entries.some((entry) => entry.path === 'excluded.txt'), true);
      fs.rmSync(path.join(root, 'keep.txt'));
      fs.writeFileSync(path.join(root, 'excluded.txt'), 'LOCAL\n');
      // A managed exec without the project policy is refused before any claim; it cannot
      // verify or repair the committed managed manifest without knowing the excludes.
      await assert.rejects(execCommand(client, {
        workspaceId, root, argv: ['cat', 'keep.txt'], owner: 'session:policy-exec',
      }), (error) => error.code === 'INVALID_REQUEST' && /sync policy/.test(error.message));
      assert.equal(fs.existsSync(path.join(root, 'keep.txt')), false);

      // A never run carries the current policy: the deleted managed file is restored, while a
      // path the policy now excludes is filtered out of the materialized manifest and stays local.
      const config = { ...workspaceConfig(workspaceId, source), excludes: ['excluded.txt'] };
      const result = await runWorkspace(client, config, hostFor(root), {
        argv: ['sh', '-c', 'cat keep.txt; printf "|"; cat excluded.txt'],
        sync: 'never',
        owner: 'session:policy-never',
      });
      assert.equal(result.state, 'succeeded');
      assert.equal(result.exec.stdout.toString('utf8'), 'still managed\n|LOCAL\n');
      assert.equal(fs.readFileSync(path.join(root, 'keep.txt'), 'utf8'), 'still managed\n');
      assert.equal(fs.readFileSync(path.join(root, 'excluded.txt'), 'utf8'), 'LOCAL\n');
    } finally {
      client.close();
    }
  });

  test('foreground never verifies drift against the store', { timeout: 120_000 }, async (t) => {
    for (const variant of ['missing-blob', 'missing-blob-no-cache', 'blob-present']) {
      await t.test(variant, async () => {
        const workspaceId = `verify-drift-${variant}`;
        const root = rootFor(workspaceId);
        const source = sourceTree(workspaceId, { 'keep.txt': 'good\n' });
        const client = await connectProcess(binary);
        try {
          const synced = await syncWorkspace(client, {
            mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
          });
          const stateDir = stateOf(workspaceId);
          if (variant !== 'blob-present') {
            fs.rmSync(path.join(stateDir, 'blobs'), { recursive: true, force: true });
          }
          if (variant === 'missing-blob-no-cache') {
            fs.rmSync(path.join(stateDir, 'stat.json'), { force: true });
          }
          fs.writeFileSync(path.join(root, 'keep.txt'), 'evil\n');
          const config = { ...workspaceConfig(workspaceId, source), excludes: [] };
          const options = {
            argv: ['cat', 'keep.txt'], sync: 'never', owner: `session:${variant}`,
          };
          if (variant === 'blob-present') {
            const result = await runWorkspace(client, config, hostFor(root), options);
            assert.equal(result.state, 'succeeded');
            assert.equal(result.exec.stdout.toString('utf8'), 'good\n');
            assert.equal(fs.readFileSync(path.join(root, 'keep.txt'), 'utf8'), 'good\n');
            assert.equal(generationOf(workspaceId), synced.generation);
          } else {
            await assert.rejects(
              runWorkspace(client, config, hostFor(root), options),
              (error) => {
                assert.equal(error.code, 'STORE_CORRUPT');
                assert.match(error.message, /full sync once/);
                return true;
              },
            );
          }
        } finally {
          client.close();
        }
      });
    }
  });

});
