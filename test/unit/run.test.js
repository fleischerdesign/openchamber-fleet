import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, test } from 'node:test';
import { hostViews, selectHost } from '../../dist/hosts.js';
import { runWorkspace, syncForRun, syncOnlyState } from '../../dist/run.js';
import { AgentError } from '../../dist/protocol/errors.js';

function workspace() {
  return {
    name: 'project',
    dir: fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-run-')),
    file: '/config/project.json',
    hosts: {
      a: { alias: 'a', transport: { kind: 'ssh', ssh: 'u@a', port: 22 }, root: '/replica/a', tags: ['linux', 'gpu'] },
      b: { alias: 'b', transport: { kind: 'ssh', ssh: 'u@b', port: 22 }, root: '/replica/b', tags: ['linux'] },
    },
    excludes: ['.git'],
    env: {},
    shell: 'bash',
  };
}


function fakeClient() {
  return {
    info: { capabilities: { 'workspace.replicas': 1, 'workspace.policy': 1, 'workspace.invariant': 1, 'workspace.preview': 1 } },
    request: async (method) => {
      if (method === 'policy.compile') return { ast: { version: 1, patterns: [] }, matcherDigest: `sha256:${'0'.repeat(64)}` };
      if (method === 'workspace.open') return { generation: 0, manifestDigest: 'sha256:x', recovery: false };
      if (method === 'replica.claim') return {
        claimId: 'claim-run', replicaId: 0, root: '/replica/a', generation: 0,
        manifestDigest: 'sha256:x', matcherDigest: `sha256:${'0'.repeat(64)}`,
      };
      if (method === 'replica.release') return { released: true };
      throw new Error(`unexpected ${method}`);
    },
  };
}

function syncSummary(changes = 0) {
  return {
    planDigest: 'sha256:plan',
    changes: Array.from({ length: changes }, (_, index) => ({ action: 'update', path: `file-${index}` })),
    needed: [],
    generation: 7,
    manifestDigest: 'sha256:manifest',
  };
}

const execResult = (state = 'succeeded', exitCode = 0) => ({
  jobId: 'job-1',
  state,
  exitCode,
  signal: null,
  stdout: Buffer.from('ok\n'),
  stderr: Buffer.alloc(0),
});

describe('host selection', () => {
  test('selects an alias and checks its tags', () => {
    const config = workspace();
    assert.equal(selectHost(config, { host: 'a' }).alias, 'a');
    assert.equal(selectHost(config, { host: 'b', tags: ['linux'] }).alias, 'b');
    assert.throws(() => selectHost(config, { host: 'b', tags: ['gpu'] }), /does not match tags/);
    assert.throws(() => selectHost(config, { host: 'missing' }), /unknown host/);
  });

  test('auto-selects the first host with every requested tag', () => {
    const config = workspace();
    assert.equal(selectHost(config, { tags: ['linux'] }).alias, 'a');
    assert.equal(selectHost(config, { tags: ['gpu'] }).alias, 'a');
    assert.equal(selectHost(config, { host: 'auto', tags: ['linux'] }).alias, 'a');
    assert.throws(() => selectHost(config, { tags: ['windows'] }), /no configured host matches/);
  });

  test('views expose a readable tag label', () => {
    assert.deepEqual(hostViews(workspace()).map((view) => [view.alias, view.tagsLabel]), [
      ['a', 'linux, gpu'],
      ['b', 'linux'],
    ]);
  });
});

describe('agent-first run', () => {
  test('auto-syncs and runs in one operation', async () => {
    const calls = [];
    const ops = {
      sync: async (_client, options) => {
        calls.push(['sync', options.mode]);
        return syncSummary(2);
      },
      exec: async (_client, options) => {
        calls.push(['exec', options.argv]);
        return execResult();
      },
    };
    const result = await runWorkspace(fakeClient(), workspace(), workspace().hosts.a, {
      argv: ['echo', 'hi'],
    }, ops);
    assert.deepEqual(calls, [['sync', 'apply'], ['exec', ['echo', 'hi']]]);
    assert.equal(result.state, 'succeeded');
    assert.equal(result.sync?.changes, 2);
    assert.equal(result.exec?.stdout.toString(), 'ok\n');
  });

  test('sync=never skips the workspace scan', async () => {
    let synced = false;
    const result = await runWorkspace(fakeClient(), workspace(), workspace().hosts.a, {
      argv: ['true'],
      sync: 'never',
    }, {
      sync: async () => { synced = true; return syncSummary(); },
      exec: async () => execResult(),
    });
    assert.equal(synced, false);
    assert.equal(result.sync, null);
    assert.equal(result.state, 'succeeded');
  });

  test('sync=plan reports changes without running the command', async () => {
    let executed = false;
    const result = await runWorkspace(fakeClient(), workspace(), workspace().hosts.a, {
      argv: ['true'],
      sync: 'plan',
    }, {
      sync: async () => syncSummary(1),
      exec: async () => { executed = true; return execResult(); },
    });
    assert.equal(result.state, 'sync-required');
    assert.equal(result.exec, null);
    assert.equal(executed, false);
    assert.equal(result.sync?.mode, 'plan');
  });

  test('syncOnlyState never lets a background plan start a job', () => {
    assert.equal(syncOnlyState('plan', false), 'sync-planned');
    assert.equal(syncOnlyState('plan', true), 'sync-required');
    assert.equal(syncOnlyState('apply', true), 'sync-required');
    assert.equal(syncOnlyState('apply', false), null);
    assert.equal(syncOnlyState('never', false), null);
  });

  test('sync=plan never executes, even when the replica is current', async () => {
    let executed = false;
    const result = await runWorkspace(fakeClient(), workspace(), workspace().hosts.a, {
      argv: ['true'],
      sync: 'plan',
    }, {
      sync: async () => syncSummary(0),
      exec: async () => { executed = true; return execResult(); },
    });
    assert.equal(result.state, 'sync-planned');
    assert.equal(result.exec, null);
    assert.equal(executed, false);
  });

  test('retries a busy plan sync with backoff when no claim is supplied', async () => {
    let attempts = 0;
    const result = await syncForRun(null, workspace(), workspace().hosts.a, {
      argv: ['true'],
      sync: 'plan',
      retryDelayMs: 0,
    }, {
      sync: async () => {
        attempts += 1;
        if (attempts === 1) throw new AgentError('WORKSPACE_BUSY', 'busy', true);
        return syncSummary(0);
      },
    });
    assert.equal(attempts, 2);
    assert.equal(result.sync?.mode, 'plan');
  });

  test('runs through the pre-exec hook only after synchronization', async () => {
    const events = [];
    await runWorkspace(fakeClient(), workspace(), workspace().hosts.a, {
      argv: ['true'],
      beforeExec: async () => { events.push('permission'); },
    }, {
      sync: async () => { events.push('sync'); return syncSummary(0); },
      exec: async () => { events.push('exec'); return execResult(); },
    });
    assert.deepEqual(events, ['sync', 'permission', 'exec']);
  });

  test('syncForRun reports a required sync for plan mode', async () => {
    const prepared = await syncForRun(null, workspace(), workspace().hosts.a, {
      argv: ['true'],
      sync: 'plan',
    }, {
      sync: async () => syncSummary(1),
    });
    assert.equal(prepared.required, true);
    assert.equal(prepared.sync?.changes, 1);
  });
});
