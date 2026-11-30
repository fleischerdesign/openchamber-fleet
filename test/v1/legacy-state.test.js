import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { compileExcludes } from '../../dist/config.js';
import { acquireClaim } from '../../dist/v1/claim.js';
import {
  connectProcess,
  downloadFile,
  execCommand,
  openWorkspace,
  poolStatus,
  syncWorkspace,
  uploadFile,
} from '../../dist/v1/operations.js';
import { prepareBackgroundRun, runWorkspace } from '../../dist/run.js';

const binary = process.env.FLEET_AGENT_BIN ?? path.resolve('agent/target/debug/fleet-agent');
const oldBinary = process.env.FLEET_AGENT_OLD_BIN;
const oldAvailable = typeof oldBinary === 'string' && fs.existsSync(oldBinary);
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-legacy-state-'));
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

function stateOf(workspaceId) {
  return path.join(state, workspaceId);
}

function generationOf(workspaceId) {
  return JSON.parse(fs.readFileSync(path.join(stateOf(workspaceId), 'state.json'), 'utf8')).generation;
}

describe('legacy replica state upgrades', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('an old-agent workspace with a deleted managed file repairs from the uploaded blob', { skip: !oldAvailable && 'set FLEET_AGENT_OLD_BIN', timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-repair';
    const root = rootFor('legacy-repair');
    const source = sourceTree('legacy-repair', { 'a.txt': 'from old state\n' });
    const old = await connectProcess(oldBinary);
    try {
      const oldSync = await syncWorkspace(old, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        adopt: true,
        owner: 'session:old',
      });
      assert.ok(oldSync.generation >= 1);
    } finally {
      old.close();
    }
    const generation = generationOf(workspaceId);
    fs.rmSync(path.join(root, 'a.txt'));

    const fresh = await connectProcess(binary);
    try {
      const repaired = await syncWorkspace(fresh, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        adopt: true,
        owner: 'session:new',
      });
      assert.equal(repaired.generation, generation, 'a store repair must not bump the generation');
      assert.equal(fs.readFileSync(path.join(root, 'a.txt'), 'utf8'), 'from old state\n');
      assert.equal(fs.existsSync(path.join(stateOf(workspaceId), 'journal.json')), false);
      const executed = await runWorkspace(fresh, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['cat', 'a.txt'],
        sync: 'never',
        owner: 'session:new',
      });
      assert.equal(executed.state, 'succeeded');
      assert.equal(executed.exec.stdout.toString('utf8'), 'from old state\n');
    } finally {
      fresh.close();
    }
  });

  test('a mismatched stat baseline recovers instead of reporting STORE_CORRUPT', { skip: !oldAvailable && 'set FLEET_AGENT_OLD_BIN', timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-stat';
    const root = rootFor('legacy-stat');
    const source = sourceTree('legacy-stat', { 'a.txt': 'stat baseline\n' });
    const old = await connectProcess(oldBinary);
    try {
      await syncWorkspace(old, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        adopt: true,
      });
    } finally {
      old.close();
    }
    const statFile = path.join(stateOf(workspaceId), 'stat.json');
    fs.writeFileSync(statFile, JSON.stringify({
      generation: 999,
      manifestDigest: `sha256:${'1'.repeat(64)}`,
      entries: [],
    }));
    fs.rmSync(path.join(root, 'a.txt'));

    const fresh = await connectProcess(binary);
    try {
      const repaired = await syncWorkspace(fresh, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        adopt: true,
      });
      assert.equal(repaired.generation, generationOf(workspaceId));
      assert.equal(fs.readFileSync(path.join(root, 'a.txt'), 'utf8'), 'stat baseline\n');
      assert.equal(fs.existsSync(path.join(stateOf(workspaceId), 'journal.json')), false);
    } finally {
      fresh.close();
    }
  });

  test('a changed sync without a stat baseline hashes and repairs an unchanged rewrite', { skip: !oldAvailable && 'set FLEET_AGENT_OLD_BIN', timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-changed-hash';
    const root = rootFor('legacy-changed-hash');
    const source = sourceTree('legacy-changed-hash', { 'good.txt': 'good', 'change.txt': 'one' });
    const old = await connectProcess(oldBinary);
    try {
      await syncWorkspace(old, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
    } finally {
      old.close();
    }
    const oldGeneration = generationOf(workspaceId);
    fs.writeFileSync(path.join(root, 'good.txt'), 'BAD!');
    fs.writeFileSync(path.join(source, 'change.txt'), 'two');

    const fresh = await connectProcess(binary);
    try {
      const repaired = await syncWorkspace(fresh, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
      assert.equal(repaired.generation, oldGeneration + 1);
      assert.equal(fs.readFileSync(path.join(root, 'good.txt'), 'utf8'), 'good');
      assert.equal(fs.readFileSync(path.join(root, 'change.txt'), 'utf8'), 'two');
      assert.equal(fs.existsSync(path.join(stateOf(workspaceId), 'journal.json')), false);

      const noop = await syncWorkspace(fresh, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
      assert.equal(noop.changes.length, 0);
      assert.equal(noop.generation, repaired.generation);
      const executed = await runWorkspace(fresh, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['cat', 'good.txt'], sync: 'never', owner: 'session:never',
      });
      assert.equal(executed.state, 'succeeded');
      assert.equal(executed.exec.stdout.toString('utf8'), 'good');
    } finally {
      fresh.close();
    }
  });

  test('a stale cache after an old-agent generation bump is re-hashed on the next changed sync', { skip: !oldAvailable && 'set FLEET_AGENT_OLD_BIN', timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-stale-generation';
    const root = rootFor('legacy-stale-generation');
    const source = sourceTree('legacy-stale-generation', { 'good.txt': 'good', 'change.txt': 'one' });
    const fresh = await connectProcess(binary);
    try {
      await syncWorkspace(fresh, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
    } finally {
      fresh.close();
    }
    fs.writeFileSync(path.join(source, 'change.txt'), 'old-two');
    const old = await connectProcess(oldBinary);
    try {
      await syncWorkspace(old, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
    } finally {
      old.close();
    }
    const bumped = generationOf(workspaceId);
    fs.writeFileSync(path.join(root, 'good.txt'), 'BAD!');
    fs.writeFileSync(path.join(source, 'change.txt'), 'new-two');

    const newer = await connectProcess(binary);
    try {
      const repaired = await syncWorkspace(newer, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
      assert.equal(repaired.generation, bumped + 1);
      assert.equal(fs.readFileSync(path.join(root, 'good.txt'), 'utf8'), 'good');
      assert.equal(fs.readFileSync(path.join(root, 'change.txt'), 'utf8'), 'new-two');
      assert.equal(fs.existsSync(path.join(stateOf(workspaceId), 'journal.json')), false);
    } finally {
      newer.close();
    }
  });

  test('a managed empty directory is removed with its last child', { timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-empty-dir';
    const root = rootFor('legacy-empty-dir');
    const withChild = sourceTree('legacy-empty-dir-full', { 'da/child.txt': 'child\n' });
    const withoutChild = sourceTree('legacy-empty-dir-empty', {});
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, matcher, {
        mode: 'apply', workspaceId, source: withChild, root, excludes: [], adopt: true,
      });
      assert.equal(fs.statSync(path.join(root, 'da')).isDirectory(), true);
      await syncWorkspace(client, matcher, {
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
      const first = await syncWorkspace(client, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
      const statFile = path.join(stateOf(workspaceId), 'stat.json');
      fs.writeFileSync(statFile, JSON.stringify({
        generation: 999,
        manifestDigest: `sha256:${'2'.repeat(64)}`,
        entries: [],
      }));
      fs.writeFileSync(path.join(root, 'a.txt'), 'BAD!');
      const repaired = await syncWorkspace(client, matcher, {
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
      const adopted = await syncWorkspace(client, matcher, {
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
        workspaceId,
        root,
        owner: 'session:holder',
        prefer: 0,
      });
      try {
        const derived = await syncWorkspace(client, matcher, {
          mode: 'apply',
          workspaceId,
          source,
          root,
          excludes: [],
          owner: 'session:derived',
        });
        assert.ok(derived.replicaId >= 1);
        const derivedRoot = `${root}.fleet/replicas/${derived.replicaId}`;
        assert.equal(fs.readFileSync(path.join(derivedRoot, 'same.txt'), 'utf8'), 'identical\n');
        assert.equal(fs.readFileSync(path.join(derivedRoot, 'new.txt'), 'utf8'), 'new file\n');
      } finally {
        await holder.release();
      }
    } finally {
      client.close();
    }
  });

  test('an old adopted workspace publishes its manifest on the first new sync', { skip: !oldAvailable && 'set FLEET_AGENT_OLD_BIN', timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-adopt-old';
    const root = rootFor('legacy-adopt-old');
    const source = sourceTree('legacy-adopt-old', { 'a.txt': 'old adopt\n' });
    fs.mkdirSync(root, { recursive: true });
    fs.writeFileSync(path.join(root, 'a.txt'), 'old adopt\n');
    const old = await connectProcess(oldBinary);
    try {
      await syncWorkspace(old, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        adopt: true,
      });
    } finally {
      old.close();
    }

    const fresh = await connectProcess(binary);
    try {
      const synced = await syncWorkspace(fresh, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        adopt: true,
      });
      await openWorkspace(fresh, workspaceId, root, true);
      const listed = await poolStatus(fresh, workspaceId, root);
      assert.ok(listed);
      assert.ok(listed.store.manifests >= 1, JSON.stringify(listed.store));

      const holder = await acquireClaim(fresh, {
        workspaceId,
        root,
        owner: 'session:holder',
        prefer: 0,
      });
      try {
        const derived = await syncWorkspace(fresh, matcher, {
          mode: 'apply',
          workspaceId,
          source,
          root,
          excludes: [],
          owner: 'session:derived',
        });
        assert.ok(derived.replicaId >= 1);
        assert.equal(fs.readFileSync(path.join(`${root}.fleet/replicas/${derived.replicaId}`, 'a.txt'), 'utf8'), 'old adopt\n');
      } finally {
        await holder.release();
      }
    } finally {
      fresh.close();
    }
  });

  test('foreground never runs on an old-agent adopted workspace without a store', { skip: !oldAvailable && 'set FLEET_AGENT_OLD_BIN', timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-adopt-never';
    const root = rootFor('legacy-adopt-never');
    const source = sourceTree('legacy-adopt-never', { 'keep.txt': 'adopted content\n' });
    fs.mkdirSync(root, { recursive: true });
    fs.writeFileSync(path.join(root, 'keep.txt'), 'adopted content\n');
    const old = await connectProcess(oldBinary);
    try {
      await syncWorkspace(old, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
    } finally {
      old.close();
    }
    const generation = generationOf(workspaceId);
    const fresh = await connectProcess(binary);
    try {
      const config = { ...workspaceConfig(workspaceId, source), excludes: ['.env'] };
      const result = await runWorkspace(fresh, config, hostFor(root), {
        argv: ['cat', 'keep.txt'], sync: 'never', owner: 'session:adopt-never',
      });
      assert.equal(result.state, 'succeeded');
      assert.equal(result.exec.stdout.toString('utf8'), 'adopted content\n');
      assert.equal(generationOf(workspaceId), generation);
      const full = await syncWorkspace(fresh, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: ['.env'], adopt: true,
      });
      assert.equal(full.generation, generation);
      assert.equal(fs.readFileSync(path.join(root, 'keep.txt'), 'utf8'), 'adopted content\n');
    } finally {
      fresh.close();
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
      await syncWorkspace(client, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
      const stateDir = stateOf(workspaceId);
      fs.rmSync(path.join(stateDir, 'blobs'), { recursive: true, force: true });
      fs.rmSync(path.join(stateDir, 'manifests'), { recursive: true, force: true });
      const stateFile = path.join(stateDir, 'state.json');
      const state = JSON.parse(fs.readFileSync(stateFile, 'utf8'));
      delete state.policyDigest;
      fs.writeFileSync(stateFile, JSON.stringify(state));
      const generation = state.generation;
      const config = { ...workspaceConfig(workspaceId, source), excludes: ['.env'] };
      const result = await runWorkspace(client, config, hostFor(root), {
        argv: ['cat', 'keep.txt'], sync: 'never', owner: 'session:digest-never',
      });
      assert.equal(result.state, 'succeeded');
      assert.equal(result.exec.stdout.toString('utf8'), 'digest content\n');
      assert.equal(generationOf(workspaceId), generation);
      const full = await syncWorkspace(client, matcher, {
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
      await syncWorkspace(client, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [], adopt: true,
      });
      const stateDir = stateOf(workspaceId);
      fs.rmSync(path.join(stateDir, 'blobs'), { recursive: true, force: true });
      fs.rmSync(path.join(stateDir, 'manifests'), { recursive: true, force: true });
      const stateFile = path.join(stateDir, 'state.json');
      const state = JSON.parse(fs.readFileSync(stateFile, 'utf8'));
      delete state.policyDigest;
      fs.writeFileSync(stateFile, JSON.stringify(state));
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

  test('a plain exec restores a managed path that a new exclude would omit', { timeout: 60_000 }, async () => {
    const workspaceId = 'plain-exec-restore';
    const root = rootFor(workspaceId);
    const source = sourceTree(workspaceId, { 'keep.txt': 'still managed\n' });
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, matcher, {
        mode: 'apply', workspaceId, source, root, excludes: [],
      });
      fs.rmSync(path.join(root, 'keep.txt'));
      // The current project policy excludes the path, but a plain exec takes no source or policy.
      const config = { ...workspaceConfig(workspaceId, source), excludes: ['keep.txt'] };
      assert.deepEqual(config.excludes, ['keep.txt']);
      const result = await execCommand(client, {
        workspaceId, root, argv: ['cat', 'keep.txt'], owner: 'session:plain-exec',
      });
      assert.equal(result.state, 'succeeded');
      assert.equal(result.stdout.toString('utf8'), 'still managed\n');
      assert.equal(fs.readFileSync(path.join(root, 'keep.txt'), 'utf8'), 'still managed\n');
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
          const synced = await syncWorkspace(client, matcher, {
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

  test('background sync=never refuses a legacy unpublished manifest', { skip: !oldAvailable && 'set FLEET_AGENT_OLD_BIN', timeout: 60_000 }, async () => {
    const workspaceId = 'legacy-unpublished';
    const root = rootFor('legacy-unpublished');
    const source = sourceTree('legacy-unpublished', { 'a.txt': 'unpublished\n' });
    const old = await connectProcess(oldBinary);
    try {
      await syncWorkspace(old, matcher, {
        mode: 'apply',
        workspaceId,
        source,
        root,
        excludes: [],
        adopt: true,
      });
    } finally {
      old.close();
    }
    const fresh = await connectProcess(binary);
    try {
      await assert.rejects(prepareBackgroundRun(fresh, workspaceConfig(workspaceId, source), hostFor(root), {
        argv: ['true'],
        sync: 'never',
        owner: 'session:background',
      }), (error) => {
        assert.equal(error.code, 'STORE_CORRUPT');
        assert.match(error.message, /run a sync once/);
        return true;
      });
    } finally {
      fresh.close();
    }
  });

  test('old scratch state migrates once for a scratch id', { skip: !oldAvailable && 'set FLEET_AGENT_OLD_BIN', timeout: 60_000 }, async () => {
    const workspaceId = 'scratch-legacy-state';
    const root = rootFor('scratch-legacy-state');
    const old = await connectProcess(oldBinary);
    const first = path.join(base, 'scratch-old.txt');
    fs.writeFileSync(first, 'old scratch\n');
    try {
      await uploadFile(old, {
        workspaceId,
        root,
        path: 'old.txt',
        source: first,
      });
    } finally {
      old.close();
    }
    assert.equal(fs.existsSync(path.join(stateOf(workspaceId), 'state.json')), true);

    const fresh = await connectProcess(binary);
    const second = path.join(base, 'scratch-new.txt');
    fs.writeFileSync(second, 'new scratch\n');
    try {
      await uploadFile(fresh, {
        workspaceId,
        root,
        path: 'new.txt',
        source: second,
        unmanaged: true,
      });
      assert.equal(fs.existsSync(path.join(stateOf(workspaceId), 'state.json')), false);
      assert.equal(fs.existsSync(path.join(state, `${workspaceId}.managed-legacy`)), true);
      assert.equal(fs.existsSync(path.join(state, `${workspaceId}.managed-legacy`, 'state.json')), false);
      const read = await runWorkspace(fresh, workspaceConfig(workspaceId, base), hostFor(root), {
        argv: ['sh', '-c', 'cat old.txt new.txt'],
        sync: 'auto',
        unmanaged: true,
      });
      assert.equal(read.state, 'succeeded');
      assert.equal(read.exec.stdout.toString('utf8'), 'old scratch\nnew scratch\n');
      const destination = path.join(base, 'scratch-download.txt');
      const downloaded = await downloadFile(fresh, {
        workspaceId,
        root,
        path: 'new.txt',
        dest: destination,
        unmanaged: true,
        overwrite: true,
      });
      assert.equal(fs.readFileSync(destination, 'utf8'), 'new scratch\n');
      assert.equal(downloaded.replicaId, undefined);
    } finally {
      fresh.close();
    }
  });
});
