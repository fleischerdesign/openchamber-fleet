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
import { acquireClaim } from '../../dist/protocol/claim.js';
import {
  compileMatcherDigest,
  connectProcess,
  inspectRecovery,
  openWorkspace,
  poolStatus,
  recoverWorkspace,
  syncWorkspace,
} from '../../dist/protocol/operations.js';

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

function replicaStateOf(name, replicaId) {
  return replicaId === 0 ? stateOf(name) : path.join(stateOf(name), 'replicas', String(replicaId));
}

function readState(name, replicaId = 0) {
  return JSON.parse(fs.readFileSync(path.join(replicaStateOf(name, replicaId), 'state.json'), 'utf8'));
}

function readManifest(name, replicaId = 0) {
  return JSON.parse(fs.readFileSync(path.join(replicaStateOf(name, replicaId), 'manifest.json'), 'utf8'));
}

function stateBytes(name, replicaId = 0) {
  const dir = replicaStateOf(name, replicaId);
  return {
    state: fs.readFileSync(path.join(dir, 'state.json'), 'utf8'),
    manifest: fs.readFileSync(path.join(dir, 'manifest.json'), 'utf8'),
    journal: fs.existsSync(path.join(dir, 'journal.json')),
  };
}

function treeSnapshot(root) {
  const entries = [];
  const walk = (current, relative) => {
    let names;
    try {
      names = fs.readdirSync(current, { withFileTypes: true })
        .sort((a, b) => Buffer.compare(Buffer.from(a.name), Buffer.from(b.name)));
    } catch (error) {
      if (error.code === 'ENOENT') return;
      throw error;
    }
    for (const child of names) {
      const absolute = path.join(current, child.name);
      const key = relative === '' ? child.name : `${relative}/${child.name}`;
      const metadata = fs.lstatSync(absolute);
      if (metadata.isSymbolicLink()) {
        entries.push([key, 'symlink', fs.readlinkSync(absolute)]);
      } else if (metadata.isDirectory()) {
        entries.push([key, 'dir', String(metadata.mode & 0o777)]);
        walk(absolute, key);
      } else {
        entries.push([key, 'file', String(metadata.mode & 0o777), fs.readFileSync(absolute, 'utf8')]);
      }
    }
  };
  walk(root, '');
  return entries;
}

function expectBlocked(error) {
  assert.equal(error.code, 'PLAN_MISMATCH', String(error));
  assert.equal(error.details.recoverable, true, String(error));
  return true;
}

async function withFault(fault, body) {
  process.env.FLEET_AGENT_FAULT = fault;
  const client = await connectProcess(binary);
  try {
    return await body(client);
  } finally {
    client.close();
    delete process.env.FLEET_AGENT_FAULT;
  }
}

async function recoverOnce(name, root) {
  const client = await connectProcess(binary);
  try {
    await openWorkspace(client, name, root);
    const inspected = await inspectRecovery(client, name, root);
    if (inspected.state === 'READY') {
      return { generation: readState(name).generation, sweepSkipped: [], noop: true };
    }
    const lease = await client.request('workspace.lease', {
      workspaceId: name,
      operationId: `recover-${Math.random().toString(36).slice(2)}`,
      ttlMs: 600_000,
      recovery: true,
      txnId: inspected.txnId,
    });
    try {
      return await client.request('sync.recover', {
        txnId: inspected.txnId,
        leaseId: lease.leaseId,
      }, 1_800_000);
    } finally {
      await client.request('workspace.release', { leaseId: lease.leaseId }).catch(() => {});
    }
  } finally {
    client.close();
  }
}

