/**
 * A 0.16 journal is ordinary recovery state.
 *
 * 0.16.2 validated the *current* agent state root on every start and refused any journal it found,
 * so a controller that died during an apply left the whole host unable to start its agent: status,
 * recover and every workspace failed with MIGRATION_BLOCKED. Only a 0.15 journal (legacy root, or a
 * workspace still carrying the `fleet` marker) is a migration refusal.
 */
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import {
  connectProcess,
  inspectRecovery,
  recoverWorkspace,
  status,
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

describe('a journal in the current state root', { skip: !available && `agent binary not built at ${agentBinary}` }, () => {
  test('does not block agent startup and stays recoverable', { timeout: 120_000 }, async () => {
    const base = temp('tug-journal-startup-');
    const home = path.join(base, 'home');
    const project = path.join(base, 'project');
    const remote = path.join(base, 'remote');
    fs.mkdirSync(home);
    fs.mkdirSync(project);
    fs.writeFileSync(path.join(project, 'app.txt'), 'first\n');

    const previous = {
      home: process.env.HOME,
      state: process.env.TUG_AGENT_STATE_DIR,
      fault: process.env.TUG_AGENT_FAULT,
    };
    process.env.HOME = home;
    delete process.env.TUG_AGENT_STATE_DIR;
    delete process.env.TUG_AGENT_FAULT;
    let client;
    try {
      client = await connectProcess(agentBinary);
      await syncWorkspace(client, {
        workspaceId: 'journal-startup',
        source: project,
        root: remote,
        excludes: [],
        mode: 'apply',
      });
      client.close();
      client = undefined;

      // A real interrupted apply: commit records `applying`, then the agent aborts.
      fs.writeFileSync(path.join(project, 'app.txt'), 'second\n');
      process.env.TUG_AGENT_FAULT = 'crash:applying';
      client = await connectProcess(agentBinary);
      await assert.rejects(syncWorkspace(client, {
        workspaceId: 'journal-startup',
        source: project,
        root: remote,
        excludes: [],
        mode: 'apply',
      }));
      client.close();
      client = undefined;
      delete process.env.TUG_AGENT_FAULT;

      const stateDir = path.join(home, '.local', 'state', 'tug-agent', 'workspaces', 'journal-startup');
      const journal = path.join(stateDir, 'journal.json');
      assert.equal(fs.existsSync(journal), true, 'the crash left a real journal');

      // The next agent start must not refuse the journal it wrote itself.
      client = await connectProcess(agentBinary);
      const info = await status(client, 'journal-startup', remote);
      assert.equal(info.state, 'RECOVERY', JSON.stringify(info));
      assert.equal(info.recovery, true);
      const inspected = await inspectRecovery(client, 'journal-startup', remote);
      assert.equal(inspected.state, 'RECOVERY');
      assert.ok(inspected.txnId, JSON.stringify(inspected));

      const recovered = await recoverWorkspace(client, 'journal-startup', remote);
      assert.equal(recovered.state, 'READY', JSON.stringify(recovered));
      assert.equal(recovered.recovered, true);
      assert.equal(recovered.generation, 2, JSON.stringify(recovered));
      assert.equal(fs.readFileSync(path.join(remote, 'app.txt'), 'utf8'), 'second\n');
      assert.equal(fs.existsSync(journal), false, 'recovery cleared the journal');
    } finally {
      client?.close();
      for (const [key, value] of [
        ['HOME', previous.home],
        ['TUG_AGENT_STATE_DIR', previous.state],
        ['TUG_AGENT_FAULT', previous.fault],
      ]) {
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
      }
    }
  });
});
