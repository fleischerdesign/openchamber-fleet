import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { RUN_PHASES, PhaseTimings, emitTimings, formatScanStats, formatTimings } from '../../dist/timing.js';
import { startExecCommand, syncWorkspace } from '../../dist/protocol/operations.js';
import { scanWorkspace } from '../../dist/protocol/workspace.js';
import { compileMatcherAst } from '../../dist/protocol/matcher.js';

const base = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-timing-'));
after(() => fs.rmSync(base, { recursive: true, force: true }));

function recorder() {
  const adds = [];
  return { adds, add(phase, ms) { adds.push([phase, ms]); } };
}

function tree(name, files = 2) {
  const root = path.join(base, name);
  fs.mkdirSync(root, { recursive: true });
  for (let index = 0; index < files; index += 1) {
    fs.writeFileSync(path.join(root, `file-${index}.txt`), `${name} ${index}\n`);
  }
  return root;
}

describe('phase timings', () => {
  test('collects, accumulates and always reports every phase', async () => {
    let now = 0;
    const timings = new PhaseTimings(() => now);
    timings.add('plan', 2);
    timings.add('plan', 3);
    now = 5;
    await timings.measure('commit', async () => {
      now = 12;
    });
    now = 20;
    timings.finish();
    now = 99;
    timings.finish();
    const snapshot = timings.snapshot();
    assert.deepEqual(Object.keys(snapshot).sort(), [...RUN_PHASES].sort());
    assert.equal(snapshot.plan, 5);
    assert.equal(snapshot.commit, 7);
    assert.equal(snapshot.total, 20, 'finish is idempotent');
    assert.equal(snapshot.scanWalk, 0);
    for (const value of Object.values(snapshot)) assert.equal(Number.isInteger(value), true, 'rounded to ms');
  });

  test('ignores a negative or non-finite measurement', () => {
    const timings = new PhaseTimings();
    timings.add('command', -1);
    timings.add('command', Number.NaN);
    assert.equal(timings.snapshot().command, 0);
  });

  test('formats one stable line and stays silent unless TUG_TIMINGS=1', () => {
    const timings = new PhaseTimings(() => 0);
    timings.finish();
    const snapshot = timings.snapshot();
    assert.match(formatTimings(snapshot), /^matcherCompile=0ms scanWalk=0ms .* total=0ms$/);
    const empty = {
      scans: 1, files: 3, hashed: 3, bytesHashed: 9, walkMs: 1.4, hashMs: 0.6,
      hits: 0, racy: 0, unstable: 0, clockSkew: 0, verifyMismatches: 0,
      cache: 'absent', saved: 'written', loadMs: 2.4, saveMs: 0.2,
    };
    assert.equal(
      formatScanStats(empty),
      'scans=1 files=3 hashed=3 bytesHashed=9 walkMs=1 hashMs=1 hits=0 racy=0 unstable=0 verifyMismatches=0 cache=absent saved=written loadMs=2 saveMs=0',
    );
    const lines = [];
    emitTimings(snapshot, { ...empty, scans: 0, files: 0, hashed: 0, bytesHashed: 0, walkMs: 0, hashMs: 0, cache: 'off', saved: 'off' }, {}, (line) => lines.push(line));
    assert.deepEqual(lines, []);
    emitTimings(snapshot, undefined, { TUG_TIMINGS: '1' }, (line) => lines.push(line));
    assert.equal(lines.length, 1);
    emitTimings(snapshot, { ...empty, scans: 0, files: 0, hashed: 0, bytesHashed: 0, walkMs: 0, hashMs: 0, cache: 'off', saved: 'off' }, { TUG_TIMINGS: '1' }, (line) => lines.push(line));
    assert.match(lines[1], /^tug: timings: /);
    assert.match(lines[2], /^tug: scan: scans=0 files=0 .* cache=off saved=off /);
  });

  test('the local scan reports walk and hash work to the sink and to ScanStats', async () => {
    const root = tree('scan', 3);
    const sink = recorder();
    const scanned = await scanWorkspace(root, compileMatcherAst({ version: 1, patterns: [] }), sink);
    const phases = sink.adds.map(([phase]) => phase);
    assert.ok(phases.includes('scanWalk'));
    assert.ok(phases.includes('scanHash'));
    assert.equal(phases.filter((phase) => phase === 'scanHash').length, 3, 'one hash per file');
    assert.equal(scanned.stats.scans, 1);
    assert.equal(scanned.stats.files, 3);
    assert.equal(scanned.stats.hashed, 3);
    assert.equal(scanned.stats.bytesHashed, 3 * 'scan 0\n'.length);
    assert.ok(scanned.stats.walkMs > 0);
    assert.ok(scanned.stats.hashMs > 0);
    assert.equal(scanned.stats.cache, 'off');
    assert.equal(scanned.stats.saved, 'off');
    assert.equal(scanned.stats.hits, 0);
    assert.equal(scanned.stats.loadMs, 0);
  });
});

