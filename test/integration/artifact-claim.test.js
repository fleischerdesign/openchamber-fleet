/**
 * 0.16.3 precondition for collecting artifacts inside a claim.
 *
 * The brief requires the download to happen after the job is terminal and before `claim.release()`.
 * Protocol 1.3 has no way to do that: `transfer.get` takes the replica's shared claim, and the same
 * connection's exclusive claim makes it `WORKSPACE_BUSY`. This test pins that fact so the next
 * round either changes the agent contract deliberately or collects after release with its tradeoff
 * written down. Artifact collection is not implemented in 0.16.3.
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
  downloadFile,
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

describe('artifacts under a claim', { skip: !available && `agent binary not built at ${agentBinary}` }, () => {
  test('a claimed replica refuses transfer.get and reads it after release', { timeout: 120_000 }, async () => {
    const base = temp('tug-artifact-claim-');
    const project = path.join(base, 'project');
    const remote = path.join(base, 'remote');
    const state = path.join(base, 'agent-state');
    const out = path.join(base, 'out');
    for (const directory of [project, state, out]) fs.mkdirSync(directory);
    fs.writeFileSync(path.join(project, 'result.txt'), 'collected\n');
    const previousState = process.env.TUG_AGENT_STATE_DIR;
    process.env.TUG_AGENT_STATE_DIR = state;
    let client;
    try {
      client = await connectProcess(agentBinary);
      await syncWorkspace(client, {
        workspaceId: 'artifact-claim',
        source: project,
        root: remote,
        excludes: [],
        mode: 'apply',
      });
      const matcherDigest = await compileMatcherDigest(client, []);
      const claim = await acquireClaim(client, {
        workspaceId: 'artifact-claim',
        root: remote,
        matcherDigest,
        excludes: [],
      });
      try {
        await assert.rejects(
          downloadFile(client, {
            workspaceId: 'artifact-claim',
            root: remote,
            path: 'result.txt',
            dest: path.join(out, 'claimed.txt'),
            replicaId: claim.replicaId,
          }),
          (error) => {
            assert.equal(error.code, 'WORKSPACE_BUSY');
            assert.match(error.message, /claimed/);
            return true;
          },
        );
      } finally {
        await claim.release();
      }
      const downloaded = await downloadFile(client, {
        workspaceId: 'artifact-claim',
        root: remote,
        path: 'result.txt',
        dest: path.join(out, 'released.txt'),
        replicaId: claim.replicaId,
      });
      assert.equal(fs.readFileSync(downloaded.file, 'utf8'), 'collected\n');
    } finally {
      client?.close();
      if (previousState === undefined) delete process.env.TUG_AGENT_STATE_DIR;
      else process.env.TUG_AGENT_STATE_DIR = previousState;
    }
  });
});
