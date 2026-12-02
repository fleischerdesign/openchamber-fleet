import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import { TugError, friendlyErrorMessage } from '../../dist/errors.js';
import { AgentError, exitCodeFor } from '../../dist/protocol/errors.js';

describe('friendly errors', () => {
  test('explains a busy workspace and a missing protocol match', () => {
    assert.match(
      friendlyErrorMessage(new AgentError('WORKSPACE_BUSY', 'WORKSPACE_BUSY {}', true)),
      /Another Tug operation/,
    );
    assert.match(
      friendlyErrorMessage(new AgentError('INVALID_FRAME', 'frame payload 1048588 exceeds 1048576')),
      /same version/,
    );
  });

  test('includes a configuration hint', () => {
    assert.match(
      friendlyErrorMessage(new TugError('config-missing', 'no Tug project configuration', {
        hint: 'run `tug init`',
      })),
      /run `tug init`/,
    );
  });
});

test('new agent error codes have stable exit codes', () => {
  assert.equal(exitCodeFor('REPLICA_POOL_EXHAUSTED'), 5);
  assert.equal(exitCodeFor('REPLICA_REQUIRED'), 6);
  assert.equal(exitCodeFor('REPLICA_UNKNOWN'), 6);
  assert.equal(exitCodeFor('MANIFEST_MISMATCH'), 6);
  assert.equal(exitCodeFor('STORE_CORRUPT'), 6);
  assert.equal(exitCodeFor('SYNC_REQUIRED'), 6);
  assert.equal(exitCodeFor('WORKSPACE_MANAGED'), 6);
  assert.equal(exitCodeFor('OWNERSHIP_REQUIRED'), 6);
  assert.equal(exitCodeFor('NAME_COLLISION'), 6);
  assert.equal(exitCodeFor('ROOT_MISMATCH'), 6);
});