describe('operation phase collection', () => {
  test('a sync reports begin, entries, plan and commit', async () => {
    const source = tree('sync', 1);
    const sink = recorder();
    const client = {
      info: { capabilities: { 'workspace.replicas': 1, 'workspace.policy': 1, 'workspace.invariant': 1 }, agent: { installationId: 'test' } },
      request: async (method) => {
        if (method === 'policy.compile') return { ast: { version: 1, patterns: [] }, matcherDigest: `sha256:${'0'.repeat(64)}` };
        if (method === 'workspace.open') return { generation: 0, manifestDigest: '', recovery: false };
        if (method === 'replica.claim') return { claimId: 'claim-timing', replicaId: 0, root: '/replica', generation: 0, manifestDigest: '' };
        if (method === 'sync.begin') return { txnId: 'txn-timing', mode: 'entries' };
        if (method === 'sync.entries') return { accepted: true };
        if (method === 'sync.plan') return { planDigest: 'sha256:plan', changes: 1, needed: 0, foreign: 0 };
        if (method === 'sync.planPage') return { items: [], more: false };
        if (method === 'sync.commit') return { generation: 1, manifestDigest: `sha256:${'a'.repeat(64)}` };
        if (method === 'replica.release') return { released: true };
        throw new Error(`unexpected ${method}`);
      },
      close() {},
    };
    await syncWorkspace(client, {
      workspaceId: 'timing',
      source,
      root: '/replica',
      excludes: [],
      mode: 'apply',
      timings: sink,
    });
    const phases = new Set(sink.adds.map(([phase]) => phase));
    for (const phase of ['syncBegin', 'entriesUpload', 'plan', 'commit']) {
      assert.ok(phases.has(phase), `missing ${phase}`);
    }
  });

  test('an exec reports the start RTT and the command span', async () => {
    const sink = recorder();
    const client = {
      info: { capabilities: {}, agent: { installationId: 'test' } },
      request: async (method) => {
        if (method === 'exec.start') return { jobId: 'job-timing', stdoutStream: 1, stderrStream: 2 };
        if (method === 'exec.status') return { state: 'succeeded', exitCode: 0, signal: null };
        throw new Error(`unexpected ${method}`);
      },
      collect: async () => Buffer.alloc(0),
      close() {},
    };
    const claim = {
      id: 'claim-timing',
      replicaId: 0,
      root: '/replica',
      generation: 1,
      manifestDigest: `sha256:${'a'.repeat(64)}`,
      created: false,
      verified: false,
      matcherDigest: `sha256:${'0'.repeat(64)}`,
      synced: true,
      markSynced() {},
      async release() {},
    };
    const handle = await startExecCommand(client, {
      workspaceId: 'timing',
      root: '/replica',
      argv: ['true'],
      claim,
      timings: sink,
    });
    await handle.result;
    const phases = sink.adds.map(([phase]) => phase);
    assert.ok(phases.includes('execStartRtt'));
    assert.ok(phases.includes('command'));
  });
});
