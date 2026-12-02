/**
 * Strategy D: one delete/transition/directory/write engine for apply, resume and point-of-use
 * repair; scan-derived preflight; per-pair alias confirmation.
 */
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { compileMatcherAst } from '../../dist/protocol/matcher.js';
import {
  compileMatcherDigest,
  connectProcess,
  execCommand,
  inspectRecovery,
  openWorkspace,
  recoverWorkspace,
  syncWorkspace,
} from '../../dist/protocol/operations.js';
import { runWorkspace } from '../../dist/run.js';
import { scanWorkspace } from '../../dist/protocol/workspace.js';

const binary = process.env.FLEET_AGENT_BIN ?? path.resolve('agent/target/debug/fleet-agent');
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-strategy-d-'));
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

function journalOf(name) {
  return path.join(stateOf(name), 'journal.json');
}

function sync(client, name, source, root, extra = {}) {
  return syncWorkspace(client, {
    workspaceId: name,
    source,
    root,
    excludes: [],
    mode: 'apply',
    ...extra,
  });
}

function workspaceConfig(name, dir) {
  return { name, dir, hosts: {}, excludes: [], env: {}, shell: 'bash', source: 'file' };
}

function hostFor(root) {
  return { alias: 'local', transport: { kind: 'ssh', ssh: 'local', port: 0 }, root };
}

async function withClient(fault, body) {
  if (fault === undefined) delete process.env.FLEET_AGENT_FAULT;
  else process.env.FLEET_AGENT_FAULT = fault;
  const client = await connectProcess(binary);
  delete process.env.FLEET_AGENT_FAULT;
  try {
    return await body(client);
  } finally {
    client.close();
  }
}

async function recoverTwice(name, root) {
  const client = await connectProcess(binary);
  try {
    const first = await recoverWorkspace(client, name, root);
    const second = await recoverWorkspace(client, name, root);
    return { first, second };
  } finally {
    client.close();
  }
}

