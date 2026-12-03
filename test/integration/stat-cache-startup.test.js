/**
 * A committed stat cache survives an agent restart.
 *
 * The agent is a new process per stdio session, and migration used to delete `stat.json` on every
 * start. Every warm no-op then re-hashed the whole managed tree on the agent, on top of the
 * controller's own scan. Only a legacy `fleet` migration or an unknown cache schema may discard it.
 */
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { connectProcess, syncWorkspace } from '../../dist/protocol/operations.js';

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

describe('stat cache across agent starts', { skip: !available && `agent binary not built at ${agentBinary}` }, () => {
  test('a committed cache is not dropped and a warm no-op does not rewrite it', { timeout: 120_000 }, async () => {
    const base = temp('tug-stat-cache-');
    const home = path.join(base, 'home');
    const project = path.join(base, 'project');
    const remote = path.join(base, 'remote');
    fs.mkdirSync(home);
    fs.mkdirSync(project);
    for (let index = 0; index < 8; index += 1) {
      fs.writeFileSync(path.join(project, `file-${index}.txt`), `content ${index}\n`);
    }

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
        workspaceId: 'stat-cache-startup',
        source: project,
        root: remote,
        excludes: [],
        mode: 'apply',
      });
      client.close();
      client = undefined;

      const statFile = path.join(
        home, '.local', 'state', 'tug-agent', 'workspaces', 'stat-cache-startup', 'stat.json',
      );
      assert.equal(fs.existsSync(statFile), true, 'a commit writes the stat cache');
      const committed = fs.readFileSync(statFile);
      const parsed = JSON.parse(committed.toString('utf8'));
      assert.equal(parsed.entries.length, 8);
      const before = fs.statSync(statFile);

      // A new agent process: migration runs again before Session::new().
      client = await connectProcess(agentBinary);
      const warm = await syncWorkspace(client, {
        workspaceId: 'stat-cache-startup',
        source: project,
        root: remote,
        excludes: [],
        mode: 'apply',
      });
      assert.equal(warm.mode, 'noop');
      client.close();
      client = undefined;

      assert.equal(fs.existsSync(statFile), true, 'the restart kept the cache');
      const after = fs.statSync(statFile);
      assert.equal(after.ino, before.ino, 'the cache was not deleted and recreated');
      assert.equal(after.mtimeMs, before.mtimeMs, 'the warm no-op did not rewrite the cache');
      assert.deepEqual(fs.readFileSync(statFile), committed);
      assert.equal(parsed.schema, 1, 'the cache carries its schema');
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
