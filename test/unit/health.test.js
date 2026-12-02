import assert from 'node:assert/strict';
import { test } from 'node:test';
import { supervisorVersionDecision } from '../../dist/jobs/health.js';
import { supervisorAlive, supervisorHealthy, lockActive, currentBootTime } from '../../dist/jobs/health.js';
import { SUPERVISOR_PROTOCOL } from '../../dist/jobs/protocol.js';

function record(overrides = {}) {
  return {
    protocol: SUPERVISOR_PROTOCOL,
    version: '0.9.1',
    instance: 'instance',
    pid: 123,
    startedAt: 1,
    bootTime: 1,
    updatedAt: 1,
    stateRoot: '/state',
    activeJobs: 0,
    ...overrides,
  };
}

test('a supervisor of the same version is reused', () => {
  assert.equal(supervisorVersionDecision(record(), '0.9.1'), 'reuse');
});

test('an idle supervisor of another version may be replaced', () => {
  assert.equal(supervisorVersionDecision(record({ version: '0.6.0' }), '0.9.1'), 'replace');
});

test('a busy supervisor of another version defers the handover', () => {
  assert.equal(supervisorVersionDecision(record({ version: '0.6.0', activeJobs: 2 }), '0.9.1'), 'defer');
});

test('a draining supervisor defers even when its version matches', () => {
  assert.equal(supervisorVersionDecision(record({ version: '0.9.1', draining: true }), '0.9.1'), 'defer');
});

test('a missing supervisor starts one', () => {
  assert.equal(supervisorVersionDecision(null, '0.9.1'), 'start');
});

test('protocol 1 is structurally valid but is not admitted for new work', () => {
  const live = record({
    protocol: 1,
    pid: process.pid,
    bootTime: currentBootTime(),
    updatedAt: Date.now(),
  });
  assert.equal(supervisorAlive(live), true);
  assert.equal(supervisorHealthy(live), false);
  assert.equal(supervisorVersionDecision(live, '0.9.1'), 'defer');

  const dead = record({
    protocol: 1,
    pid: 2_147_483_647,
    bootTime: currentBootTime(),
    updatedAt: Date.now(),
  });
  assert.equal(supervisorAlive(dead), false);
  assert.equal(lockActive(dead), false);

  const lock = {
    protocol: 1,
    version: 'old',
    instance: 'old',
    pid: process.pid,
    startedAt: 1,
    bootTime: currentBootTime(),
  };
  assert.equal(lockActive(lock), true);
});