describe('strategy D transitions, resume and repair', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('B: a managed directory replaced by a user file is repaired when the source adds a child', { timeout: 60_000 }, async () => {
    const name = 'sd-b';
    const root = rootFor(name);
    const first = sourceTree(`${name}-1`, { 'a/x': 'x\n' });
    const client = await connectProcess(binary);
    try {
      await sync(client, name, first, root);
      fs.rmSync(path.join(root, 'a'), { recursive: true });
      fs.writeFileSync(path.join(root, 'a'), 'user\n');
      const second = sourceTree(`${name}-2`, { 'a/x': 'x\n', 'a/new': 'n\n' });
      const result = await sync(client, name, second, root);
      assert.ok(result.generation >= 2);
      assert.equal(fs.lstatSync(path.join(root, 'a')).isDirectory(), true);
      assert.equal(fs.readFileSync(path.join(root, 'a/new'), 'utf8'), 'n\n');
      assert.equal(fs.readFileSync(path.join(root, 'a/x'), 'utf8'), 'x\n');
      assert.equal(fs.existsSync(journalOf(name)), false, 'the journal is not stuck');
      assert.equal((await inspectRecovery(client, name, root)).state, 'READY');
    } finally {
      client.close();
    }
  });

  test('J: a granted foreign child under a managed directory is deleted before the transition', { timeout: 60_000 }, async () => {
    const name = 'sd-j';
    const root = rootFor(name);
    const first = sourceTree(`${name}-1`, { 'a/x': 'x\n' });
    const second = sourceTree(`${name}-2`, { a: 'now a file\n' });
    const client = await connectProcess(binary);
    try {
      fs.mkdirSync(root, { recursive: true });
      await sync(client, name, first, root, { adopt: true });
      fs.writeFileSync(path.join(root, 'a/user'), 'u\n');
      await assert.rejects(sync(client, name, second, root), (error) => {
        assert.equal(error.code, 'OWNERSHIP_REQUIRED');
        assert.ok(error.details.paths.some((entry) => entry.path === 'a/user'));
        return true;
      });
      const applied = await sync(client, name, second, root, { grantOwnership: true });
      assert.ok(applied.generation >= 2);
      assert.equal(fs.readFileSync(path.join(root, 'a'), 'utf8'), 'now a file\n');
      assert.equal(fs.existsSync(path.join(root, 'a/user')), false);
      assert.equal(fs.existsSync(journalOf(name)), false);
    } finally {
      client.close();
    }
  });

  test('J: an excluded child makes the directory-to-file transition a preflight type conflict', { timeout: 60_000 }, async () => {
    const name = 'sd-j-excluded';
    const root = rootFor(name);
    const first = sourceTree(`${name}-1`, { 'a/x': 'x\n' });
    const second = sourceTree(`${name}-2`, { a: 'now a file\n' });
    const client = await connectProcess(binary);
    try {
      fs.mkdirSync(path.join(root, 'a'), { recursive: true });
      fs.writeFileSync(path.join(root, 'a/user'), 'excluded\n');
      await sync(client, name, first, root, { excludes: ['a/user'], adopt: true });
      await assert.rejects(sync(client, name, second, root, { excludes: ['a/user'], grantOwnership: true }), (error) => {
        assert.equal(error.code, 'UNSUPPORTED_METADATA');
        assert.equal(error.details.reason, 'type-conflict');
        assert.ok(Array.isArray(error.details.retained));
        return true;
      });
      assert.equal(fs.readFileSync(path.join(root, 'a/user'), 'utf8'), 'excluded\n');
      assert.equal(fs.existsSync(journalOf(name)), false, 'the refusal happens before the journal');
    } finally {
      client.close();
    }
  });

  test('C: dir-to-file resume and overwrite resume are idempotent across two recovers', { timeout: 120_000 }, async () => {
    for (const [label, before, after] of [
      ['dir-to-file', { 'a/x': 'x\n' }, { a: 'now a file\n' }],
      ['plain-update', { 'k': 'one\n' }, { k: 'two\n' }],
    ]) {
      const name = `sd-c-${label}`;
      const root = rootFor(name);
      const initial = sourceTree(`${name}-1`, before);
      const changed = sourceTree(`${name}-2`, after);
      await withClient(undefined, async (client) => {
        await sync(client, name, initial, root);
      });
      await withClient('crash:after-delete', async (client) => {
        await assert.rejects(sync(client, name, changed, root));
      });
      const { first, second } = await recoverTwice(name, root);
      const committed = JSON.parse(fs.readFileSync(path.join(stateOf(name), 'state.json'), 'utf8'));
      assert.equal(first.generation, second.generation, label);
      assert.equal(committed.generation, first.generation, label);
      assert.equal(second.state, 'READY', label);
      assert.equal(first.generation, 2, label);
      if (label === 'dir-to-file') {
        assert.equal(fs.readFileSync(path.join(root, 'a'), 'utf8'), 'now a file\n');
      } else {
        assert.equal(fs.readFileSync(path.join(root, 'k'), 'utf8'), 'two\n');
      }
    }
  });

  test('C: an overwrite resume tolerates a hard-linked old inode', { timeout: 60_000 }, async () => {
    const name = 'sd-c-overwrite';
    const root = rootFor(name);
    const initial = sourceTree(`${name}-1`, { 'k': 'k\n' });
    const changed = sourceTree(`${name}-2`, { 'k': 'k\n', 'out.txt': 'new\n' });
    fs.mkdirSync(root, { recursive: true });
    await withClient(undefined, async (client) => {
      await sync(client, name, initial, root, { adopt: true });
    });
    fs.writeFileSync(path.join(root, 'out.txt'), 'old\n');
    const hold = path.join(base, 'hold-inode');
    fs.linkSync(path.join(root, 'out.txt'), hold);
    await withClient('crash:after-delete', async (client) => {
      await assert.rejects(sync(client, name, changed, root, { grantOwnership: true, adopt: true }));
    });
    assert.equal(fs.readFileSync(hold, 'utf8'), 'old\n');
    const { first, second } = await recoverTwice(name, root);
    const committed = JSON.parse(fs.readFileSync(path.join(stateOf(name), 'state.json'), 'utf8'));
    assert.equal(first.generation, second.generation);
    assert.equal(committed.generation, first.generation);
    assert.ok(committed.ownership?.matcherDigest, 'the resume keeps the journal grant');
    assert.equal(fs.readFileSync(path.join(root, 'out.txt'), 'utf8'), 'new\n');
    assert.equal(fs.readFileSync(hold, 'utf8'), 'old\n', 'the old inode is only unlinked');
  });

  test('C: hard-linked managed siblings update and delete in one clean sync', { timeout: 60_000 }, async () => {
    const name = 'sd-c-hardlink';
    const root = rootFor(name);
    const initial = sourceTree(`${name}-1`, { a: 'one\n', b: 'one\n' });
    const changed = sourceTree(`${name}-2`, { a: 'two\n', b: 'two\n' });
    const removed = sourceTree(`${name}-3`, {});
    const client = await connectProcess(binary);
    try {
      await sync(client, name, initial, root);
      fs.rmSync(path.join(root, 'b'));
      fs.linkSync(path.join(root, 'a'), path.join(root, 'b'));
      assert.equal(
        fs.statSync(path.join(root, 'a')).ino,
        fs.statSync(path.join(root, 'b')).ino,
        'the fixture is one inode with two names',
      );
      const applied = await sync(client, name, changed, root);
      assert.ok(applied.generation >= 2);
      assert.equal(fs.readFileSync(path.join(root, 'a'), 'utf8'), 'two\n');
      assert.equal(
        fs.readFileSync(path.join(root, 'b'), 'utf8'),
        'two\n',
        'unlinking a\'s old inode must not block b',
      );
      assert.equal(fs.existsSync(journalOf(name)), false, 'no PLAN_MISMATCH wedge');

      await sync(client, name, removed, root);
      assert.equal(fs.existsSync(path.join(root, 'a')), false);
      assert.equal(fs.existsSync(path.join(root, 'b')), false, 'both names are deleted');
      assert.equal(fs.existsSync(journalOf(name)), false);
      assert.equal((await inspectRecovery(client, name, root)).state, 'READY');
    } finally {
      client.close();
    }
  });

  test('C: a crash mid-write with hard-linked siblings recovers', { timeout: 120_000 }, async () => {
    const name = 'sd-c-hardlink-crash';
    const root = rootFor(name);
    const initial = sourceTree(`${name}-1`, { a: 'one\n', b: 'one\n' });
    const changed = sourceTree(`${name}-2`, { a: 'two\n', b: 'two\n' });
    const client = await connectProcess(binary);
    try {
      await sync(client, name, initial, root);
    } finally {
      client.close();
    }
    fs.rmSync(path.join(root, 'b'));
    fs.linkSync(path.join(root, 'a'), path.join(root, 'b'));
    await withClient('crash:mid-writes', async (crashed) => {
      await assert.rejects(sync(crashed, name, changed, root));
    });
    assert.equal(fs.existsSync(journalOf(name)), true, 'the crash leaves a journal');
    const { first, second } = await recoverTwice(name, root);
    assert.equal(first.generation, second.generation);
    assert.equal(second.state, 'READY');
    assert.equal(fs.readFileSync(path.join(root, 'a'), 'utf8'), 'two\n');
    assert.equal(
      fs.readFileSync(path.join(root, 'b'), 'utf8'),
      'two\n',
      'the linked sibling is still the object the journal recorded',
    );
    assert.equal(fs.existsSync(journalOf(name)), false);
  });

  test('F: a replaced root fails ROOT_MISMATCH before a no-op or an exec writes', { timeout: 60_000 }, async () => {
    const name = 'sd-f';
    const root = rootFor(name);
    const source = sourceTree(name, { 'app': 'a\n' });
    const client = await connectProcess(binary);
    try {
      await sync(client, name, source, root);
      fs.renameSync(root, `${root}.old`);
      fs.mkdirSync(root);
      await assert.rejects(sync(client, name, source, root), (error) => error.code === 'ROOT_MISMATCH');
      assert.equal(fs.existsSync(path.join(root, 'app')), false, 'no no-op write');
      fs.writeFileSync(path.join(root, 'mine'), 'm\n');
      await assert.rejects(sync(client, name, source, root), (error) => error.code === 'ROOT_MISMATCH');
      assert.equal(fs.readFileSync(path.join(root, 'mine'), 'utf8'), 'm\n');
      await assert.rejects(execCommand(client, {
        workspaceId: name,
        root,
        argv: ['true'],
        syncPolicy: { excludes: [] },
      }), (error) => error.code === 'ROOT_MISMATCH');
    } finally {
      client.close();
    }
  });

  test('H: a managed file replaced by a real directory is swept and restored in sync and exec', { timeout: 60_000 }, async () => {
    const name = 'sd-h';
    const root = rootFor(name);
    const source = sourceTree(name, { bin: 'payload\n' });
    const client = await connectProcess(binary);
    try {
      await sync(client, name, source, root);
      fs.rmSync(path.join(root, 'bin'));
      fs.mkdirSync(path.join(root, 'bin'));
      fs.writeFileSync(path.join(root, 'bin/out'), 'output\n');
      const repaired = await sync(client, name, source, root);
      assert.equal(repaired.generation, 1, 'a structural repair is not a content change');
      assert.equal(fs.readFileSync(path.join(root, 'bin'), 'utf8'), 'payload\n');
      assert.equal(fs.existsSync(path.join(root, 'bin/out')), false);

      fs.rmSync(path.join(root, 'bin'));
      fs.mkdirSync(path.join(root, 'bin'));
      fs.writeFileSync(path.join(root, 'bin/out'), 'again\n');
      const executed = await execCommand(client, {
        workspaceId: name,
        root,
        argv: ['cat', 'bin'],
        syncPolicy: { excludes: [] },
      });
      assert.equal(executed.state, 'succeeded', String(executed.stderr));
      assert.equal(executed.stdout.toString('utf8'), 'payload\n');
      assert.equal(fs.existsSync(path.join(root, 'bin/out')), false);
    } finally {
      client.close();
    }
  });

  test('I: a raw exec under a claim never repairs an excluded path', { timeout: 60_000 }, async () => {
    const name = 'sd-i';
    const root = rootFor(name);
    const source = sourceTree(name, { 'local.cfg': 'source\n', 'app': 'a\n' });
    const client = await connectProcess(binary);
    try {
      await sync(client, name, source, root, { excludes: ['local.cfg'] });
      fs.writeFileSync(path.join(root, 'local.cfg'), 'HOST EDIT\n');
      const matcherDigest = await compileMatcherDigest(client, ['local.cfg']);
      await openWorkspace(client, name, root);
      const claim = await (await import('../../dist/protocol/claim.js')).acquireClaim(client, {
        workspaceId: name,
        root,
        matcherDigest,
        excludes: ['local.cfg'],
        prefer: 0,
        createDerived: false,
      });
      const start = await client.request('exec.start', {
        workspaceId: name,
        claimId: claim.id,
        argv: ['true'],
      });
      assert.equal(typeof start.jobId, 'string');
      assert.equal(fs.readFileSync(path.join(root, 'local.cfg'), 'utf8'), 'HOST EDIT\n');
      await claim.release();
    } finally {
      client.close();
    }
  });

  test('I: the shipped run path keeps an excluded host edit', { timeout: 60_000 }, async () => {
    const name = 'sd-i-run';
    const root = rootFor(name);
    const source = sourceTree(name, { 'local.cfg': 'source\n', 'app': 'a\n' });
    const client = await connectProcess(binary);
    try {
      await sync(client, name, source, root, { excludes: ['local.cfg'] });
      fs.writeFileSync(path.join(root, 'local.cfg'), 'HOST EDIT\n');
      const result = await runWorkspace(
        client,
        { ...workspaceConfig(name, source), excludes: ['local.cfg'] },
        hostFor(root),
        { argv: ['true'], sync: 'never', excludes: [], owner: 'session:sd' },
      );
      assert.equal(result.state, 'succeeded');
      assert.equal(fs.readFileSync(path.join(root, 'local.cfg'), 'utf8'), 'HOST EDIT\n');
    } finally {
      client.close();
    }
  });

  test('a blocked overwrite after apply is recoverable and succeeds once the path moves away', { timeout: 120_000 }, async () => {
    const name = 'sd-blocked';
    const root = rootFor(name);
    const initial = sourceTree(`${name}-1`, { 'k': 'k\n' });
    const changed = sourceTree(`${name}-2`, { 'k': 'k\n', 'out.txt': 'new\n' });
    fs.mkdirSync(root, { recursive: true });
    await withClient(undefined, async (client) => {
      await sync(client, name, initial, root, { adopt: true });
    });
    fs.writeFileSync(path.join(root, 'out.txt'), 'old\n');
    const hold = path.join(base, `${name}-hold`);
    fs.linkSync(path.join(root, 'out.txt'), hold);
    await withClient('crash:after-delete', async (client) => {
      await assert.rejects(sync(client, name, changed, root, { grantOwnership: true, adopt: true }));
    });
    // The hold keeps the planned inode alive; the replacement necessarily gets another one.
    fs.writeFileSync(path.join(root, 'out.txt'), 'third party\n');

    const client = await connectProcess(binary);
    try {
      await assert.rejects(recoverWorkspace(client, name, root), (error) => {
        assert.equal(error.code, 'PLAN_MISMATCH');
        assert.equal(error.details.recoverable, true);
        assert.equal(error.details.path, 'out.txt');
        return true;
      });
      assert.equal(fs.readFileSync(path.join(root, 'out.txt'), 'utf8'), 'third party\n');
      assert.equal(fs.existsSync(journalOf(name)), true, 'the journal is kept');
    } finally {
      client.close();
    }

    fs.renameSync(path.join(root, 'out.txt'), path.join(root, 'out.txt.moved'));
    const final = await connectProcess(binary);
    let recovered;
    try {
      recovered = await recoverWorkspace(final, name, root);
    } finally {
      final.close();
    }
    assert.ok(recovered.generation >= 2);
    assert.equal(fs.readFileSync(path.join(root, 'out.txt'), 'utf8'), 'new\n');
    assert.equal(fs.readFileSync(path.join(root, 'out.txt.moved'), 'utf8'), 'third party\n');
  });

  test('a blocked derived replica is not wiped on the next claim', { timeout: 120_000 }, async () => {
    const name = 'sd-derived-blocked';
    const root = rootFor(name);
    const initial = sourceTree(`${name}-1`, { 'k': 'k\n' });
    const changed = sourceTree(`${name}-2`, { 'k': 'k\n', 'out.txt': 'new\n' });
    const client = await connectProcess(binary);
    let claim;
    try {
      const matcherDigest = await compileMatcherDigest(client, []);
      await openWorkspace(client, name, root, true);
      const zero = await (await import('../../dist/protocol/claim.js')).acquireClaim(client, {
        workspaceId: name,
        root,
        matcherDigest,
        excludes: [],
        prefer: 0,
        maxReplicas: 2,
      });
      claim = await (await import('../../dist/protocol/claim.js')).acquireClaim(client, {
        workspaceId: name,
        root,
        matcherDigest,
        excludes: [],
        maxReplicas: 2,
      });
      assert.equal(claim.replicaId, 1);
      await zero.release();
      await sync(client, name, initial, root, { claim });
    } finally {
      await claim?.release();
      client.close();
    }
    const derivedRoot = path.join(base, 'roots', `${name}.fleet`, 'replicas', '1');
    fs.writeFileSync(path.join(derivedRoot, 'out.txt'), 'old\n');
    const derivedHold = path.join(base, `${name}-derived-hold`);
    fs.linkSync(path.join(derivedRoot, 'out.txt'), derivedHold);
    await withClient('crash:after-delete', async (crashed) => {
      const matcherDigest = await compileMatcherDigest(crashed, []);
      await openWorkspace(crashed, name, root);
      const fresh = await (await import('../../dist/protocol/claim.js')).acquireClaim(crashed, {
        workspaceId: name,
        root,
        matcherDigest,
        excludes: [],
        prefer: 1,
        createDerived: false,
      });
      try {
        await assert.rejects(sync(crashed, name, changed, root, { claim: fresh, grantOwnership: true }));
      } finally {
        await fresh.release().catch(() => {});
      }
    });
    fs.writeFileSync(path.join(derivedRoot, 'out.txt'), 'third party\n');
    const treeBefore = fs.readFileSync(path.join(derivedRoot, 'out.txt'), 'utf8');
    const stateBefore = fs.readFileSync(path.join(stateOf(name), 'replicas', '1', 'journal.json'), 'utf8');
    const fresh = await connectProcess(binary);
    try {
      await openWorkspace(fresh, name, root);
      const matcherDigest = await compileMatcherDigest(fresh, []);
      await assert.rejects(
        (await import('../../dist/protocol/claim.js')).acquireClaim(fresh, {
          workspaceId: name,
          root,
          matcherDigest,
          excludes: [],
          prefer: 1,
          createDerived: false,
        }),
        (error) => {
          assert.equal(error.code, 'RECOVERY_REQUIRED');
          assert.equal(error.details.cause.code, 'PLAN_MISMATCH');
          assert.equal(error.details.replicaId, 1);
          return true;
        },
      );
    } finally {
      fresh.close();
    }
    assert.equal(fs.readFileSync(path.join(derivedRoot, 'out.txt'), 'utf8'), treeBefore);
    assert.equal(fs.readFileSync(path.join(stateOf(name), 'replicas', '1', 'journal.json'), 'utf8'), stateBefore);
  });

  test('commit rechecks a replaced overwrite target and keeps the journal planned', { timeout: 60_000 }, async () => {
    const name = 'sd-commit-recheck';
    const root = rootFor(name);
    const source = sourceTree(name, { 'k': 'k\n' });
    const client = await connectProcess(binary);
    try {
      await sync(client, name, source, root);
      fs.writeFileSync(path.join(root, 'out.txt'), 'old\n');
      const matcherDigest = await compileMatcherDigest(client, []);
      await openWorkspace(client, name, root);
      const claim = await (await import('../../dist/protocol/claim.js')).acquireClaim(client, {
        workspaceId: name,
        root,
        matcherDigest,
        excludes: [],
        prefer: 0,
        createDerived: false,
      });
      try {
        const scanned = await scanWorkspace(source, compileMatcherAst({ version: 1, patterns: [] }));
        const entries = [...scanned.entries, {
          path: 'out.txt',
          type: 'file',
          mode: '0644',
          size: 4,
          mtimeMs: 0,
          digest: `sha256:${(await import('node:crypto')).createHash('sha256').update('new\n').digest('hex')}`,
        }];
        const begin = await client.request('sync.begin', {
          workspaceId: name,
          claimId: claim.id,
          baseGeneration: claim.generation,
          policy: { excludes: [] },
          matcherDigest,
        });
        await client.request('sync.entries', { txnId: begin.txnId, entries });
        const plan = await client.request('sync.plan', { txnId: begin.txnId });
        if (plan.needed > 0) {
          const outDigest = `sha256:${(await import('node:crypto')).createHash('sha256').update('new\n').digest('hex')}`;
          const put = await client.request('blob.put', {
            txnId: begin.txnId, digest: outDigest, size: 4, claimId: claim.id,
          });
          await client.upload(put.streamId, Buffer.from('new\n'));
        }
        fs.writeFileSync(path.join(root, 'replacement'), 'someone else\n');
        fs.renameSync(path.join(root, 'replacement'), path.join(root, 'out.txt'));
        await assert.rejects(
          client.request('sync.commit', {
            txnId: begin.txnId,
            claimId: claim.id,
            planDigest: plan.planDigest,
            ownership: { matcherDigest, foreignDigest: plan.foreignDigest },
          }),
          (error) => error.code === 'PLAN_MISMATCH',
        );
        assert.equal((await inspectRecovery(client, name, root)).phase, 'planned');
        await client.request('sync.abort', { txnId: begin.txnId, claimId: claim.id });
        assert.equal(fs.readFileSync(path.join(root, 'out.txt'), 'utf8'), 'someone else\n');
      } finally {
        await claim.release();
      }
    } finally {
      client.close();
    }
  });

  test('crash matrix: every fault point recovers to the same generation and manifest', { timeout: 180_000 }, async () => {
    const faults = ['applying', 'before-delete', 'after-delete', 'after-directories', 'mid-writes', 'after-publish', 'after-manifest', 'after-state'];
    for (const fault of faults) {
      const name = `sd-crash-${fault}`;
      const root = rootFor(name);
      const initial = sourceTree(`${name}-1`, { 'a.txt': 'one\n' });
      const changed = sourceTree(`${name}-2`, { 'a.txt': 'two\n' });
      await withClient(undefined, (client) => sync(client, name, initial, root));
      await withClient(`crash:${fault}`, async (client) => {
        await assert.rejects(sync(client, name, changed, root));
      });
      const { first, second } = await recoverTwice(name, root);
      const committed = JSON.parse(fs.readFileSync(path.join(stateOf(name), 'state.json'), 'utf8'));
      assert.equal(first.generation, 2, fault);
      assert.equal(second.generation, 2, fault);
      assert.equal(committed.generation, first.generation, fault);
      assert.equal(fs.readFileSync(path.join(root, 'a.txt'), 'utf8'), 'two\n', fault);
      assert.equal(fs.existsSync(journalOf(name)), false, fault);
    }
  });

  test('alias: preview and claim agree on the foreign set and never delete an alias', { timeout: 60_000 }, async () => {
    process.env.FLEET_AGENT_TEST_PROBE = 'case';
    const name = 'sd-alias';
    const root = rootFor(name);
    const source = sourceTree(name, { 'Dir/app.txt': 'app\n' });
    const client = await connectProcess(binary);
    try {
      fs.mkdirSync(root, { recursive: true });
      await sync(client, name, source, root, { adopt: true });
      fs.renameSync(path.join(root, 'Dir'), path.join(root, 'dir'));
      fs.writeFileSync(path.join(root, 'dir/foreign.txt'), 'foreign\n');
      const plan = await syncWorkspace(client, {
        workspaceId: name,
        source,
        root,
        excludes: [],
        mode: 'plan',
        owner: 'session:alias',
      });
      assert.ok(plan.foreign.some((entry) => entry.path === 'Dir/foreign.txt'), JSON.stringify(plan.foreign));
      assert.ok(!plan.foreign.some((entry) => entry.path === 'Dir' || entry.path === 'dir'), JSON.stringify(plan.foreign));
      assert.ok(plan.ownershipRequired);
      const applied = await sync(client, name, source, root, { grantOwnership: true });
      assert.equal(applied.foreignDigest, plan.foreignDigest);
      assert.equal(fs.existsSync(path.join(root, 'dir/foreign.txt')), true);
    } finally {
      delete process.env.FLEET_AGENT_TEST_PROBE;
      client.close();
    }
  });

  test('alias: a foreign folded name and a desired spelling on a folding probe need a grant', { timeout: 60_000 }, async () => {
    process.env.FLEET_AGENT_TEST_PROBE = 'case';
    const name = 'sd-alias-overwrite';
    const root = rootFor(name);
    const source = sourceTree(name, { Foo: 'desired\n' });
    const client = await connectProcess(binary);
    try {
      fs.mkdirSync(root, { recursive: true });
      await openWorkspace(client, name, root, true);
      fs.writeFileSync(path.join(root, 'foo'), 'foreign\n');
      const plan = await syncWorkspace(client, {
        workspaceId: name,
        source,
        root,
        excludes: [],
        mode: 'plan',
        owner: 'session:alias2',
      });
      assert.ok(plan.foreign.some((entry) => entry.path === 'Foo' && entry.action === 'overwrite'), JSON.stringify(plan.foreign));
      assert.ok(plan.ownershipRequired);
      await assert.rejects(sync(client, name, source, root), (error) => error.code === 'OWNERSHIP_REQUIRED');
      const applied = await sync(client, name, source, root, { grantOwnership: true });
      assert.equal(applied.foreignDigest, plan.foreignDigest);
      assert.equal(fs.readFileSync(path.join(root, 'Foo'), 'utf8'), 'desired\n');
    } finally {
      delete process.env.FLEET_AGENT_TEST_PROBE;
      client.close();
    }
  });

  test('alias: an exact filesystem has no alias', { timeout: 60_000 }, async () => {
    const name = 'sd-alias-exact';
    const root = rootFor(name);
    const source = sourceTree(name, { 'Dir/app.txt': 'app\n' });
    const client = await connectProcess(binary);
    try {
      fs.mkdirSync(root, { recursive: true });
      await sync(client, name, source, root, { adopt: true });
      fs.renameSync(path.join(root, 'Dir'), path.join(root, 'dir'));
      fs.writeFileSync(path.join(root, 'dir/foreign.txt'), 'foreign\n');
      const plan = await syncWorkspace(client, {
        workspaceId: name,
        source,
        root,
        excludes: [],
        mode: 'plan',
        owner: 'session:exact',
      });
      assert.ok(plan.foreign.some((entry) => entry.path === 'dir' && entry.action === 'delete'), JSON.stringify(plan.foreign));
      assert.ok(!plan.foreign.some((entry) => entry.path.startsWith('Dir/')), JSON.stringify(plan.foreign));
    } finally {
      client.close();
    }
  });
});
