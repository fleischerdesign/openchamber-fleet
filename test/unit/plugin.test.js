import assert from 'node:assert/strict';
import path from 'node:path';
import crypto from 'node:crypto';
import { after, describe, test } from 'node:test';
import plugin, { runOutput, scanCacheOptionsFor, storedJobOutput } from '../../dist/plugin/index.js';
import { configPaths } from '../../dist/config.js';
import fs from 'node:fs';
import os from 'node:os';

const workspace = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-plugin-'));
fs.writeFileSync(path.join(workspace, 'tug.json'), JSON.stringify({
  name: 'plugin-tests',
  hosts: { node: { ssh: 'test@127.0.0.1', port: 1 } },
  excludes: [],
}));
const configDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-plugin-config-'));
fs.writeFileSync(path.join(configDir, 'hosts.json'), JSON.stringify({
  version: 1,
  hosts: { node: { ssh: 'test@127.0.0.1', port: 1 } },
}));
const stateDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-plugin-state-'));
process.env.TUG_CONFIG_DIR = configDir;
process.env.TUG_STATE_DIR = stateDir;
after(() => {
  fs.rmSync(workspace, { recursive: true, force: true });
  fs.rmSync(configDir, { recursive: true, force: true });
  fs.rmSync(stateDir, { recursive: true, force: true });
});

async function register(sessionDirectory) {
  const tools = [];
  const permissions = [];
  const storage = new Map();
  const ctx = {
    location: { directory: '/different-server-directory' },
    tool: { transform: async (edit) => edit({ add: (tool) => tools.push(tool) }) },
    session: {
      get: async () => ({ location: { directory: sessionDirectory ?? '/nonexistent' } }),
      synthetic: async () => ({}),
    },
    permission: { assert: async (input) => permissions.push(input) },
    storage: {
      get: async (key) => storage.get(key),
      set: async (key, value) => storage.set(key, value),
      remove: async (key) => storage.delete(key),
      scan: async ({ prefix }) => ({ entries: [...storage].filter(([key]) => key.startsWith(prefix)).map(([key, value]) => ({ key, value })) }),
    },
  };
  const cleanup = await plugin.setup(ctx);
  return { tools, cleanup, ctx, permissions };
}

function assertSchema(schema, value, where = '$') {
  const types = Array.isArray(schema.type) ? schema.type : [schema.type];
  const actual = value === null ? 'null' : Array.isArray(value) ? 'array' : typeof value;
  assert.ok(types.includes(actual), `${where}: expected ${types.join('|')}, got ${actual}`);
  if (schema.type === 'object' || (Array.isArray(schema.type) && schema.type.includes('object'))) {
    if (value === null || Array.isArray(value) || typeof value !== 'object') return;
    for (const key of schema.required ?? []) {
      assert.ok(Object.hasOwn(value, key), `${where}: missing required ${key}`);
    }
    for (const [key, entry] of Object.entries(value)) {
      const property = schema.properties?.[key];
      if (property === undefined) {
        if (schema.additionalProperties === false) assert.fail(`${where}: unexpected ${key}`);
        continue;
      }
      assertSchema(property, entry, `${where}.${key}`);
    }
  }
}

function tool(tools, name) {
  const found = tools.find((entry) => entry.name === name);
  assert.ok(found, `missing tool ${name}`);
  return found;
}

const context = { sessionID: 'ses_test', agent: 'build', messageID: 'msg_test', id: 'call_test' };

describe('plugin scan cache adapter policy', () => {
  test('unset, on and unknown use the cache; off disables it; verify audits it', async () => {
    const envFor = (value, state) => ({
      HOME: state,
      TUG_STATE_DIR: state,
      ...(value === undefined ? {} : { TUG_SCAN_CACHE: value }),
    });
    for (const value of [undefined, 'on', 'bogus']) {
      const state = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-plugin-scan-cache-on-'));
      try {
        const options = scanCacheOptionsFor(envFor(value, state));
        assert.ok(options.scanCache, `${value} uses the cache`);
        assert.equal(options.scanVerify, undefined);
        const loaded = await options.scanCache.load({ realpath: Buffer.from('/none'), dev: 1, ino: 1 }, 0);
        assert.equal(loaded.status, 'absent');
        assert.equal(fs.existsSync(path.join(state, 'scan-cache', 'v1')), true);
      } finally {
        fs.rmSync(state, { recursive: true, force: true });
      }
    }
    const offState = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-plugin-scan-cache-off-'));
    try {
      const off = scanCacheOptionsFor(envFor('off', offState));
      assert.equal(off.scanCache, undefined, 'off must not build a store');
      assert.equal(off.scanVerify, undefined);
      assert.equal(fs.existsSync(path.join(offState, 'scan-cache')), false);
    } finally {
      fs.rmSync(offState, { recursive: true, force: true });
    }
    const verifyState = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-plugin-scan-cache-verify-'));
    try {
      const verify = scanCacheOptionsFor(envFor('verify', verifyState));
      assert.ok(verify.scanCache, 'verify uses the cache');
      assert.equal(verify.scanVerify, true);
    } finally {
      fs.rmSync(verifyState, { recursive: true, force: true });
    }
  });
});

