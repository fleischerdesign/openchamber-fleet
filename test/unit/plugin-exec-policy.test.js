import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import plugin from '../../dist/plugin/index.js';

const agent = path.resolve(process.env.TUG_AGENT_BIN ?? 'agent/target/debug/tug-agent');
const available = fs.existsSync(agent);
const roots = [];
after(() => {
  for (const root of roots) fs.rmSync(root, { recursive: true, force: true });
});

function temp(prefix) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  roots.push(directory);
  return directory;
}

function writeJson(file, value) {
  fs.writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`);
}

function environment() {
  const root = temp('tug-plugin-exec-');
  const workspace = path.join(root, 'project');
  const configDir = path.join(root, 'config');
  const stateDir = path.join(root, 'state');
  const agentState = path.join(root, 'agent-state');
  const remoteRoot = path.join(root, 'remote');
  const home = path.join(root, 'home');
  for (const directory of [workspace, configDir, stateDir, agentState, home]) {
    fs.mkdirSync(directory, { recursive: true });
  }
  writeJson(path.join(configDir, 'hosts.json'), {
    version: 1,
    hosts: { local: { ssh: 'u@local', port: 22 } },
  });
  writeJson(path.join(workspace, 'tug.json'), {
    name: 'plugin-exec',
    hosts: { local: { ssh: 'u@local', port: 22, root: remoteRoot } },
    excludes: ['cache/'],
    env: {},
    shell: 'bash',
  });
  fs.writeFileSync(path.join(workspace, 'app.txt'), 'app\n');
  const wrapper = path.join(root, 'ssh-local');
  fs.writeFileSync(wrapper, '#!/bin/sh\nexec "$TUG_AGENT_BIN" stdio\n');
  fs.chmodSync(wrapper, 0o755);
  return { root, workspace, configDir, stateDir, agentState, remoteRoot, home, wrapper };
}

const ENV_KEYS = ['HOME', 'TUG_CONFIG_DIR', 'TUG_STATE_DIR', 'TUG_AGENT_BIN', 'TUG_AGENT_STATE_DIR', 'TUG_SSH_PATH'];

function withEnvironment(values) {
  const previous = new Map(ENV_KEYS.map((key) => [key, process.env[key]]));
  for (const [key, value] of Object.entries(values)) {
    if (value === undefined) delete process.env[key];
    else process.env[key] = value;
  }
  return () => {
    for (const [key, value] of previous) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
  };
}

async function register(sessionDirectory) {
  const tools = [];
  const permissions = [];
  const storage = new Map();
  const ctx = {
    location: { directory: sessionDirectory },
    tool: { transform: async (edit) => edit({ add: (tool) => tools.push(tool) }) },
    session: {
      get: async () => ({ location: { directory: sessionDirectory } }),
      synthetic: async () => ({}),
    },
    permission: { assert: async (input) => permissions.push(input) },
    storage: {
      get: async (key) => storage.get(key),
      set: async (key, value) => { storage.set(key, value); },
      remove: async (key) => { storage.delete(key); },
      scan: async ({ prefix }) => ({
        entries: [...storage]
          .filter(([key]) => key.startsWith(prefix))
          .map(([key, value]) => ({ key, value })),
      }),
    },
  };
  const cleanup = await plugin.setup(ctx);
  return { tools, cleanup, permissions };
}

function tool(tools, name) {
  const found = tools.find((entry) => entry.name === name);
  assert.ok(found, `missing tool ${name}`);
  return found;
}

const FOREGROUND_KEYS = [
  'argv', 'background', 'commandLabel', 'exitCode', 'exitLabel', 'generation', 'host', 'jobId',
  'manifestDigest', 'modeLabel', 'replicaId', 'signal', 'state', 'stateLabel', 'stderr', 'stdout',
  'supervised', 'target', 'workspace', 'workspaceId', 'workspaceSource',
];
const BACKGROUND_KEYS = [
  'argv', 'background', 'commandLabel', 'exitCode', 'exitLabel', 'generation', 'host', 'jobId',
  'manifestDigest', 'modeLabel', 'replicaId', 'signal', 'state', 'stateLabel', 'stderr', 'stdout',
  'supervised', 'target', 'workspace',
];
const TERMINAL = new Set(['succeeded', 'failed', 'cancelled', 'unknown', 'interrupted']);

describe('plugin exec keeps excluded replica content', { skip: !available && `agent binary not built at ${agent}` }, () => {
  test('a workspace tug_exec is a never run in foreground and background', { timeout: 120_000 }, async () => {
    const env = environment();
    const restore = withEnvironment({
      HOME: env.home,
      TUG_CONFIG_DIR: env.configDir,
      TUG_STATE_DIR: env.stateDir,
      TUG_AGENT_BIN: agent,
      TUG_AGENT_STATE_DIR: env.agentState,
      TUG_SSH_PATH: env.wrapper,
    });
    const { tools, cleanup, permissions } = await register(env.workspace);
    try {
      const context = { sessionID: 'ses_plugin_exec', agent: 'build', messageID: 'msg_plugin_exec', id: 'call_plugin_exec' };
      const run = await tool(tools, 'tug_run').execute({
        host: 'local',
        argv: ['sh', '-c', 'printf synced > app.txt'],
        sync: 'auto',
      }, context);
      assert.equal(run.output.state, 'succeeded');
      fs.mkdirSync(path.join(env.remoteRoot, 'cache'), { recursive: true });
      fs.writeFileSync(path.join(env.remoteRoot, 'cache/blob'), 'BLOB\n');

      const foreground = await tool(tools, 'tug_exec').execute({
        host: 'local',
        argv: ['sh', '-c', 'cat cache/blob'],
      }, context);
      assert.equal(foreground.output.state, 'succeeded');
      assert.equal(foreground.output.stdout, 'BLOB\n');
      assert.deepEqual(Object.keys(foreground.output).sort(), FOREGROUND_KEYS);
      assert.equal(fs.readFileSync(path.join(env.remoteRoot, 'cache/blob'), 'utf8'), 'BLOB\n');
      assert.deepEqual(permissions.map((entry) => entry.action), ['tug.run', 'shell', 'tug.exec', 'shell']);

      const background = await tool(tools, 'tug_exec').execute({
        host: 'local',
        argv: ['sh', '-c', 'cat cache/blob'],
        background: true,
      }, context);
      assert.equal(background.output.background, true);
      assert.deepEqual(Object.keys(background.output).sort(), BACKGROUND_KEYS);
      assert.equal(fs.readFileSync(path.join(env.remoteRoot, 'cache/blob'), 'utf8'), 'BLOB\n');
      assert.deepEqual(
        permissions.map((entry) => entry.action),
        ['tug.run', 'shell', 'tug.exec', 'shell', 'tug.exec', 'shell'],
      );

      let status = background.output;
      const statusTool = tool(tools, 'tug_job_status');
      for (let attempt = 0; attempt < 400 && !TERMINAL.has(status.state); attempt += 1) {
        await new Promise((resolve) => setTimeout(resolve, 50));
        status = (await statusTool.execute({ jobId: background.output.jobId }, context)).output;
      }
      assert.equal(status.state, 'succeeded', status.error ?? 'background job did not finish');
      assert.equal(status.exitCode, 0);
      assert.equal(fs.readFileSync(path.join(env.remoteRoot, 'cache/blob'), 'utf8'), 'BLOB\n');
    } finally {
      await cleanup();
      restore();
    }
  });
});