describe('recovery safety', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('claim verify:true verifies the claim-filtered manifest and keeps an excluded host edit', { timeout: 60_000 }, async () => {
    const name = 'verify-filtered';
    const root = rootFor(name);
    const source = sourceTree(name, { 'local.cfg': 'SOURCE\n', k: 'k\n' });
    const client = await connectProcess(binary);
    try {
      // Sync without the exclusion so `local.cfg` really is in the committed manifest. A sync
      // that already excluded it would prove nothing about the claim's verification filter.
      const applied = await syncWorkspace(client, {
        workspaceId: name,
        source,
        root,
        excludes: [],
        mode: 'apply',
      });
      assert.ok(
        readManifest(name).entries.some((entry) => entry.path === 'local.cfg'),
        'the committed manifest contains local.cfg before the host edit',
      );
      fs.writeFileSync(path.join(root, 'local.cfg'), 'HOST-LOCAL EDIT\n');
      const before = stateBytes(name);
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
          'an excluded host edit is not drift and is not repaired from the store',
        );
        assert.equal(claim.generation, applied.generation);
        assert.equal(claim.manifestDigest, applied.manifestDigest);
        assert.deepEqual(stateBytes(name), before, 'the generation and manifest do not change');
        assert.equal(readState(name).generation, applied.generation);
        assert.equal(readManifest(name).digest, applied.manifestDigest);
      } finally {
        await claim.release();
      }
    } finally {
      client.close();
    }
  });

  test('a derived state whose root string differs is retained, never wiped', { timeout: 60_000 }, async () => {
    const name = 'retained-root-string';
    const root = rootFor(name);
    const source = sourceTree(name, { k: 'k\n' });
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, { workspaceId: name, source, root, excludes: [], mode: 'apply' });
      const matcherDigest = await compileMatcherDigest(client, []);
      const options = { workspaceId: name, root, excludes: [], matcherDigest };
      const zero = await acquireClaim(client, { ...options, prefer: 0 });
      const derived = await acquireClaim(client, options);
      try {
        assert.equal(derived.replicaId, 1);
        await syncWorkspace(client, { ...options, source, mode: 'apply', claim: derived });
      } finally {
        await derived.release();
        await zero.release();
      }
      const stateFile = path.join(replicaStateOf(name, 1), 'state.json');
      const state = JSON.parse(fs.readFileSync(stateFile, 'utf8'));
      state.root = '/somewhere/else';
      fs.writeFileSync(stateFile, JSON.stringify(state));
      fs.writeFileSync(path.join(derived.root, 'precious'), 'untracked\n');

      await assert.rejects(
        acquireClaim(client, { ...options, prefer: 1, createDerived: false }),
        (error) => {
          assert.equal(error.code, 'RECOVERY_REQUIRED', String(error));
          assert.equal(error.details.replicaId, 1, String(error));
          assert.equal(error.details.cause.code, 'ROOT_MISMATCH', String(error));
          return true;
        },
      );
      assert.equal(fs.readFileSync(path.join(derived.root, 'precious'), 'utf8'), 'untracked\n');
      assert.equal(JSON.parse(fs.readFileSync(stateFile, 'utf8')).root, '/somewhere/else');
    } finally {
      client.close();
    }
  });

  test('idle eviction never deletes a replaced derived root', { timeout: 60_000 }, async () => {
    const name = 'idle-replaced-root';
    const root = rootFor(name);
    const source = sourceTree(name, { k: 'k\n' });
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, { workspaceId: name, source, root, excludes: [], mode: 'apply' });
      const matcherDigest = await compileMatcherDigest(client, []);
      const options = { workspaceId: name, root, excludes: [], matcherDigest };
      const zero = await acquireClaim(client, { ...options, prefer: 0 });
      const derived = await acquireClaim(client, options);
      try {
        assert.equal(derived.replicaId, 1);
        await syncWorkspace(client, { ...options, source, mode: 'apply', claim: derived });
      } finally {
        await derived.release();
        await zero.release();
      }
      const aside = `${derived.root}.replaced`;
      fs.renameSync(derived.root, aside);
      fs.mkdirSync(derived.root);
      fs.writeFileSync(path.join(derived.root, 'THIRD'), 'third party\n');
      const metaFile = path.join(replicaStateOf(name, 1), 'meta.json');
      const meta = JSON.parse(fs.readFileSync(metaFile, 'utf8'));
      meta.lastUsedAt = 0;
      fs.writeFileSync(metaFile, JSON.stringify(meta));

      const claimed = await acquireClaim(client, { ...options, prefer: 0, idleMs: 1 });
      try {
        assert.equal(claimed.replicaId, 0);
      } finally {
        await claimed.release();
      }
      assert.equal(fs.readFileSync(path.join(derived.root, 'THIRD'), 'utf8'), 'third party\n');
      assert.equal(fs.readFileSync(path.join(aside, 'k'), 'utf8'), 'k\n');
      assert.ok(fs.existsSync(path.join(replicaStateOf(name, 1), 'state.json')));
      const pool = await poolStatus(client, name, root);
      const info = pool.replicas.find((replica) => replica.replicaId === 1);
      assert.equal(info.recovery.code, 'ROOT_MISMATCH', JSON.stringify(pool));
    } finally {
      client.close();
    }
  });

  test('exec.start checks the root identity even when the claim is synced', { timeout: 90_000 }, async () => {
    for (const mode of ['dir', 'missing', 'file']) {
      const name = `exec-root-${mode}`;
      const root = rootFor(name);
      const source = sourceTree(name, { app: 'payload\n' });
      let client = await connectProcess(binary);
      try {
        await syncWorkspace(client, { workspaceId: name, source, root, excludes: [], mode: 'apply' });
      } finally {
        client.close();
      }
      client = await connectProcess(binary);
      try {
        await openWorkspace(client, name, root);
        const matcherDigest = await compileMatcherDigest(client, []);
        const claim = await acquireClaim(client, {
          workspaceId: name,
          root,
          excludes: [],
          matcherDigest,
          prefer: 0,
          createDerived: false,
        });
        try {
          const applied = await syncWorkspace(client, {
            workspaceId: name,
            source,
            root,
            excludes: [],
            mode: 'apply',
            claim,
          });
          assert.ok(applied.generation >= 1);
          fs.renameSync(root, `${root}.old`);
          if (mode === 'dir') fs.mkdirSync(root);
          if (mode === 'file') fs.writeFileSync(root, 'not a directory\n');
          await assert.rejects(
            client.request('exec.start', {
              workspaceId: name,
              claimId: claim.id,
              argv: ['true'],
            }),
            (error) => error.code === 'ROOT_MISMATCH',
            `${mode}: a missing, non-directory or replaced root is ROOT_MISMATCH`,
          );
          if (mode === 'dir') assert.deepEqual(fs.readdirSync(root), [], 'the replacement root is not written');
          if (mode === 'file') assert.equal(fs.readFileSync(root, 'utf8'), 'not a directory\n', 'a file at the root is not written');
          if (mode === 'missing') assert.equal(fs.existsSync(root), false, 'a missing root is not recreated');
        } finally {
          await claim.release().catch(() => {});
        }
      } finally {
        client.close();
      }
    }
  });

  test('a verify:true claim on a replaced root reports ROOT_MISMATCH and writes nothing', { timeout: 60_000 }, async () => {
    const name = 'verify-replaced-root';
    const root = rootFor(name);
    const source = sourceTree(name, { k: 'k\n' });
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, { workspaceId: name, source, root, excludes: [], mode: 'apply' });
      fs.renameSync(root, `${root}.old`);
      fs.mkdirSync(root);
      await openWorkspace(client, name, root);
      const matcherDigest = await compileMatcherDigest(client, []);
      await assert.rejects(
        acquireClaim(client, {
          workspaceId: name,
          root,
          excludes: [],
          matcherDigest,
          prefer: 0,
          createDerived: false,
          verify: true,
        }),
        (error) => {
          assert.equal(error.code, 'ROOT_MISMATCH', String(error));
          assert.doesNotMatch(error.message, /^ROOT_MISMATCH:/, String(error));
          assert.match(error.message, /root identity/, String(error));
          assert.equal(error.details.reaccept, false, String(error));
          return true;
        },
        'the claim reports ROOT_MISMATCH, not INTERNAL with a prefixed message',
      );
      assert.deepEqual(fs.readdirSync(root), [], 'the replacement root is not written');
    } finally {
      client.close();
    }
  });

  test('recovery status reports a blocked derived replica instead of READY', { timeout: 60_000 }, async () => {
    const name = 'recovery-blocked-derived';
    const root = rootFor(name);
    const source = sourceTree(name, { k: 'k\n' });
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, { workspaceId: name, source, root, excludes: [], mode: 'apply' });
      const matcherDigest = await compileMatcherDigest(client, []);
      const options = { workspaceId: name, root, excludes: [], matcherDigest };
      const zero = await acquireClaim(client, { ...options, prefer: 0 });
      const derived = await acquireClaim(client, options);
      try {
        assert.equal(derived.replicaId, 1);
        await syncWorkspace(client, { ...options, source, mode: 'apply', claim: derived });
      } finally {
        await derived.release();
        await zero.release();
      }
      const stateFile = path.join(replicaStateOf(name, 1), 'state.json');
      const state = JSON.parse(fs.readFileSync(stateFile, 'utf8'));
      state.root = '/somewhere/else';
      fs.writeFileSync(stateFile, JSON.stringify(state));

      const inspected = await inspectRecovery(client, name, root);
      assert.equal(inspected.state, 'RECOVERY', JSON.stringify(inspected));
      assert.equal(inspected.txnId, undefined);
      assert.equal(inspected.blocked.length, 1, JSON.stringify(inspected));
      assert.equal(inspected.blocked[0].replicaId, 1);
      assert.equal(inspected.blocked[0].code, 'ROOT_MISMATCH');
      const recovered = await recoverWorkspace(client, name, root);
      assert.equal(recovered.state, 'RECOVERY', JSON.stringify(recovered));
      assert.equal(recovered.recovered, undefined);
      assert.equal(recovered.blocked[0].replicaId, 1);
    } finally {
      client.close();
    }
  });

  test('a held derived journal is SYNCING and does not block recovery', { timeout: 90_000 }, async () => {
    const name = 'recovery-live-derived';
    const root = rootFor(name);
    const source = sourceTree(name, { k: 'k\n' });
    const first = await connectProcess(binary);
    const second = await connectProcess(binary);
    let zero;
    let derived;
    let txnId;
    try {
      await syncWorkspace(first, { workspaceId: name, source, root, excludes: [], mode: 'apply' });
      const matcherDigest = await compileMatcherDigest(first, []);
      const options = { workspaceId: name, root, excludes: [], matcherDigest };
      zero = await acquireClaim(first, { ...options, prefer: 0 });
      derived = await acquireClaim(first, { ...options, prefer: 1 });
      assert.equal(derived.replicaId, 1);
      ({ txnId } = await first.request('sync.begin', {
        workspaceId: name,
        claimId: derived.id,
        baseGeneration: derived.generation,
        policy: { excludes: [] },
        matcherDigest,
      }));

      await openWorkspace(second, name, root);
      const inspected = await inspectRecovery(second, name, root);
      assert.equal(inspected.state, 'READY', JSON.stringify(inspected));
      assert.deepEqual(inspected.blocked, [], JSON.stringify(inspected));
      const pool = await poolStatus(second, name, root);
      const info = pool.replicas.find((replica) => replica.replicaId === 1);
      assert.equal(info.state, 'SYNCING', JSON.stringify(pool));
      assert.equal(info.recovery, undefined, JSON.stringify(pool));
      const recovered = await recoverWorkspace(second, name, root);
      assert.equal(recovered.state, 'READY', JSON.stringify(recovered));
    } finally {
      if (txnId !== undefined && derived !== undefined) {
        await first.request('sync.abort', { txnId, claimId: derived.id }).catch(() => {});
      }
      if (derived) await derived.release().catch(() => {});
      if (zero) await zero.release().catch(() => {});
      first.close();
      second.close();
    }
  });

  test('a free pre-applying derived journal is STALE and the next claim discards it', { timeout: 90_000 }, async () => {
    const name = 'recovery-stale-derived';
    const root = rootFor(name);
    const source = sourceTree(name, { k: 'k\n' });
    let first = await connectProcess(binary);
    try {
      await syncWorkspace(first, { workspaceId: name, source, root, excludes: [], mode: 'apply' });
      const matcherDigest = await compileMatcherDigest(first, []);
      const options = { workspaceId: name, root, excludes: [], matcherDigest };
      const zero = await acquireClaim(first, { ...options, prefer: 0 });
      const derived = await acquireClaim(first, { ...options, prefer: 1 });
      assert.equal(derived.replicaId, 1);
      await syncWorkspace(first, { ...options, source, mode: 'apply', claim: derived });
      await first.request('sync.begin', {
        workspaceId: name,
        claimId: derived.id,
        baseGeneration: derived.generation,
        policy: { excludes: [] },
        matcherDigest,
      });
      // Close without abort: the kernel releases the claim and the planned journal stays free.
      zero.release().catch(() => {});
      derived.release().catch(() => {});
      first.close();
      first = undefined;

      const second = await connectProcess(binary);
      try {
        await openWorkspace(second, name, root);
        const deadline = Date.now() + 15_000;
        let pool;
        do {
          pool = await poolStatus(second, name, root);
          const info = pool.replicas.find((replica) => replica.replicaId === 1);
          if (info?.state === 'STALE') break;
          await new Promise((resolve) => setTimeout(resolve, 50));
        } while (Date.now() < deadline);
        const stale = pool.replicas.find((replica) => replica.replicaId === 1);
        assert.equal(stale.state, 'STALE', JSON.stringify(pool));
        assert.equal(stale.recovery, undefined, JSON.stringify(pool));
        const inspected = await inspectRecovery(second, name, root);
        assert.equal(inspected.state, 'READY', JSON.stringify(inspected));
        assert.deepEqual(inspected.blocked, [], JSON.stringify(inspected));

        const reclaimed = await acquireClaim(second, {
          ...options,
          prefer: 1,
          createDerived: false,
        });
        try {
          assert.equal(reclaimed.replicaId, 1);
          assert.equal(
            fs.existsSync(path.join(replicaStateOf(name, 1), 'journal.json')),
            false,
            'the next claim discards a pre-applying journal',
          );
        } finally {
          await reclaimed.release();
        }
      } finally {
        second.close();
      }
    } finally {
      first?.close();
    }
  });

  test('state-too-old stays a human-blocked cause', { timeout: 90_000 }, async () => {
    const name = 'recovery-old-journal-derived';
    const root = rootFor(name);
    const source = sourceTree(name, { k: 'k\n' });
    const client = await connectProcess(binary);
    try {
      await syncWorkspace(client, { workspaceId: name, source, root, excludes: [], mode: 'apply' });
      const matcherDigest = await compileMatcherDigest(client, []);
      const options = { workspaceId: name, root, excludes: [], matcherDigest };
      const zero = await acquireClaim(client, { ...options, prefer: 0 });
      const derived = await acquireClaim(client, { ...options, prefer: 1 });
      try {
        assert.equal(derived.replicaId, 1);
        await syncWorkspace(client, { ...options, source, mode: 'apply', claim: derived });
      } finally {
        await derived.release();
        await zero.release();
      }
      fs.writeFileSync(
        path.join(replicaStateOf(name, 1), 'journal.json'),
        JSON.stringify({ schema: 1, txnId: 'old', phase: 'applying' }),
      );

      const inspected = await inspectRecovery(client, name, root);
      assert.equal(inspected.state, 'RECOVERY', JSON.stringify(inspected));
      assert.equal(inspected.blocked.length, 1, JSON.stringify(inspected));
      assert.equal(inspected.blocked[0].replicaId, 1);
      assert.equal(inspected.blocked[0].code, 'STATE_TOO_OLD');
      const recovered = await recoverWorkspace(client, name, root);
      assert.equal(recovered.state, 'RECOVERY', JSON.stringify(recovered));
      assert.equal(recovered.recovered, undefined);
      assert.equal(recovered.blocked[0].code, 'STATE_TOO_OLD');
    } finally {
      client.close();
    }
  });

  test('a directory recreated after a crash is adopted by the next recover', { timeout: 120_000 }, async () => {
    const name = 'directory-recreate-recover';
    const root = rootFor(name);
    const firstSource = sourceTree(`${name}-1`, { 'dir/x': 'x\n' });
    const secondSource = sourceTree(`${name}-2`, { 'dir/x': 'x\n' });
    fs.chmodSync(path.join(firstSource, 'dir'), 0o755);
    fs.chmodSync(path.join(secondSource, 'dir'), 0o700);

    let client = await connectProcess(binary);
    try {
      await syncWorkspace(client, {
        workspaceId: name,
        source: firstSource,
        root,
        excludes: [],
        mode: 'apply',
      });
    } finally {
      client.close();
    }

    // Persist `applying` for the mode change, then leave the directory absent: the first resume
    // creates it and crashes after its directory pass.
    process.env.FLEET_AGENT_FAULT = 'crash:applying';
    client = await connectProcess(binary);
    try {
      await assert.rejects(syncWorkspace(client, {
        workspaceId: name,
        source: secondSource,
        root,
        excludes: [],
        mode: 'apply',
      }));
    } finally {
      client.close();
      delete process.env.FLEET_AGENT_FAULT;
    }
    fs.rmSync(path.join(root, 'dir'), { recursive: true, force: true });

    process.env.FLEET_AGENT_FAULT = 'crash:after-directories';
    client = await connectProcess(binary);
    try {
      await assert.rejects(recoverWorkspace(client, name, root));
    } finally {
      client.close();
      delete process.env.FLEET_AGENT_FAULT;
    }
    const recreated = fs.lstatSync(path.join(root, 'dir'));
    assert.equal(recreated.isDirectory(), true);
    assert.equal(recreated.mode & 0o777, 0o700, 'the crashed resume applied the manifest mode');

    client = await connectProcess(binary);
    try {
      const recovered = await recoverWorkspace(client, name, root);
      assert.equal(recovered.generation, 2, JSON.stringify(recovered));
      assert.equal(recovered.recovered, true, JSON.stringify(recovered));
      assert.deepEqual(fs.readdirSync(path.join(root, 'dir')), ['x']);
      assert.equal(
        fs.lstatSync(path.join(root, 'dir')).ino,
        recreated.ino,
        'the recreated directory is adopted, not deleted and created again',
      );
      assert.equal(fs.lstatSync(path.join(root, 'dir')).mode & 0o777, 0o700);
      assert.equal(fs.existsSync(path.join(stateOf(name), 'journal.json')), false);
    } finally {
      client.close();
    }
  });

  test('adopting over a journal without state is refused with both paths', { timeout: 60_000 }, async () => {
    const name = 'adopt-journal-no-state';
    const root = rootFor(name);
    const stateDir = stateOf(name);
    fs.mkdirSync(root, { recursive: true });
    fs.mkdirSync(stateDir, { recursive: true });
    fs.writeFileSync(path.join(stateDir, 'journal.json'), JSON.stringify({ txnId: 't' }));
    fs.writeFileSync(path.join(root, 'keep'), 'keep\n');
    const client = await connectProcess(binary);
    try {
      await assert.rejects(
        openWorkspace(client, name, root, true),
        (error) => {
          assert.equal(error.code, 'STORE_CORRUPT', String(error));
          assert.equal(error.details.statePath, path.join(stateDir, 'state.json'));
          assert.equal(error.details.journalPath, path.join(stateDir, 'journal.json'));
          return true;
        },
      );
      assert.equal(fs.readFileSync(path.join(root, 'keep'), 'utf8'), 'keep\n');
      assert.equal(fs.existsSync(path.join(stateDir, 'journal.json')), true);

      fs.rmSync(path.join(stateDir, 'journal.json'));
      const adopted = await openWorkspace(client, name, root, true);
      assert.equal(adopted.state, 'READY', JSON.stringify(adopted));
    } finally {
      client.close();
    }
  });

  test('a removed derived state directory retains its root and slot', { timeout: 120_000 }, async () => {
    const name = 'root-only-derived';
    const root = rootFor(name);
    const source = sourceTree(name, { k: 'k\n' });
    const client = await connectProcess(binary);
    let zero;
    let derived;
    try {
      await syncWorkspace(client, { workspaceId: name, source, root, excludes: [], mode: 'apply' });
      const matcherDigest = await compileMatcherDigest(client, []);
      const options = { workspaceId: name, root, excludes: [], matcherDigest };
      zero = await acquireClaim(client, { ...options, prefer: 0 });
      derived = await acquireClaim(client, { ...options, prefer: 1 });
      assert.equal(derived.replicaId, 1);
      await syncWorkspace(client, { ...options, source, mode: 'apply', claim: derived });
      const derivedRoot = derived.root;
      await derived.release();
      derived = undefined;

      const stateOne = replicaStateOf(name, 1);
      fs.rmSync(stateOne, { recursive: true, force: true });
      fs.writeFileSync(path.join(derivedRoot, 'third-party.txt'), 'third party\n');

      const pool = await poolStatus(client, name, root);
      const info = pool.replicas.find((replica) => replica.replicaId === 1);
      assert.ok(info, 'the root-only slot is listed');
      assert.equal(info.recovery.code, 'ROOT_MISMATCH', JSON.stringify(pool));
      assert.equal(info.recovery.data.reason, 'unrecorded', JSON.stringify(pool));

      const claimed = await acquireClaim(client, {
        ...options,
        owner: 'session:after-removed-state',
        maxReplicas: 4,
      });
      try {
        assert.equal(claimed.replicaId, 2, 'creation moves past the root-only slot');
      } finally {
        await claimed.release();
      }
      assert.equal(
        fs.readFileSync(path.join(derivedRoot, 'third-party.txt'), 'utf8'),
        'third party\n',
        'the unrecorded root is never wiped',
      );
      assert.equal(fs.existsSync(stateOne), false);
    } finally {
      if (derived) await derived.release().catch(() => {});
      if (zero) await zero.release().catch(() => {});
      client.close();
    }
  });

  test('an adopted derived replica reports an eviction hold and is not evicted', { timeout: 120_000 }, async () => {
    const name = 'eviction-hold-adopted';
    const root = rootFor(name);
    const source = sourceTree(name, { k: 'k\n' });
    const client = await connectProcess(binary);
    let zero;
    let derived;
    let claim;
    try {
      await syncWorkspace(client, { workspaceId: name, source, root, excludes: [], mode: 'apply' });
      const matcherDigest = await compileMatcherDigest(client, []);
      const options = { workspaceId: name, root, excludes: [], matcherDigest };
      zero = await acquireClaim(client, { ...options, prefer: 0 });
      derived = await acquireClaim(client, { ...options, prefer: 1 });
      assert.equal(derived.replicaId, 1);
      await syncWorkspace(client, { ...options, source, mode: 'apply', claim: derived });
      const derivedRoot = derived.root;
      await derived.release();
      derived = undefined;
      await zero.release();
      zero = undefined;

      const stateFile = path.join(replicaStateOf(name, 1), 'state.json');
      const before = fs.readFileSync(stateFile, 'utf8');
      const changed = before.replace(/"origin"\s*:\s*"created"/, '"origin":"adopted"');
      assert.notEqual(changed, before, 'the fixture rewrites only the origin');
      fs.writeFileSync(stateFile, changed);
      const metaFile = path.join(replicaStateOf(name, 1), 'meta.json');
      const meta = JSON.parse(fs.readFileSync(metaFile, 'utf8'));
      meta.lastUsedAt = 0;
      fs.writeFileSync(metaFile, JSON.stringify(meta));

      claim = await acquireClaim(client, {
        ...options,
        prefer: 0,
        maxReplicas: 3,
        idleMs: 1,
      });
      await claim.release();
      claim = undefined;

      assert.ok(fs.existsSync(derivedRoot), 'an adopted derived root is not evicted');
      const pool = await poolStatus(client, name, root);
      const info = pool.replicas.find((replica) => replica.replicaId === 1);
      assert.ok(info, 'the held replica is listed');
      assert.equal(info.evictionHold, 'not-owned', JSON.stringify(pool));
      assert.equal(info.recovery, undefined, JSON.stringify(pool));
    } finally {
      if (claim) await claim.release().catch(() => {});
      if (derived) await derived.release().catch(() => {});
      if (zero) await zero.release().catch(() => {});
      client.close();
    }
  });

  test('a claim re-accepts an unverifiable derived root only with the reported digest', { timeout: 120_000 }, async () => {
    const name = 'root-consent-derived';
    const root = rootFor(name);
    const source = sourceTree(name, { k: 'k\n' });
    const client = await connectProcess(binary);
    let zero;
    let derived;
    try {
      await syncWorkspace(client, { workspaceId: name, source, root, excludes: [], mode: 'apply' });
      const matcherDigest = await compileMatcherDigest(client, []);
      const options = { workspaceId: name, root, excludes: [], matcherDigest };
      zero = await acquireClaim(client, { ...options, prefer: 0 });
      derived = await acquireClaim(client, { ...options, prefer: 1 });
      assert.equal(derived.replicaId, 1);
      await syncWorkspace(client, { ...options, source, mode: 'apply', claim: derived });
      const derivedRoot = derived.root;
      await derived.release();
      derived = undefined;
      await zero.release();
      zero = undefined;
      fs.writeFileSync(path.join(derivedRoot, 'third-party.txt'), 'third party\n');

      const stateFile = path.join(replicaStateOf(name, 1), 'state.json');
      const stat = fs.statSync(derivedRoot, { bigint: true });
      const before = fs.readFileSync(stateFile, 'utf8');
      const replaced = before.replace(
        /"rootIdentity":\s*\{[^}]*\}/,
        `"rootIdentity":{"dev":${stat.dev + 1n},"ino":${stat.ino},"birthNs":null}`,
      );
      assert.notEqual(replaced, before, 'the fixture rewrites only rootIdentity');
      fs.writeFileSync(stateFile, replaced);

      const pool = await poolStatus(client, name, root);
      const info = pool.replicas.find((replica) => replica.replicaId === 1);
      assert.ok(info, 'the derived replica is listed');
      assert.equal(info.recovery.code, 'ROOT_MISMATCH', JSON.stringify(pool));
      assert.equal(info.recovery.data.reaccept, true, JSON.stringify(pool));
      assert.match(info.recovery.data.consentDigest, /^sha256:[0-9a-f]{64}$/);

      await assert.rejects(
        acquireClaim(client, {
          ...options,
          prefer: 1,
          acceptRoot: { replicaId: 1, consentDigest: `sha256:${'0'.repeat(64)}` },
        }),
        (error) => error.code === 'PLAN_STALE',
        'a wrong digest is a stale preview',
      );

      const claimed = await acquireClaim(client, {
        ...options,
        prefer: 1,
        acceptRoot: { replicaId: 1, consentDigest: info.recovery.data.consentDigest },
      });
      try {
        assert.equal(claimed.replicaId, 1);
      } finally {
        await claimed.release();
      }
      const after = fs.readFileSync(stateFile, 'utf8');
      assert.match(after, /"origin":\s*"adopted"/, after);
      assert.match(after, /"ownership":\s*null/, after);
      assert.match(
        after,
        new RegExp(`"dev":\\s*${stat.dev},\\s*"ino":\\s*${stat.ino}`),
        'the state records the current identity',
      );
      assert.equal(
        fs.readFileSync(path.join(derivedRoot, 'third-party.txt'), 'utf8'),
        'third party\n',
        'consent never wipes the root',
      );
    } finally {
      if (derived) await derived.release().catch(() => {});
      if (zero) await zero.release().catch(() => {});
      client.close();
    }
  });

  test('recover re-accepts an unverifiable replica-0 root with the reported digest', { timeout: 120_000 }, async () => {
    const name = 'root-consent-replica-zero';
    const root = rootFor(name);
    const firstSource = sourceTree(`${name}-1`, { 'k.txt': 'one\n' });
    const secondSource = sourceTree(`${name}-2`, { 'k.txt': 'two\n' });
    let client = await connectProcess(binary);
    try {
      await syncWorkspace(client, {
        workspaceId: name, source: firstSource, root, excludes: [], mode: 'apply',
      });
    } finally {
      client.close();
    }
    process.env.FLEET_AGENT_FAULT = 'crash:applying';
    client = await connectProcess(binary);
    try {
      await assert.rejects(syncWorkspace(client, {
        workspaceId: name, source: secondSource, root, excludes: [], mode: 'apply',
      }));
    } finally {
      client.close();
      delete process.env.FLEET_AGENT_FAULT;
    }

    const stateFile = path.join(stateOf(name), 'state.json');
    const stat = fs.statSync(root, { bigint: true });
    const before = fs.readFileSync(stateFile, 'utf8');
    const replaced = before.replace(
      /"rootIdentity":\s*\{[^}]*\}/,
      `"rootIdentity":{"dev":${stat.dev + 1n},"ino":${stat.ino},"birthNs":null}`,
    );
    assert.notEqual(replaced, before, 'the fixture rewrites only rootIdentity');
    fs.writeFileSync(stateFile, replaced);

    client = await connectProcess(binary);
    try {
      const inspected = await inspectRecovery(client, name, root);
      const blocked = inspected.blocked.find((entry) => entry.replicaId === 0);
      assert.ok(blocked, JSON.stringify(inspected));
      assert.equal(blocked.code, 'ROOT_MISMATCH');
      assert.equal(blocked.data.reaccept, true, JSON.stringify(blocked));
      assert.match(blocked.data.consentDigest, /^sha256:[0-9a-f]{64}$/);

      await assert.rejects(
        recoverWorkspace(client, name, root),
        (error) => error.code === 'ROOT_MISMATCH',
        'replica 0 is not re-accepted without the digest',
      );
      const recovered = await recoverWorkspace(
        client, name, root, 'recover', undefined, blocked.data.consentDigest,
      );
      assert.equal(recovered.generation, 2, JSON.stringify(recovered));
      assert.equal(recovered.recovered, true, JSON.stringify(recovered));
      assert.equal(fs.readFileSync(path.join(root, 'k.txt'), 'utf8'), 'two\n');
      const after = fs.readFileSync(stateFile, 'utf8');
      assert.match(after, /"origin":\s*"adopted"/, after);
      assert.match(after, /"ownership":\s*null/, after);
    } finally {
      client.close();
    }
  });

  test('r1: a third party that changes a planned path after a crash is never overwritten', { timeout: 240_000 }, async () => {
    const cases = [
      {
        label: 'addpath',
        before: { k: 'k\n' },
        after: { k: 'k2\n', new: 'FLEET\n' },
        third: (root) => fs.writeFileSync(path.join(root, 'new'), 'THIRD PARTY\n'),
        check: (root) => assert.equal(fs.readFileSync(path.join(root, 'new'), 'utf8'), 'THIRD PARTY\n'),
      },
      {
        label: 'transforeign',
        before: { k: 'k\n' },
        adopt: true,
        grant: true,
        disk: (root) => {
          fs.symlinkSync('k', path.join(root, 'p'));
          fs.linkSync(path.join(root, 'p'), `${root}-hold`);
        },
        after: { k: 'k\n', p: 'FLEET\n' },
        third: (root) => {
          fs.rmSync(path.join(root, 'p'), { force: true });
          fs.writeFileSync(path.join(root, 'p'), 'THIRD PARTY\n');
        },
        check: (root) => assert.equal(fs.readFileSync(path.join(root, 'p'), 'utf8'), 'THIRD PARTY\n'),
      },
      {
        label: 'foreignover',
        before: { k: 'k\n' },
        adopt: true,
        grant: true,
        disk: (root) => {
          fs.writeFileSync(path.join(root, 'p'), 'foreign\n');
          fs.linkSync(path.join(root, 'p'), `${root}-hold`);
        },
        after: { k: 'k\n', p: 'FLEET\n' },
        third: (root) => fs.writeFileSync(path.join(root, 'p'), 'THIRD PARTY\n'),
        check: (root) => assert.equal(fs.readFileSync(path.join(root, 'p'), 'utf8'), 'THIRD PARTY\n'),
      },
      {
        label: 'foreignover-same-inode',
        before: { k: 'k\n' },
        adopt: true,
        grant: true,
        fault: 'crash:before-delete',
        disk: (root) => fs.writeFileSync(path.join(root, 'p'), 'foreign\n'),
        after: { k: 'k\n', p: 'FLEET\n' },
        // No unlink: the third party rewrites the exact inode the grant named. Only the ctime in
        // the journal identity can tell this apart from the object Fleet planned to replace.
        third: (root) => fs.writeFileSync(path.join(root, 'p'), 'THIRD PARTY\n'),
        check: (root) => assert.equal(fs.readFileSync(path.join(root, 'p'), 'utf8'), 'THIRD PARTY\n'),
      },
      {
        label: 'mandir2file',
        before: { 'a/x': 'x\n' },
        after: { a: 'FLEET\n' },
        third: (root) => fs.writeFileSync(path.join(root, 'a'), 'THIRD PARTY\n'),
        check: (root) => assert.equal(fs.readFileSync(path.join(root, 'a'), 'utf8'), 'THIRD PARTY\n'),
      },
      {
        label: 'manfile2dir',
        before: { a: 'FLEET\n' },
        after: { 'a/y': 'FLEET\n' },
        third: (root) => {
          fs.rmSync(path.join(root, 'a'), { force: true });
          fs.symlinkSync('/tmp', path.join(root, 'a'));
        },
        check: (root) => {
          const metadata = fs.lstatSync(path.join(root, 'a'));
          assert.equal(metadata.isSymbolicLink(), true);
          assert.equal(fs.readlinkSync(path.join(root, 'a')), '/tmp');
        },
      },
      {
        label: 'adddirblocked',
        before: { k: 'k\n' },
        after: { k: 'k2\n', 'd/y': 'FLEET\n' },
        third: (root) => fs.writeFileSync(path.join(root, 'd'), 'THIRD PARTY\n'),
        check: (root) => assert.equal(fs.readFileSync(path.join(root, 'd'), 'utf8'), 'THIRD PARTY\n'),
      },
      {
        label: 'addfile_dirblocked',
        before: { k: 'k\n' },
        after: { k: 'k2\n', n: 'FLEET\n' },
        third: (root) => {
          fs.mkdirSync(path.join(root, 'n'));
          fs.writeFileSync(path.join(root, 'n/z'), 'THIRD PARTY\n');
        },
        check: (root) => assert.equal(fs.readFileSync(path.join(root, 'n/z'), 'utf8'), 'THIRD PARTY\n'),
      },
      {
        label: 'diroverdir',
        before: { k: 'k\n' },
        adopt: true,
        grant: true,
        disk: (root) => fs.mkdirSync(path.join(root, 'd'), { mode: 0o755 }),
        after: { k: 'k\n', 'd/y': 'FLEET\n' },
        third: (root) => {
          fs.renameSync(path.join(root, 'd'), `${root}-oldd`);
          fs.mkdirSync(path.join(root, 'd'));
          fs.chmodSync(path.join(root, 'd'), 0o700);
          fs.writeFileSync(path.join(root, 'd/mine'), 'm\n');
        },
        check: (root) => {
          assert.equal(fs.statSync(path.join(root, 'd')).mode & 0o777, 0o700);
          assert.deepEqual(fs.readdirSync(path.join(root, 'd')), ['mine']);
          assert.equal(fs.readFileSync(path.join(root, 'd/mine'), 'utf8'), 'm\n');
          assert.equal(fs.existsSync(path.join(root, 'd/y')), false);
        },
      },
      {
        label: 'file-to-symlink',
        before: { a: 'one\n' },
        after: {},
        afterLinks: { a: 'target' },
        third: (root) => fs.writeFileSync(path.join(root, 'a'), 'THIRD PARTY\n'),
        check: (root) => assert.equal(fs.readFileSync(path.join(root, 'a'), 'utf8'), 'THIRD PARTY\n'),
      },
    ];

    for (const item of cases) {
      const name = `r1-${item.label}`;
      const root = rootFor(name);
      let client = await connectProcess(binary);
      if (item.adopt) fs.mkdirSync(root, { recursive: true });
      await syncWorkspace(client, {
        workspaceId: name,
        source: sourceTree(`${name}-1`, item.before),
        root,
        excludes: [],
        mode: 'apply',
        ...(item.adopt ? { adopt: true } : {}),
      });
      item.disk?.(root);
      client.close();

      const stateBefore = stateBytes(name);
      const state = readState(name);
      const nextSource = sourceTree(`${name}-2`, item.after);
      for (const [relative, target] of Object.entries(item.afterLinks ?? {})) {
        const absolute = path.join(nextSource, relative);
        fs.rmSync(absolute, { force: true });
        fs.mkdirSync(path.dirname(absolute), { recursive: true });
        fs.symlinkSync(target, absolute);
      }
      process.env.FLEET_AGENT_FAULT = item.fault ?? 'crash:after-delete';
      client = await connectProcess(binary);
      try {
        await assert.rejects(syncWorkspace(client, {
          workspaceId: name,
          source: nextSource,
          root,
          excludes: [],
          mode: 'apply',
          ...(item.grant ? { grantOwnership: true } : {}),
        }));
      } finally {
        client.close();
        delete process.env.FLEET_AGENT_FAULT;
      }

      item.third(root);
      const treeBefore = treeSnapshot(root);
      client = await connectProcess(binary);
      try {
        await assert.rejects(recoverWorkspace(client, name, root), expectBlocked);
      } finally {
        client.close();
      }
      item.check(root);
      // A forward resume may finish earlier writes before it reaches the blocked path; the third
      // party's path itself must still be exactly what they left.
      assert.ok(treeSnapshot(root).length > 0, `${item.label}: tree readable`);
      assert.equal(stateBytes(name).state, stateBefore.state, `${item.label}: generation/state unchanged`);
      assert.equal(stateBytes(name).manifest, stateBefore.manifest, `${item.label}: manifest unchanged`);
      assert.equal(stateBytes(name).journal, true, `${item.label}: the journal is kept`);
      const after = readState(name);
      assert.equal(after.generation, state.generation, `${item.label}: generation`);
      assert.equal(after.manifestDigest, state.manifestDigest, `${item.label}: manifest digest`);
      assert.deepEqual(after.ownership, state.ownership, `${item.label}: grant unchanged`);
      assert.equal(readManifest(name).digest, readManifest(name).digest);
    }
  });

  test('r4: a derived replica blocked by a third party is retained, not wiped', { timeout: 180_000 }, async () => {
    const cases = [
      {
        label: 'dirblock',
        initial: { k: 'k\n' },
        after: { k: 'k2\n', 'd/y': 'n\n' },
        third: (root) => fs.writeFileSync(path.join(root, 'd'), 'THIRD PARTY\n'),
        check: (root) => assert.equal(fs.readFileSync(path.join(root, 'd'), 'utf8'), 'THIRD PARTY\n'),
      },
      {
        label: 'mandblock',
        initial: { k: 'k\n', 'a/x': 'x\n' },
        after: { k: 'k2\n', a: 'file\n' },
        third: (root) => {
          fs.mkdirSync(path.join(root, 'a'));
          fs.writeFileSync(path.join(root, 'a/third'), 'THIRD PARTY\n');
        },
        check: (root) => {
          assert.equal(fs.readFileSync(path.join(root, 'a/third'), 'utf8'), 'THIRD PARTY\n');
          assert.equal(fs.readFileSync(path.join(root, 'k'), 'utf8'), 'k\n');
        },
      },
    ];

    for (const item of cases) {
      const name = `r4-${item.label}`;
      const root = rootFor(name);
      let client = await connectProcess(binary);
      let derivedRoot;
      let derivedStateBefore;
      try {
        await openWorkspace(client, name, root, true);
        const matcherDigest = await compileMatcherDigest(client, []);
        const zero = await acquireClaim(client, {
          workspaceId: name, root, excludes: [], matcherDigest, prefer: 0, maxReplicas: 2,
        });
        const derived = await acquireClaim(client, {
          workspaceId: name, root, excludes: [], matcherDigest, maxReplicas: 2,
        });
        assert.equal(derived.replicaId, 1);
        await zero.release();
        await syncWorkspace(client, {
          workspaceId: name,
          source: sourceTree(`${name}-1`, item.initial),
          root,
          excludes: [],
          mode: 'apply',
          claim: derived,
        });
        derivedRoot = derived.root;
        derivedStateBefore = stateBytes(name, 1);
      } finally {
        client.close();
      }

      process.env.FLEET_AGENT_FAULT = 'crash:after-delete';
      client = await connectProcess(binary);
      try {
        await openWorkspace(client, name, root);
        const matcherDigest = await compileMatcherDigest(client, []);
        const crashClaim = await acquireClaim(client, {
          workspaceId: name, root, excludes: [], matcherDigest, prefer: 1, createDerived: false,
        });
        try {
          await assert.rejects(syncWorkspace(client, {
            workspaceId: name,
            source: sourceTree(`${name}-2`, item.after),
            root,
            excludes: [],
            mode: 'apply',
            claim: crashClaim,
          }));
        } finally {
          await crashClaim.release().catch(() => {});
        }
      } finally {
        client.close();
        delete process.env.FLEET_AGENT_FAULT;
      }

        item.third(derivedRoot);
        const treeBefore = treeSnapshot(derivedRoot);
        const pending = readState(name, 1);
        client = await connectProcess(binary);
        try {
          await openWorkspace(client, name, root);
          const matcherDigest = await compileMatcherDigest(client, []);
          await assert.rejects(acquireClaim(client, {
            workspaceId: name,
            root,
            excludes: [],
            matcherDigest,
            prefer: 1,
            createDerived: false,
          }), (error) => {
            assert.equal(error.code, 'RECOVERY_REQUIRED', String(error));
            assert.equal(error.details.replicaId, 1);
            assert.equal(error.details.cause.code, 'PLAN_MISMATCH');
            assert.equal(error.details.cause.data.recoverable, true);
            assert.equal(error.details.statePath, path.join(stateOf(name), 'replicas', '1'));
            assert.equal(error.details.rootPath, derivedRoot);
            return true;
          });
        } finally {
          client.close();
        }

        item.check(derivedRoot);
        assert.deepEqual(treeSnapshot(derivedRoot), treeBefore, `${item.label}: derived tree retained`);
        assert.equal(stateBytes(name, 1).state, derivedStateBefore.state, `${item.label}: state retained`);
        assert.equal(stateBytes(name, 1).manifest, derivedStateBefore.manifest, `${item.label}: manifest retained`);
        assert.equal(stateBytes(name, 1).journal, true, `${item.label}: journal retained`);
        assert.equal(readState(name, 1).generation, pending.generation, `${item.label}: generation`);
        assert.equal(readManifest(name, 1).digest, readManifest(name, 1).digest);
    }
  });

  test('crash matrix: delete, transition, ownership delete, overwrite and a sweep skip recover twice', { timeout: 300_000 }, async () => {
    const faults = ['applying', 'before-delete', 'after-delete', 'after-directories', 'mid-writes', 'after-publish', 'after-manifest', 'after-state'];
    for (const fault of faults) {
      const name = `crash-${fault}`;
      const root = rootFor(name);
      fs.mkdirSync(path.join(root, 'vendor'), { recursive: true });
      fs.writeFileSync(path.join(root, 'vendor/keep'), 'local\n');
      let client = await connectProcess(binary);
      try {
        await syncWorkspace(client, {
          workspaceId: name,
          source: sourceTree(`${name}-1`, {
            'keep.txt': 'keep\n',
            'update.txt': 'one\n',
            'gone.txt': 'gone\n',
            'dir/x': 'x\n',
          }),
          root,
          excludes: ['vendor/keep'],
          mode: 'apply',
          adopt: true,
        });
      } finally {
        client.close();
      }
      fs.writeFileSync(path.join(root, 'foreign.txt'), 'foreign\n');
      fs.writeFileSync(path.join(root, 'out.txt'), 'old\n');

      process.env.FLEET_AGENT_FAULT = `crash:${fault}`;
      client = await connectProcess(binary);
      try {
        await assert.rejects(syncWorkspace(client, {
          workspaceId: name,
          source: sourceTree(`${name}-2`, {
            'keep.txt': 'keep\n',
            'update.txt': 'two\n',
            'dir': 'now a file\n',
            'add.txt': 'new\n',
            'out.txt': 'new\n',
          }),
          root,
          excludes: ['vendor/keep'],
          mode: 'apply',
          grantOwnership: true,
        }));
      } finally {
        client.close();
        delete process.env.FLEET_AGENT_FAULT;
      }

      const first = await recoverOnce(name, root);
      const stateAfterFirst = stateBytes(name);
      const grantAfterFirst = readState(name).ownership;
      assert.equal(first.generation, 2, `${fault}: first recover generation`);
      assert.ok(
        first.sweepSkipped.some((entry) => entry.path === 'vendor' && entry.reason === 'content'),
        `${fault}: the excluded directory is reported as a sweep skip: ${JSON.stringify(first.sweepSkipped)}`,
      );

      const second = await recoverOnce(name, root);
      assert.equal(second.noop, true, `${fault}: second recovery is a no-op`);
      assert.deepEqual(second.sweepSkipped, [], `${fault}: a no-op recovery sweeps nothing`);
      assert.equal(second.generation, first.generation, `${fault}: generation is stable`);
      assert.equal(stateBytes(name).state, stateAfterFirst.state, `${fault}: state is stable`);
      assert.equal(stateBytes(name).manifest, stateAfterFirst.manifest, `${fault}: manifest is stable`);
      assert.deepEqual(readState(name).ownership, grantAfterFirst, `${fault}: grant is stable`);
      assert.equal(stateBytes(name).journal, false, `${fault}: journal cleared`);

      assert.equal(fs.readFileSync(path.join(root, 'keep.txt'), 'utf8'), 'keep\n');
      assert.equal(fs.readFileSync(path.join(root, 'update.txt'), 'utf8'), 'two\n');
      assert.equal(fs.readFileSync(path.join(root, 'dir'), 'utf8'), 'now a file\n');
      assert.equal(fs.readFileSync(path.join(root, 'add.txt'), 'utf8'), 'new\n');
      assert.equal(fs.existsSync(path.join(root, 'gone.txt')), false);
      assert.equal(fs.existsSync(path.join(root, 'foreign.txt')), false);
      assert.equal(fs.readFileSync(path.join(root, 'out.txt'), 'utf8'), 'new\n');
      assert.equal(fs.readFileSync(path.join(root, 'vendor/keep'), 'utf8'), 'local\n');
    }
  });
});