describe('OpenCode plugin surface', () => {
  test('registers the thirteen V2 tools with input and output schemas', async () => {
    const { tools, cleanup } = await register(workspace);
    try {
      assert.deepEqual(tools.map((entry) => entry.name).sort(), [
        'tug_download',
        'tug_fetch',
        'tug_gc',
        'tug_hosts',
        'tug_init',
        'tug_job_cancel',
        'tug_job_status',
        'tug_jobs',
        'tug_recover',
        'tug_run',
        'tug_status',
        'tug_sync',
        'tug_upload',
      ]);
      for (const entry of tools) {
        assert.equal(entry.input.type, 'object');
        assert.equal(entry.input.additionalProperties, false);
        assert.equal(entry.output.type, 'object');
        assert.equal(typeof entry.execute, 'function');
      }
      const statusTool = tool(tools, 'tug_status');
      for (const key of ['poolSupported', 'maxReplicas', 'idleMs', 'replicas', 'store']) {
        assert.ok(statusTool.output.properties[key], `tug_status lacks ${key}`);
      }
      const initTool = tool(tools, 'tug_init');
      assert.deepEqual(Object.keys(initTool.input.properties).sort(), ['excludes', 'from', 'hosts', 'requires']);
      assert.deepEqual(initTool.input.required, []);
      for (const name of ['tug_download', 'tug_fetch']) {
        assert.ok(tool(tools, name).input.properties.replicaId, `${name} lacks replicaId`);
        assert.ok(tool(tools, name).output.properties.replicaId, `${name} output lacks replicaId`);
      }
      for (const name of ['tug_run', 'tug_job_status']) {
        assert.ok(tool(tools, name).output.properties.replicaId, `${name} output lacks replicaId`);
      }
      assert.ok(tool(tools, 'tug_jobs').output.properties.jobs.items.properties.replicaId);
    } finally {
      await cleanup();
    }
  });

  test('tug_init creates only the project file and asks tug.init', async () => {
    const project = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-init-project-'));
    const { tools, cleanup, permissions } = await register(project);
    try {
      const result = await tool(tools, 'tug_init').execute({ excludes: ['target/'] }, context);
      assert.equal(result.output.created, true);
      assert.equal(result.output.projectId, configPaths(project).projectId);
      assert.equal(result.output.source, 'fresh');
      assert.equal(result.output.followsRegistry, true);
      assert.equal(permissions.length, 1);
      assert.equal(permissions[0].action, 'tug.init');
      const descriptor = JSON.parse(permissions[0].resources[0]);
      assert.equal(descriptor.projectId, result.output.projectId);
      assert.equal(descriptor.workspaceRoot, fs.realpathSync(project));
      assert.equal(descriptor.projectFile, result.output.projectFile);
      assert.equal(descriptor.scope, 'checkout');
      assert.equal(descriptor.followsRegistry, true);
      assert.deepEqual(descriptor.requires, []);
      assert.deepEqual(descriptor.excludes, ['target/']);
      assert.deepEqual(descriptor.envKeys, []);
      assert.equal(descriptor.rootBase, null);

      const saved = JSON.parse(fs.readFileSync(result.output.projectFile, 'utf8'));
      assert.equal(saved.scope, 'checkout');
      assert.deepEqual(saved.excludes, ['target/']);
      assert.equal(Object.hasOwn(saved, 'roots'), false);

      const again = await tool(tools, 'tug_init').execute({ excludes: [] }, context);
      assert.equal(again.output.created, false);
      assert.equal(permissions.length, 1, 'an existing project asks for no permission');
    } finally {
      await cleanup();
      fs.rmSync(project, { recursive: true, force: true });
    }
  });

  test('tug_init refuses a fresh project without excludes and writes no file', async () => {
    const project = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-init-no-excludes-'));
    const { tools, cleanup, permissions } = await register(project);
    try {
      await assert.rejects(
        tool(tools, 'tug_init').execute({}, context),
        (error) => error.code === 'CONFIG_INVALID' && /excludes/.test(error.message),
      );
      assert.equal(permissions.length, 0);
      assert.equal(fs.existsSync(configPaths(project).projectFile), false);
    } finally {
      await cleanup();
      fs.rmSync(project, { recursive: true, force: true });
    }
  });

  test('a denied tug.init permission leaves no project file', async () => {
    const project = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-init-denied-'));
    const { tools, cleanup, ctx } = await register(project);
    try {
      ctx.permission.assert = async () => { throw new Error('denied by policy'); };
      await assert.rejects(
        tool(tools, 'tug_init').execute({ excludes: [] }, context),
        /denied by policy/,
      );
      assert.equal(fs.existsSync(configPaths(project).projectFile), false);
    } finally {
      await cleanup();
      fs.rmSync(project, { recursive: true, force: true });
    }
  });

  test('the session directory wins over the server cwd', async () => {
    const { tools, cleanup } = await register(workspace);
    try {
      const result = tool(tools, 'tug_job_status');
      await assert.rejects(
        result.execute({ jobId: 'missing' }, context),
        /unknown job missing/,
      );
    } finally {
      await cleanup();
    }
  });

  test('a failing session lookup refuses to guess a workspace', async () => {
    const { tools, cleanup, ctx } = await register(workspace);
    try {
      ctx.session.get = async () => {
        throw new Error('session disappeared');
      };
      await assert.rejects(
        tool(tools, 'tug_hosts').execute({}, context),
        /cannot resolve the workspace of session ses_test/,
      );
    } finally {
      await cleanup();
    }
  });

  test('a session without an absolute directory is refused', async () => {
    const { tools, cleanup, ctx } = await register(workspace);
    try {
      ctx.session.get = async () => ({ location: {} });
      await assert.rejects(
        tool(tools, 'tug_hosts').execute({}, context),
        /no absolute directory/,
      );
    } finally {
      await cleanup();
    }
  });

  test('scratch host listing works without a project config', async () => {
    const { tools, cleanup } = await register('/nonexistent');
    try {
      const result = await tool(tools, 'tug_hosts').execute({ target: 'scratch' }, context);
      assert.equal(result.output.target, 'scratch');
      assert.deepEqual(result.output.hosts.map((host) => host.alias), ['node']);
    } finally {
      await cleanup();
    }
  });

  test('scratch sync is refused before any connection', async () => {
    const { tools, cleanup } = await register(workspace);
    try {
      await assert.rejects(
        tool(tools, 'tug_run').execute({ host: 'node', target: 'scratch', argv: ['true'], sync: 'plan' }, context),
        /scratch has no source tree/,
      );
    } finally {
      await cleanup();
    }
  });

  test('a scratch run carries its target through the permissions', async () => {
    const { tools, cleanup, permissions } = await register(workspace);
    try {
      await assert.rejects(tool(tools, 'tug_run').execute({ host: 'node', target: 'scratch', argv: ['true'] }, context));
      assert.equal(permissions[0].action, 'tug.run');
      assert.equal(permissions[0].metadata.target, 'scratch');
      assert.equal(permissions[1].action, 'shell');
      assert.equal(permissions[1].metadata.target, 'scratch');
    } finally {
      await cleanup();
    }
  });

  test('a projectless chat without a default asks for an explicit target', async () => {
    const chat = path.join(workspace, '.config', 'openchamber', 'chats', 'session-missing');
    fs.mkdirSync(chat, { recursive: true });
    const { tools, cleanup } = await register(chat);
    try {
      const result = tool(tools, 'tug_run');
      await assert.rejects(
        result.execute({ host: 'node', argv: ['true'] }, context),
        /TARGET_REQUIRED|no project workspace/,
      );
    } finally {
      await cleanup();
    }
  });

  test('run evaluates the run and shell permissions for host and exact argv before connecting', async () => {
    const { tools, cleanup, permissions } = await register(workspace);
    try {
      const result = tool(tools, 'tug_run');
      await assert.rejects(result.execute({ host: 'node', argv: ['echo', 'hello world'] }, context));
      assert.deepEqual(permissions.map((entry) => entry.action), ['tug.run', 'shell']);
      assert.deepEqual(permissions[1].resources, ["echo 'hello world'"]);
      assert.deepEqual(permissions[1].save, ["echo 'hello world'"]);
      assert.match(permissions[0].resources[0], /"host":"node"/);
    } finally {
      await cleanup();
    }
  });

  test('run approval changes when an environment value changes', async () => {
    const { tools, cleanup, permissions } = await register(workspace);
    try {
      const result = tool(tools, 'tug_run');
      await assert.rejects(result.execute({ host: 'node', argv: ['true'], env: { MODE: 'one' } }, context));
      await assert.rejects(result.execute({ host: 'node', argv: ['true'], env: { MODE: 'two' } }, context));
      const descriptors = permissions.filter((entry) => entry.action === 'tug.run').map((entry) => entry.resources[0]);
      assert.equal(descriptors.length, 2);
      assert.notEqual(descriptors[0], descriptors[1]);
    } finally {
      await cleanup();
    }
  });

  test('cancel rejects an unknown job before asking for permission', async () => {
    const { tools, cleanup, permissions } = await register(workspace);
    try {
      const result = tool(tools, 'tug_job_cancel');
      await assert.rejects(
        result.execute({ jobId: 'missing' }, context),
        /unknown job/,
      );
      assert.equal(permissions.length, 0);
    } finally {
      await cleanup();
    }
  });

  test('run permission binds target, sync mode and excludes', async () => {
    const { tools, cleanup, permissions } = await register(workspace);
    try {
      await assert.rejects(tool(tools, 'tug_run').execute({
        host: 'node',
        argv: ['true'],
        sync: 'apply',
        excludes: ['secret/'],
      }, context));
      const descriptor = JSON.parse(permissions[0].resources[0]);
      assert.equal(descriptor.workspace, 'plugin-tests');
      assert.equal(descriptor.target, 'workspace');
      assert.equal(descriptor.sync, 'apply');
      assert.deepEqual(descriptor.excludes, ['secret/']);
    } finally {
      await cleanup();
    }
  });

  test('sync apply uses its dedicated permission', async () => {
    const { tools, cleanup, permissions } = await register(workspace);
    try {
      const result = tool(tools, 'tug_sync');
      await assert.rejects(result.execute({ host: 'node', mode: 'apply' }, context));
      assert.equal(permissions.length, 1);
      assert.equal(permissions[0].action, 'tug.sync');
      const descriptor = JSON.parse(permissions[0].resources[0]);
      assert.equal(descriptor.workspaceId, 'plugin-tests');
      assert.equal(descriptor.host, 'node');
      assert.equal(descriptor.ssh, 'test@127.0.0.1');
      assert.equal(descriptor.root, '~/.cache/tug/plugin-tests');
      assert.equal(descriptor.mode, 'apply');
      assert.equal(descriptor.planToken, null);
    } finally {
      await cleanup();
    }
  });

  test('gc is a dry run unless it is explicitly applied', async () => {
    const { tools, cleanup, permissions } = await register(workspace);
    try {
      await assert.rejects(tool(tools, 'tug_gc').execute({ host: 'node' }, context));
      assert.equal(permissions[0].action, 'tug.gc');
      assert.equal(permissions[0].metadata.dryRun, true);
      await assert.rejects(tool(tools, 'tug_gc').execute({ host: 'node', dryRun: false, minAge: '1h' }, context));
      assert.equal(permissions[1].metadata.dryRun, false);
      assert.equal(permissions[1].metadata.minAgeMs, 3_600_000);
    } finally {
      await cleanup();
    }
  });

  test('a process scan asks for its own permission before connecting', async () => {
    const { tools, cleanup, permissions } = await register(workspace);
    try {
      await assert.rejects(
        tool(tools, 'tug_status').execute({ host: 'node', processes: true }, context),
      );
      assert.equal(permissions.length, 1);
      assert.equal(permissions[0].action, 'tug.processes');
      assert.match(permissions[0].resources[0], /^node@test@127\.0\.0\.1:1:.*:processes$/);
    } finally {
      await cleanup();
    }
  });

  test('upload asks for read and the transfer permission on the canonical source', async () => {
    const { tools, cleanup, permissions } = await register(workspace);
    const source = path.join(workspace, 'upload-source.txt');
    fs.writeFileSync(source, 'payload');
    try {
      await assert.rejects(tool(tools, 'tug_upload').execute({
        host: 'node',
        target: 'scratch',
        localPath: 'upload-source.txt',
        remotePath: 'upload.txt',
      }, context));
      assert.deepEqual(permissions.map((entry) => entry.action), ['read', 'tug.upload']);
      assert.deepEqual(permissions[0].resources, [source]);
      assert.deepEqual(permissions[1].resources, [`node@test@127.0.0.1:1:~/.cache/tug/scratch/${crypto.createHash('sha256').update(context.sessionID).digest('hex').slice(0,16)}:${source}->upload.txt`]);
    } finally {
      await cleanup();
    }
  });

  test('download binds edit and the transfer permission to the same canonical target', async () => {
    const { tools, cleanup, permissions } = await register(workspace);
    try {
      await assert.rejects(tool(tools, 'tug_download').execute({
        host: 'node',
        target: 'scratch',
        remotePath: 'remote.txt',
        localPath: 'download-target.txt',
      }, context));
      assert.deepEqual(permissions.map((entry) => entry.action), ['edit', 'tug.download']);
      const target = path.join(workspace, 'download-target.txt');
      assert.deepEqual(permissions[0].resources, [target]);
      assert.deepEqual(permissions[1].resources, [`node@test@127.0.0.1:1:~/.cache/tug/scratch/${crypto.createHash('sha256').update(context.sessionID).digest('hex').slice(0,16)}:remote.txt->${target}:replica:auto`]);
      assert.equal(permissions[1].metadata.replicaId, null);
    } finally {
      await cleanup();
    }
  });

  test('fetch checks the final local edit target before connecting', async () => {
    const { tools, cleanup, permissions } = await register(workspace);
    fs.mkdirSync(path.join(workspace, 'out'), { recursive: true });
    try {
      const result = tool(tools, 'tug_fetch');
      await assert.rejects(result.execute({ host: 'node', artifact: 'out.txt', dest: path.join(workspace, 'out') }, context));
      assert.deepEqual(permissions.map((entry) => entry.action), ['edit', 'tug.download']);
      const target = path.join(workspace, 'out', 'out.txt');
      assert.deepEqual(permissions[0].resources, [target]);
      assert.deepEqual(permissions[1].resources, [`node@test@127.0.0.1:1:~/.cache/tug/plugin-tests:out.txt->${target}:replica:auto`]);
      assert.equal(permissions[1].metadata.replicaId, null);
    } finally {
      await cleanup();
    }
  });
});

