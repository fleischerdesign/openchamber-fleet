import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import { parseDurationMs } from '../../dist/duration.js';
import { poolSummary, replicaState } from '../../dist/status.js';

describe('replica status labels', () => {
  test('a fresh replica is not reported as ready', () => {
    const state = replicaState({ generation: 0, recovery: false });
    assert.equal(state.label, 'Not synced');
    assert.equal(state.tone, 'warning');
    assert.match(state.nextStep, /fleet_sync/);
  });

  test('a synced replica is ready', () => {
    const state = replicaState({ generation: 3, recovery: false });
    assert.equal(state.label, 'Ready');
    assert.equal(state.tone, 'success');
  });

  test('recovery takes precedence over the generation', () => {
    const state = replicaState({ generation: 3, recovery: true });
    assert.equal(state.label, 'Recovery needed');
    assert.equal(state.tone, 'error');
    assert.match(state.nextStep, /fleet_recover/);
  });
});

describe('duration input', () => {
  test('parses minutes, hours and days', () => {
    assert.equal(parseDurationMs('30m'), 30 * 60_000);
    assert.equal(parseDurationMs('1h'), 3_600_000);
    assert.equal(parseDurationMs('7d'), 7 * 86_400_000);
    assert.equal(parseDurationMs('250ms'), 250);
    assert.equal(parseDurationMs('45s'), 45_000);
  });

  test('rejects a bare number, unknown units and zero', () => {
    for (const value of ['30', '1w', '1.5h', '0m', '-1h', '']) {
      assert.throws(() => parseDurationMs(value), /invalid duration|positive/);
    }
  });
});

describe('pool summary', () => {
  test('an unsupported agent keeps every pool field empty', () => {
    const summary = poolSummary({ supported: false, pool: null });
    assert.equal(summary.supported, false);
    assert.equal(summary.label, '');
    assert.deepEqual(summary.replicas, []);
    assert.equal(summary.store, null);
    assert.equal(summary.maxReplicas, null);
    assert.equal(summary.idleMs, null);
  });

  test('counts held replicas and formats the store', () => {
    const summary = poolSummary({
      supported: true,
      pool: {
        maxReplicas: 4,
        idleMs: 604_800_000,
        store: { blobs: 12, bytes: 13_000_000, manifests: 3 },
        replicas: [
          { replicaId: 0, root: '/r0', state: 'HELD', generation: 2, manifestDigest: 'sha256:a', lastUsedAt: 1, entries: 3 },
          { replicaId: 1, root: '/r1', state: 'SYNCING', generation: 1, manifestDigest: 'sha256:b', lastUsedAt: 2, entries: 3 },
          { replicaId: 2, root: '/r2', state: 'STALE', generation: 1, manifestDigest: 'sha256:c', lastUsedAt: 3, entries: 3 },
        ],
      },
    });
    assert.equal(summary.supported, true);
    assert.equal(summary.total, 3);
    assert.equal(summary.held, 2);
    assert.equal(summary.label, '3 replicas · 2 held · 12.4 MB store');
    assert.equal(summary.maxReplicas, 4);
    assert.equal(summary.idleMs, 604_800_000);
    assert.deepEqual(summary.store, { blobs: 12, bytes: 13_000_000, manifests: 3 });
  });

  test('uses the singular for one replica and never mutates the input', () => {
    const replicas = [
      { replicaId: 0, root: '/r0', state: 'FREE', generation: 0, manifestDigest: '', lastUsedAt: 1, entries: 0 },
    ];
    const summary = poolSummary({
      supported: true,
      pool: { maxReplicas: 4, idleMs: 1, store: { blobs: 0, bytes: 0, manifests: 0 }, replicas },
    });
    assert.equal(summary.label, '1 replica · 0 held · 0 B store');
    assert.notEqual(summary.replicas, replicas);
    assert.equal(replicas.length, 1);
  });
});
