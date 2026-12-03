/**
 * A claimed job must leave no process behind: the agent terminates its process group after the
 * leader exits and before the terminal state is readable, so the claim is never released onto a
 * replica a leftover is still writing.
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
  execCommand,
  syncWorkspace,
} from '../../dist/protocol/operations.js';

const agentBinary = path.resolve(process.env.TUG_AGENT_BIN ?? 'agent/target/debug/tug-agent');
const available = fs.existsSync(agentBinary);
const roots = [];
after(() => {
  for (const root of roots) fs.rmSync(root, { recursive: true, force: true });
});

function temp(prefix) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  roots.push(directory);
  return directory;
}

function alive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error.code === 'EPERM';
  }
}

async function waitGone(pid, deadlineMs) {
  const deadline = Date.now() + deadlineMs;
  while (Date.now() < deadline) {
    if (!alive(pid)) return true;
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  return !alive(pid);
}

describe('claimed job process groups', { skip: !available && `agent binary not built at ${agentBinary}` }, () => {
  test('the group is gone before the claim is free', { timeout: 120_000 }, async () => {
    const base = temp('tug-process-group-');
    const project = path.join(base, 'project');
    const remote = path.join(base, 'remote');
    const state = path.join(base, 'agent-state');
    fs.mkdirSync(project);
    fs.mkdirSync(state);
    fs.writeFileSync(path.join(project, 'app.txt'), 'app\n');
    const previousState = process.env.TUG_AGENT_STATE_DIR;
    process.env.TUG_AGENT_STATE_DIR = state;
    let client;
    let leftover;
    try {
      client = await connectProcess(agentBinary);
      await syncWorkspace(client, {
        workspaceId: 'process-group',
        source: project,
        root: remote,
        excludes: [],
        mode: 'apply',
      });
      const matcherDigest = await compileMatcherDigest(client, []);
      const claim = await acquireClaim(client, {
        workspaceId: 'process-group',
        root: remote,
        matcherDigest,
        excludes: [],
      });
      try {
        const pidFile = path.join(remote, 'orphan.pid');
        const result = await execCommand(client, {
          workspaceId: 'process-group',
          root: remote,
          argv: ['sh', '-c', 'sleep 600 >/dev/null 2>&1 & echo $! > orphan.pid'],
          claim,
        });
        assert.equal(result.state, 'succeeded');
        assert.equal(result.exitCode, 0);
        leftover = Number(fs.readFileSync(pidFile, 'utf8').trim());
        assert.ok(Number.isInteger(leftover) && leftover > 1, `orphan pid ${leftover}`);
        // The claim is still held here. A terminal status must already mean the group is gone.
        assert.equal(
          await waitGone(leftover, 5000),
          true,
          `process ${leftover} survived the terminal state of a claimed job`,
        );
      } finally {
        await claim.release();
      }

      // The replica is free and claimable again; nothing is running in it.
      const second = await acquireClaim(client, {
        workspaceId: 'process-group',
        root: remote,
        matcherDigest,
        excludes: [],
      });
      await second.release();
    } finally {
      if (leftover !== undefined && alive(leftover)) {
        try { process.kill(leftover, 'SIGKILL'); } catch { /* already gone */ }
      }
      client?.close();
      if (previousState === undefined) delete process.env.TUG_AGENT_STATE_DIR;
      else process.env.TUG_AGENT_STATE_DIR = previousState;
    }
  });
});