test('background exec and job outputs match their declared schemas', async () => {
  const { tools, cleanup } = await register(workspace);
  try {
    const config = {
      name: 'plugin-tests',
      dir: workspace,
      hosts: {},
      excludes: [],
      env: {},
      shell: 'bash',
    };
    const host = { alias: 'node', transport: { kind: 'ssh', ssh: 'test@127.0.0.1', port: 1 }, root: '/replica', tags: [], maxReplicas: 4, replicaIdleHours: 168 };
    const sync = {
      changes: 1,
      generation: 2,
      planDigest: 'sha256:plan',
      planToken: null,
      items: [],
      changesTruncated: false,
      replicaId: 0,
    };
    const backgroundRun = runOutput(
      config,
      host,
      ['true'],
      true,
      'running',
      sync,
      null,
      'job-aaaaaaaaaaaaaaaaaaaaaaaa',
      true,
      'workspace',
      7,
    );
    assert.equal(backgroundRun.replicaId, 7);
    assertSchema(tool(tools, 'tug_run').output, backgroundRun);
    const pendingRun = runOutput(
      config,
      host,
      ['true'],
      true,
      'queued',
      sync,
      null,
      'job-dddddddddddddddddddddddd',
      true,
      'workspace',
    );
    assert.equal(pendingRun.replicaId, null, 'a background result must not borrow the preparation replica');

    const stored = storedJobOutput({
      key: 'plugin-tests\0node\0job-cccccccccccccccccccccccc',
      jobId: 'job-cccccccccccccccccccccccc',
      sessionID: 'ses_test',
      workspace: 'plugin-tests',
      directory: workspace,
      target: 'workspace',
      host: 'node',
      argv: ['true'],
      state: 'running',
      supervised: true,
      replicaId: 3,
      generation: 4,
      manifestDigest: `sha256:${'3'.repeat(64)}`,
      notificationID: 'msg_tug_test',
      startedAt: 1,
      stdoutBytes: 0,
      stderrBytes: 0,
      stdoutTail: '',
      stderrTail: '',
      notified: false,
    });
    assert.equal(stored.replicaId, 3);
    assertSchema(tool(tools, 'tug_job_status').output, stored);
    assertSchema(tool(tools, 'tug_job_cancel').output, stored);
  } finally {
    await cleanup();
  }
});

const agentBinary = path.resolve(process.env.TUG_AGENT_BIN ?? 'agent/target/debug/tug-agent');

describe('tug.own split through a local agent', { skip: !fs.existsSync(agentBinary) && `agent binary not built at ${agentBinary}` }, () => {
  test('a strict user can allow tug.sync but deny tug.own; the grant is blocked before any apply', async () => {
    const base = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-own-split-'));
    const project = path.join(base, 'project');
    const remote = path.join(base, 'remote');
    const stateDir = path.join(base, 'agent-state');
    fs.mkdirSync(project);
    fs.mkdirSync(stateDir);
    fs.writeFileSync(path.join(project, 'app.txt'), 'app\n');
    fs.writeFileSync(path.join(project, 'tug.json'), JSON.stringify({
      name: 'own-split',
      hosts: { local: { ssh: 'u@local', port: 22, root: remote } },
      excludes: [],
      env: {},
    }));
    const wrapper = path.join(base, 'ssh-local');
    fs.writeFileSync(wrapper, '#!/bin/sh\nexec "$TUG_AGENT_BIN" stdio\n');
    fs.chmodSync(wrapper, 0o755);

    const previous = {
      ssh: process.env.TUG_SSH_PATH,
      agent: process.env.TUG_AGENT_BIN,
      state: process.env.TUG_AGENT_STATE_DIR,
    };
    process.env.TUG_SSH_PATH = wrapper;
    process.env.TUG_AGENT_BIN = agentBinary;
    process.env.TUG_AGENT_STATE_DIR = stateDir;
    const { tools, cleanup, ctx } = await register(project);
    try {
      const asserted = [];
      ctx.permission.assert = async (input) => {
        asserted.push(input);
        if (input.action === 'tug.own') throw new Error('own denied by policy');
      };
      await assert.rejects(
        tool(tools, 'tug_sync').execute({ host: 'local', mode: 'apply', grantOwnership: true }, context),
        /own denied by policy/,
      );
      assert.deepEqual(asserted.map((entry) => entry.action), ['tug.sync', 'tug.own']);
      assert.equal(fs.existsSync(remote), false, 'a denied tug.own must not apply the grant');

      asserted.length = 0;
      ctx.permission.assert = async (input) => { asserted.push(input); };
      const result = await tool(tools, 'tug_sync').execute({
        host: 'local',
        mode: 'apply',
        grantOwnership: true,
      }, context);
      assert.deepEqual(asserted.map((entry) => entry.action), ['tug.sync', 'tug.own']);
      const own = asserted.find((entry) => entry.action === 'tug.own');
      const descriptor = JSON.parse(own.resources[0]);
      assert.equal(descriptor.workspaceId, 'own-split');
      assert.equal(descriptor.host, 'local');
      assert.equal(descriptor.root, remote);
      assert.equal(typeof descriptor.matcherDigest, 'string');
      assert.ok(descriptor.matcherDigest.length > 0);
      assert.equal(descriptor.foreign, 0);
      assert.deepEqual(descriptor.paths, []);
      assert.equal(typeof descriptor.planToken, 'string');
      assert.equal(result.output.generation, 1);
      assert.equal(fs.readFileSync(path.join(remote, 'app.txt'), 'utf8'), 'app\n');
    } finally {
      await cleanup();
      if (previous.ssh === undefined) delete process.env.TUG_SSH_PATH;
      else process.env.TUG_SSH_PATH = previous.ssh;
      if (previous.agent === undefined) delete process.env.TUG_AGENT_BIN;
      else process.env.TUG_AGENT_BIN = previous.agent;
      if (previous.state === undefined) delete process.env.TUG_AGENT_STATE_DIR;
      else process.env.TUG_AGENT_STATE_DIR = previous.state;
      fs.rmSync(base, { recursive: true, force: true });
    }
  });
});
