import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import {
  configPaths,
  loadConfig,
  loadConfigDocuments,
  loadHostRegistry,
  saveConfigDocuments,
} from '../../dist/config.js';
import { currentBootTime, lockActive, supervisorAlive, supervisorHealthy } from '../../dist/jobs/health.js';
import {
  SUPERVISOR_PROTOCOL,
  isJobRecord,
  isStartRequest,
  jobHostOf,
  transportOfJobHost,
} from '../../dist/jobs/protocol.js';
import { JobStore } from '../../dist/jobs/store.js';
import { BackgroundJobs } from '../../dist/plugin/background.js';
import plugin from '../../dist/plugin/index.js';
import { SupervisedJobRegistry } from '../../dist/plugin/supervised.js';
import { SupervisorCore } from '../../dist/supervisor/core.js';
import { acquireLock } from '../../dist/supervisor/main.js';
import { connectHost, syncPlanToken } from '../../dist/protocol/operations.js';
import { scratchIdentity } from '../../dist/scratch.js';import {
  endpointFields,
  endpointIdentity,
  irohArgs,
  irohHelperPath,
  irohKeyPath,
} from '../../dist/protocol/transport.js';

const roots = [];
after(() => {
  for (const root of roots) fs.rmSync(root, { recursive: true, force: true });
});

function temp(prefix = 'fleet-iroh-') {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  roots.push(directory);
  return directory;
}

function writeJson(file, value) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`, { mode: 0o600 });
}

function readJson(file) {
  return JSON.parse(fs.readFileSync(file, 'utf8'));
}

const NODE = 'ab'.repeat(32);
const NODE_OTHER = 'cd'.repeat(32);
const STUB = path.resolve('test/fixtures/iroh-stub.js');
const CLI = path.resolve('bin/fleet.js');
const AGENT = path.resolve(process.env.FLEET_AGENT_BIN ?? 'agent/target/debug/fleet-agent');
const AGENT_READY = fs.existsSync(AGENT);

const SSH_HOST = { alias: 'box', ssh: 'philipp@10.0.0.5', port: 2222, root: '/w' };

function irohHost(overrides = {}) {
  return {
    alias: 'peer',
    root: '/w',
    transport: { kind: 'iroh', nodeId: NODE, ...overrides },
  };
}

/** The 0.14 host/request reader, reduced to the structural checks this slice changes. */
function oldIsHost(value) {
  return !!value && typeof value === 'object' && !Array.isArray(value)
    && typeof value.alias === 'string' && value.alias.length > 0
    && typeof value.ssh === 'string' && value.ssh.length > 0
    && Number.isInteger(value.port) && value.port >= 1 && value.port <= 65535
    && typeof value.root === 'string' && value.root.length > 0;
}

function oldIsStartRequest(value) {
  return !!value && typeof value === 'object'
    && oldIsHost(value.host)
    && typeof value.agentPath === 'string' && value.agentPath.length > 0;
}

function oldIsSupervisorLock(value) {
  // 0.14 recognised protocols 1 and 2 only; readLock returned null for anything else.
  return !!value
    && (value.protocol === 1 || value.protocol === 2)
    && typeof value.instance === 'string'
    && Number.isInteger(value.pid);
}

function startRequest(overrides = {}) {
  return {
    version: 1,
    jobId: 'job-aaaaaaaaaaaaaaaaaaaaaaaa',
    sessionID: 'ses_iroh',
    workspace: 'iroh',
    directory: '/tmp/iroh',
    host: SSH_HOST,
    argv: ['true'],
    env: {},
    requestedAt: 100,
    ...overrides,
  };
}

function record(overrides = {}) {
  return {
    version: 1,
    jobId: 'job-bbbbbbbbbbbbbbbbbbbbbbbb',
    sessionID: 'ses_iroh',
    workspace: 'iroh',
    directory: '/tmp/iroh',
    host: SSH_HOST,
    argv: ['true'],
    state: 'running',
    startedAt: Date.now() - 1000,
    updatedAt: Date.now() - 1000,
    stdoutBytes: 0,
    stderrBytes: 0,
    stdoutTail: '',
    stderrTail: '',
    supervisor: { pid: process.pid, instance: 'v2', startedAt: 1, version: 'test' },
    ...overrides,
  };
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 25));

describe('iroh host configuration', () => {
  test('an iroh host round-trips through the editor documents byte-identically', () => {
    const workspace = temp('fleet-iroh-config-workspace-');
    const configDir = temp('fleet-iroh-config-dir-');
    const hostsFile = path.join(configDir, 'hosts.json');
    writeJson(hostsFile, {
      version: 1,
      hosts: {
        peer: {
          transport: {
            kind: 'iroh',
            nodeId: NODE,
            relay: 'https://relay.example/',
            addrs: ['127.0.0.1:4100', '[::1]:4100'],
          },
          tags: ['linux', 'gpu'],
          allow: ['workspace', 'scratch'],
          maxReplicas: 3,
          replicaIdleHours: 24,
        },
      },
    });
    const before = fs.readFileSync(hostsFile, 'utf8');
    const documents = loadConfigDocuments(workspace, { configDir });
    assert.equal(documents.hosts.hosts.peer.transport.nodeId, NODE);
    saveConfigDocuments(workspace, documents.hosts, documents.project, {
      configDir,
      expectedRevision: documents.revision,
    });
    assert.equal(fs.readFileSync(hostsFile, 'utf8'), before);

    const config = loadConfig(workspace, { configDir });
    const host = config.hosts.peer;
    assert.equal(host.transport.kind, 'iroh');
    assert.equal(host.transport.nodeId, NODE);
    assert.equal(host.transport.relay, 'https://relay.example/');
    assert.deepEqual(host.transport.addrs, ['127.0.0.1:4100', '[::1]:4100']);
    assert.deepEqual(host.tags, ['linux', 'gpu']);
    assert.deepEqual(host.allow, ['workspace', 'scratch']);
    assert.equal(host.maxReplicas, 3);
    assert.equal(host.replicaIdleHours, 24);
    assert.equal(endpointIdentity(host.transport), `iroh:${NODE}`);
  });

  test('an uppercase node id is canonicalized to lowercase', () => {
    const configDir = temp('fleet-iroh-upper-');
    const hostsFile = path.join(configDir, 'hosts.json');
    writeJson(hostsFile, {
      version: 1,
      hosts: { peer: { transport: { kind: 'iroh', nodeId: NODE.toUpperCase() } } },
    });
    const registry = loadHostRegistry(hostsFile);
    assert.equal(registry.hosts.peer.transport.nodeId, NODE);
  });

  test('mixed, unknown and malformed entries are rejected', () => {
    const cases = [
      [{ ssh: 'u@h', transport: { kind: 'iroh', nodeId: NODE } }, /never both/],
      [{ port: 22, transport: { kind: 'iroh', nodeId: NODE } }, /never both/],
      [{ transport: { kind: 'quic', nodeId: NODE } }, /kind must be "iroh"/],
      [{ transport: { kind: 'iroh', nodeId: NODE, port: 22 } }, /unknown key/],
      [{ transport: { kind: 'iroh', nodeId: 'abc' } }, /64 hexadecimal/],
      [{ transport: { kind: 'iroh', nodeId: 'zz'.repeat(32) } }, /64 hexadecimal/],
      [{ transport: { kind: 'iroh', nodeId: NODE, relay: 'sometimes' } }, /relay/],
      [{ transport: { kind: 'iroh', nodeId: NODE, addrs: ['example.com:1234'] } }, /ip:port/],
      [{ transport: { kind: 'iroh', nodeId: NODE }, extra: true }, /unknown key/],
    ];
    for (const [entry, expected] of cases) {
      const configDir = temp('fleet-iroh-invalid-');
      const file = path.join(configDir, 'hosts.json');
      writeJson(file, { version: 1, hosts: { peer: entry } });
      assert.throws(() => loadHostRegistry(file), expected, JSON.stringify(entry));
    }

    const configDir = temp('fleet-iroh-invalid-top-');
    const file = path.join(configDir, 'hosts.json');
    writeJson(file, {
      version: 1,
      hosts: { peer: { transport: { kind: 'iroh', nodeId: NODE } } },
      unexpected: true,
    });
    assert.throws(() => loadHostRegistry(file), /unknown key/);
  });

  test('the legacy fleet.json stays SSH-only', () => {
    const workspace = temp('fleet-iroh-legacy-');
    const configDir = temp('fleet-iroh-legacy-config-');
    writeJson(path.join(workspace, 'fleet.json'), {
      name: 'legacy-iroh',
      hosts: { peer: { transport: { kind: 'iroh', nodeId: NODE }, root: '/w' } },
    });
    assert.throws(() => loadConfig(workspace, { configDir }), /unknown key/);
  });

  test('fleet init registers an iroh endpoint and refuses a mixed form', () => {
    const project = temp('fleet-iroh-init-');
    const configDir = temp('fleet-iroh-init-config-');
    const created = spawnSync(process.execPath, [
      CLI, 'init', '--host', 'edge', '--node', NODE.toUpperCase(),
      '--relay', 'disabled',
      '--addr', '127.0.0.1:4100',
      '--addr', '[::1]:4100',
      '--name', 'edge-project',
      '--tag', 'linux',
      '--config-dir', configDir,
    ], { cwd: project, encoding: 'utf8' });
    assert.equal(created.status, 0, created.stderr);
    const hosts = readJson(path.join(configDir, 'hosts.json'));
    assert.deepEqual(hosts.hosts.edge.transport, {
      kind: 'iroh',
      nodeId: NODE,
      relay: 'disabled',
      addrs: ['127.0.0.1:4100', '[::1]:4100'],
    });
    assert.deepEqual(hosts.hosts.edge.tags, ['linux']);

    const mixed = spawnSync(process.execPath, [
      CLI, 'init', '--host', 'both', '--ssh', 'u@h', '--node', NODE, '--config-dir', configDir,
    ], { cwd: project, encoding: 'utf8' });
    assert.equal(mixed.status, 2);
    assert.match(mixed.stderr, /not both/);

    const port = spawnSync(process.execPath, [
      CLI, 'init', '--host', 'both', '--node', NODE, '--port', '22', '--config-dir', configDir,
    ], { cwd: project, encoding: 'utf8' });
    assert.equal(port.status, 2);
    assert.match(port.stderr, /--port is only valid with --ssh/);
  });
});

describe('iroh endpoint identity, args and paths', () => {
  test('identity is iroh:<nodeId>; relay and addrs never change it', () => {
    const base = { kind: 'iroh', nodeId: NODE };
    assert.equal(endpointIdentity(base), `iroh:${NODE}`);
    assert.equal(endpointIdentity({ ...base, nodeId: NODE.toUpperCase() }), `iroh:${NODE}`);
    assert.equal(endpointIdentity({ ...base, relay: 'disabled' }), `iroh:${NODE}`);
    assert.equal(endpointIdentity({ ...base, relay: 'https://relay.example/' }), `iroh:${NODE}`);
    assert.equal(endpointIdentity({ ...base, addrs: ['127.0.0.1:4100'] }), `iroh:${NODE}`);

    assert.deepEqual(endpointFields(base), { transport: { kind: 'iroh', nodeId: NODE } });
    assert.deepEqual(
      endpointFields({ ...base, relay: 'disabled', addrs: ['127.0.0.1:4100'] }),
      { transport: { kind: 'iroh', nodeId: NODE, relay: 'disabled', addrs: ['127.0.0.1:4100'] } },
    );
    assert.deepEqual(
      endpointFields({ kind: 'ssh', ssh: 'philipp@10.0.0.5', port: 2222 }),
      { ssh: 'philipp@10.0.0.5', port: 2222 },
    );
  });

  test('a plan token binds the node id, not the routing hints', () => {
    const input = {
      workspaceId: 'iroh',
      root: '/w',
      excludes: ['target/'],
      desiredManifestDigest: `sha256:${'a'.repeat(64)}`,
      matcherDigest: `sha256:${'b'.repeat(64)}`,
      foreignDigest: `sha256:${'c'.repeat(64)}`,
    };
    const base = syncPlanToken({ ...input, hostIdentity: `iroh:${NODE}` });
    assert.equal(syncPlanToken({
      ...input,
      hostIdentity: endpointIdentity({ kind: 'iroh', nodeId: NODE, relay: 'disabled', addrs: ['127.0.0.1:4100'] }),
    }), base);
    assert.equal(syncPlanToken({
      ...input,
      hostIdentity: endpointIdentity({ kind: 'iroh', nodeId: NODE, relay: 'https://relay.example/' }),
    }), base);
    assert.notEqual(syncPlanToken({
      ...input,
      hostIdentity: endpointIdentity({ kind: 'iroh', nodeId: NODE_OTHER }),
    }), base);
  });

  test('the frozen helper argv is produced for a connect', () => {
    assert.deepEqual(
      irohArgs({ kind: 'iroh', nodeId: NODE }, '/state/iroh.key'),
      [
        'connect',
        '--node', NODE,
        '--key', '/state/iroh.key',
        '--relay', 'n0',
        '--connect-timeout-ms', '10000',
      ],
    );
    assert.deepEqual(
      irohArgs({
        kind: 'iroh',
        nodeId: NODE,
        relay: 'disabled',
        addrs: ['127.0.0.1:4100', '[::1]:4100'],
      }, '/state/iroh.key'),
      [
        'connect',
        '--node', NODE,
        '--key', '/state/iroh.key',
        '--relay', 'disabled',
        '--addr', '127.0.0.1:4100',
        '--addr', '[::1]:4100',
        '--connect-timeout-ms', '10000',
      ],
    );
  });

  test('helper and key resolution honor the environment and never fall back to SSH', () => {
    const directory = temp('fleet-iroh-paths-');
    const helper = path.join(directory, 'fleet-iroh');
    fs.writeFileSync(helper, '#!/bin/sh\nexit 0\n', { mode: 0o755 });
    assert.equal(irohHelperPath({ FLEET_IROH_BIN: 'fleet-iroh' }, directory), helper);
    assert.equal(irohHelperPath({ PATH: directory }, directory), helper);
    assert.throws(
      () => irohHelperPath({ PATH: temp('fleet-iroh-empty-path-') }, directory),
      /iroh transport unavailable: fleet-iroh was not found in PATH/,
    );
    assert.throws(
      () => irohHelperPath({ FLEET_IROH_BIN: path.join(directory, 'missing') }, directory),
      /iroh transport unavailable: .* is not an executable file/,
    );

    assert.equal(irohKeyPath({ FLEET_IROH_KEY: 'keys/iroh.key' }, directory), path.join(directory, 'keys/iroh.key'));
    assert.equal(irohKeyPath({ FLEET_STATE_DIR: '/state/root' }), '/state/root/iroh.key');
    assert.ok(irohKeyPath({ FLEET_STATE_DIR: 'relative/state', HOME: '/home/person' }).endsWith('/.local/state/openchamber-fleet/iroh.key'));
    assert.ok(irohKeyPath({ HOME: '/home/person' }).endsWith('/.local/state/openchamber-fleet/iroh.key'));
  });
});

describe('iroh durable job records', () => {
  test('the SSH JobHost JSON stays byte-identical', () => {
    const host = jobHostOf({
      alias: 'box',
      transport: { kind: 'ssh', ssh: 'philipp@10.0.0.5', port: 2222 },
      root: '/w',
    });
    assert.equal(
      JSON.stringify(host),
      '{"alias":"box","ssh":"philipp@10.0.0.5","port":2222,"root":"/w"}',
    );
    assert.deepEqual(transportOfJobHost(host), { kind: 'ssh', ssh: 'philipp@10.0.0.5', port: 2222 });
  });

  test('an iroh record carries no ssh/port and round-trips', () => {
    const host = jobHostOf({
      alias: 'peer',
      transport: {
        kind: 'iroh',
        nodeId: NODE.toUpperCase(),
        relay: 'disabled',
        addrs: ['127.0.0.1:4100'],
      },
      root: '/w',
    });
    assert.equal(
      JSON.stringify(host),
      `{"alias":"peer","root":"/w","transport":{"kind":"iroh","nodeId":"${NODE}","relay":"disabled","addrs":["127.0.0.1:4100"]}}`,
    );
    assert.equal('ssh' in host, false);
    assert.equal('port' in host, false);
    assert.deepEqual(transportOfJobHost(host), {
      kind: 'iroh',
      nodeId: NODE,
      relay: 'disabled',
      addrs: ['127.0.0.1:4100'],
    });
    assert.equal(oldIsHost(host), false);
  });

  test('a 0.14 SSH record reads as SSH and rewrites byte-identically', () => {
    const store = new JobStore(temp('fleet-iroh-old-record-'));
    store.ensure();
    const oldHost = { alias: 'box', ssh: 'philipp@10.0.0.5', port: 2222, root: '/w' };
    assert.equal(oldIsHost(oldHost), true);
    const oldRecord = record({ host: oldHost });
    store.writeJob(oldRecord);
    assert.equal(isJobRecord(oldRecord), true);
    const read = store.readJob(oldRecord.jobId);
    assert.deepEqual(read, oldRecord);
    assert.equal(JSON.stringify(read.host), JSON.stringify(oldHost));
    const rewritten = jobHostOf({
      alias: read.host.alias,
      transport: transportOfJobHost(read.host),
      root: read.host.root,
    });
    assert.deepEqual(rewritten, oldHost);
    assert.equal(JSON.stringify(rewritten), JSON.stringify(oldHost));
  });

  test('an iroh record is structurally invisible to a 0.14 reader', () => {
    const store = new JobStore(temp('fleet-iroh-record-'));
    store.ensure();
    const host = jobHostOf({
      alias: 'peer',
      transport: { kind: 'iroh', nodeId: NODE },
      root: '/w',
    });
    const value = record({ host });
    assert.equal(isJobRecord(value), true);
    store.writeJob(value);
    const read = store.readJob(value.jobId);
    assert.ok(read);
    assert.equal(oldIsHost(read.host), false);
    assert.equal(isJobRecord({ ...value, host: { ...host, ssh: 'u@h' } }), false);
    assert.equal(isJobRecord({ ...value, host: { ...host, port: 22 } }), false);
    assert.equal(isJobRecord({ ...value, host: { ...SSH_HOST, transport: { kind: 'iroh', nodeId: NODE } } }), false);
  });

  test('StartRequest accepts exactly the SSH or iroh transport fields', () => {
    const irohHostRecord = jobHostOf({
      alias: 'peer',
      transport: { kind: 'iroh', nodeId: NODE },
      root: '/w',
    });
    const validSsh = startRequest({ agentPath: 'fleet-agent' });
    assert.equal(isStartRequest(validSsh), true);
    assert.equal(isStartRequest({ ...validSsh, agentPath: undefined }), false);
    assert.equal(isStartRequest({ ...validSsh, helperPath: '/opt/fleet-iroh' }), false);

    const validIroh = startRequest({
      host: irohHostRecord,
      agentPath: undefined,
      helperPath: '/opt/fleet-iroh',
      keyPath: '/state/iroh.key',
    });
    assert.equal(isStartRequest(validIroh), true);
    assert.equal(isStartRequest({ ...validIroh, helperPath: undefined }), false);
    assert.equal(isStartRequest({ ...validIroh, keyPath: undefined }), false);
    assert.equal(isStartRequest({ ...validIroh, helperPath: 'relative/fleet-iroh' }), false);
    assert.equal(isStartRequest({ ...validIroh, keyPath: 'iroh.key' }), false);
    assert.equal(isStartRequest({ ...validIroh, agentPath: 'fleet-agent' }), false);
    assert.equal(isStartRequest({ ...validIroh, sshPath: '/usr/bin/ssh' }), false);
    assert.equal(isStartRequest({ ...validIroh, sshEnv: { SSH_AUTH_SOCK: '/sock' } }), false);
    assert.equal(isStartRequest({
      ...validIroh,
      host: { ...irohHostRecord, transport: { ...irohHostRecord.transport, nodeId: NODE.toUpperCase() } },
    }), false);
    assert.equal(oldIsStartRequest(validIroh), false);
  });

  test('the supervisor starts an iroh request with the helper and key paths', async () => {
    const store = new JobStore(temp('fleet-iroh-supervisor-'));
    store.ensure();
    const calls = { connect: 0, start: 0, host: null, options: null };
    const pending = deferred();
    const client = {
      request: async (_method, _params) => ({ released: true }),
      close: () => {},
    };
    const executor = {
      connect: async (host, options) => {
        calls.connect += 1;
        calls.host = host;
        calls.options = options;
        return client;
      },
      start: async () => {
        calls.start += 1;
        return {
          jobId: 'remote-iroh',
          result: pending.promise,
          cancel: async () => {},
          close: () => {},
        };
      },
    };
    const core = new SupervisorCore({ store, instance: 'inst', startedAt: 1, version: 'test', executor });
    const jobId = 'job-cccccccccccccccccccccccc';
    store.createRequest(startRequest({
      jobId,
      host: jobHostOf({ alias: 'peer', transport: { kind: 'iroh', nodeId: NODE }, root: '/w' }),
      agentPath: undefined,
      helperPath: '/opt/fleet-iroh',
      keyPath: '/state/iroh.key',
    }));
    await core.tick();
    await settle();
    assert.equal(calls.connect, 1);
    assert.equal(calls.start, 1);
    assert.equal(calls.host.transport.kind, 'iroh');
    assert.equal(calls.host.transport.nodeId, NODE);
    assert.equal(calls.options.helperPath, '/opt/fleet-iroh');
    assert.equal(calls.options.keyPath, '/state/iroh.key');
    assert.equal(calls.options.agentPath, undefined);
    assert.equal(store.readJob(jobId).state, 'running');

    pending.resolve({
      jobId: 'remote-iroh',
      state: 'succeeded',
      exitCode: 0,
      signal: null,
      stdout: Buffer.alloc(0),
      stderr: Buffer.alloc(0),
    });
    await settle();
    assert.equal(store.readJob(jobId).state, 'succeeded');
  });
});

describe('iroh endpoint-bound permission descriptors', () => {
  // sha256(JSON.stringify([])); the descriptor hashes the merged environment.
  const ENV_DIGEST = '4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945';
  const ROOT = '~/.cache/openchamber-fleet/iroh-golden';
  const context = {
    sessionID: 'ses_iroh_descriptors',
    agent: 'build',
    messageID: 'msg_iroh_descriptors',
    id: 'call_iroh_descriptors',
  };
  const ENDPOINT_ACTIONS = new Set([
    'fleet.sync',
    'fleet.exec',
    'fleet.run',
    'fleet.download',
    'fleet.upload',
    'fleet.recover',
    'fleet.gc',
  ]);

  function descriptorWorkspace() {
    const root = temp('fleet-iroh-descriptors-');
    const workspace = path.join(root, 'project');
    const configDir = path.join(root, 'config');
    const stateDir = path.join(root, 'state');
    fs.mkdirSync(workspace, { recursive: true });
    fs.mkdirSync(configDir, { recursive: true });
    fs.mkdirSync(stateDir, { recursive: true });
    writeJson(path.join(configDir, 'hosts.json'), {
      version: 1,
      hosts: { peer: { transport: { kind: 'iroh', nodeId: NODE } } },
    });
    const paths = configPaths(workspace, { configDir });
    writeJson(paths.projectFile, {
      version: 1,
      name: 'iroh-golden',
      roots: {},
      excludes: [],
      env: {},
      shell: 'bash',
    });
    fs.mkdirSync(path.join(workspace, 'out'));
    fs.writeFileSync(path.join(workspace, 'source.txt'), 'source\n');
    return { root, workspace, configDir, stateDir };
  }

  async function register(workspace, configDir, stateDir) {
    const tools = [];
    const permissions = [];
    const storage = new Map();
    const ctx = {
      location: { directory: workspace },
      tool: { transform: async (edit) => edit({ add: (tool) => tools.push(tool) }) },
      session: {
        get: async () => ({ location: { directory: workspace } }),
        synthetic: async () => ({}),
      },
      permission: {
        assert: async (input) => {
          permissions.push(input);
          if (ENDPOINT_ACTIONS.has(input.action)) throw new Error(`permission sentinel: ${input.action}`);
        },
      },
      storage: {
        get: async (key) => storage.get(key),
        set: async (key, value) => storage.set(key, value),
        remove: async (key) => storage.delete(key),
        scan: async ({ prefix }) => ({ entries: [...storage].filter(([key]) => key.startsWith(prefix)).map(([key, value]) => ({ key, value })) }),
      },
    };
    const cleanup = await plugin.setup(ctx);
    return { tools, permissions, cleanup };
  }

  test('all eight iroh descriptors carry the iroh transport and no ssh/port', async () => {
    const env = descriptorWorkspace();
    const previousConfig = process.env.FLEET_CONFIG_DIR;
    const previousState = process.env.FLEET_STATE_DIR;
    process.env.FLEET_CONFIG_DIR = env.configDir;
    process.env.FLEET_STATE_DIR = env.stateDir;
    const { tools, permissions, cleanup } = await register(env.workspace, env.configDir, env.stateDir);
    try {
      const capture = async (name, input, action) => {
        const before = permissions.length;
        await assert.rejects(tools.find((entry) => entry.name === name).execute(input, context), /permission sentinel/);
        const entry = permissions.slice(before).find((candidate) => candidate.action === action);
        assert.ok(entry, `${name} did not request ${action}`);
        return entry;
      };
      const transport = `"transport":{"kind":"iroh","nodeId":"${NODE}"}`;

      const sync = await capture('fleet_sync', { host: 'peer', mode: 'apply' }, 'fleet.sync');
      const syncGolden = `{"workspaceId":"iroh-golden","host":"peer",${transport},"root":"${ROOT}","mode":"apply","excludes":[],"planToken":null,"grantOwnership":false}`;
      assert.equal(sync.resources[0], syncGolden);
      assert.deepEqual(sync.save, [syncGolden]);

      const exec = await capture('fleet_exec', { host: 'peer', argv: ['true'] }, 'fleet.exec');
      const execGolden = `{"workspace":"iroh-golden","host":"peer","cwd":".","envKeys":[],"envDigest":"${ENV_DIGEST}","argv":["true"],"workspaceId":"iroh-golden",${transport},"root":"${ROOT}","target":"workspace"}`;
      assert.equal(exec.resources[0], execGolden);
      assert.deepEqual(exec.save, [execGolden]);

      const run = await capture('fleet_run', { host: 'peer', argv: ['true'] }, 'fleet.run');
      const runGolden = `{"workspace":"iroh-golden","host":"peer","cwd":".","envKeys":[],"envDigest":"${ENV_DIGEST}","argv":["true"],"workspaceId":"iroh-golden",${transport},"root":"${ROOT}","target":"workspace","sync":"auto","excludes":[]}`;
      assert.equal(run.resources[0], runGolden);
      assert.deepEqual(run.save, [runGolden]);

      const fetch = await capture('fleet_fetch', { host: 'peer', artifact: 'art.txt', dest: 'out' }, 'fleet.download');
      const fetchTarget = path.join(env.workspace, 'out', 'art.txt');
      assert.equal(fetch.resources[0], `peer@iroh:${NODE}:${ROOT}:art.txt->${fetchTarget}:replica:auto`);

      const upload = await capture(
        'fleet_upload',
        { host: 'peer', localPath: 'source.txt', remotePath: 'remote.txt' },
        'fleet.upload',
      );
      const scratchRoot = scratchIdentity(context.sessionID).root;
      assert.equal(
        upload.resources[0],
        `peer@iroh:${NODE}:${scratchRoot}:${path.join(env.workspace, 'source.txt')}->remote.txt`,
      );

      const download = await capture(
        'fleet_download',
        { host: 'peer', remotePath: 'remote.txt', localPath: 'out/downloaded.txt' },
        'fleet.download',
      );
      assert.equal(
        download.resources[0],
        `peer@iroh:${NODE}:${ROOT}:remote.txt->${path.join(env.workspace, 'out', 'downloaded.txt')}:replica:auto`,
      );

      const recover = await capture('fleet_recover', { host: 'peer', mode: 'recover' }, 'fleet.recover');
      const recoverGolden = `{"workspaceId":"iroh-golden","host":"peer",${transport},"root":"${ROOT}","mode":"recover"}`;
      assert.equal(recover.resources[0], recoverGolden);
      assert.deepEqual(recover.save, [recoverGolden]);

      const gc = await capture('fleet_gc', { host: 'peer' }, 'fleet.gc');
      const gcGolden = `{"workspaceId":"iroh-golden","host":"peer",${transport},"root":"${ROOT}","dryRun":true,"minAgeMs":null}`;
      assert.equal(gc.resources[0], gcGolden);
      assert.deepEqual(gc.save, [gcGolden]);

      for (const entry of permissions) {
        for (const resource of entry.resources ?? []) {
          assert.equal(/"ssh":/.test(resource), false, `descriptor leaked ssh: ${resource}`);
          assert.equal(/"port":/.test(resource), false, `descriptor leaked port: ${resource}`);
        }
      }
    } finally {
      await cleanup();
      if (previousConfig === undefined) delete process.env.FLEET_CONFIG_DIR;
      else process.env.FLEET_CONFIG_DIR = previousConfig;
      if (previousState === undefined) delete process.env.FLEET_STATE_DIR;
      else process.env.FLEET_STATE_DIR = previousState;
    }
  });
});

describe('iroh end-to-end through the stub helper', { skip: !AGENT_READY && `agent binary not built at ${AGENT}` }, () => {
  const ENV_KEYS = [
    'HOME',
    'FLEET_CONFIG_DIR',
    'FLEET_STATE_DIR',
    'FLEET_IROH_BIN',
    'FLEET_IROH_KEY',
    'FLEET_AGENT_BIN',
    'FLEET_AGENT_STATE_DIR',
    'FLEET_SSH_PATH',
    'FLEET_SSH_MARKER',
    'FLEET_IROH_STUB_ARGV',
    'FLEET_IROH_STUB_FAIL',
  ];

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

  function e2eWorkspace() {
    const root = temp('fleet-iroh-e2e-root-');
    const workspace = path.join(root, 'project');
    const configDir = path.join(root, 'config');
    const stateDir = path.join(root, 'state');
    const home = path.join(root, 'home');
    fs.mkdirSync(workspace, { recursive: true });
    fs.mkdirSync(configDir, { recursive: true });
    fs.mkdirSync(stateDir, { recursive: true });
    fs.mkdirSync(home, { recursive: true });
    writeJson(path.join(configDir, 'hosts.json'), {
      version: 1,
      hosts: {
        peer: {
          transport: { kind: 'iroh', nodeId: NODE },
          allow: ['workspace', 'scratch', 'transfer'],
        },
      },
    });
    const paths = configPaths(workspace, { configDir });
    writeJson(paths.projectFile, {
      version: 1,
      name: 'iroh-e2e',
      roots: {},
      excludes: [],
      env: {},
      shell: 'bash',
    });
    const sshFail = path.join(root, 'ssh-fail');
    fs.writeFileSync(sshFail, `#!/bin/sh\nprintf 'ssh was spawned\\n' >> "$FLEET_SSH_MARKER"\nexit 99\n`, { mode: 0o755 });
    return { root, workspace, configDir, stateDir, home, sshFail };
  }

  async function register(workspace) {
    const tools = [];
    const storage = new Map();
    const ctx = {
      location: { directory: workspace },
      tool: { transform: async (edit) => edit({ add: (tool) => tools.push(tool) }) },
      session: {
        get: async () => ({ location: { directory: workspace } }),
        synthetic: async () => ({}),
      },
      permission: { assert: async () => {} },
      storage: {
        get: async (key) => storage.get(key),
        set: async (key, value) => storage.set(key, value),
        remove: async (key) => storage.delete(key),
        scan: async ({ prefix }) => ({
          entries: [...storage]
            .filter(([key]) => key.startsWith(prefix))
            .map(([key, value]) => ({ key, value })),
        }),
      },
    };
    const cleanup = await plugin.setup(ctx);
    return { tools, cleanup };
  }

  const context = { sessionID: 'ses_iroh_e2e', agent: 'build', messageID: 'msg_iroh_e2e', id: 'call_iroh_e2e' };

  test('fleet_exec reaches a real agent and passes the frozen helper argv', async () => {
    const env = e2eWorkspace();
    const argvFile = path.join(env.root, 'argv.json');
    const marker = path.join(env.root, 'ssh-marker');
    const restore = withEnvironment({
      HOME: env.home,
      FLEET_CONFIG_DIR: env.configDir,
      FLEET_STATE_DIR: env.stateDir,
      FLEET_IROH_BIN: STUB,
      FLEET_IROH_KEY: path.join(env.root, 'iroh.key'),
      FLEET_AGENT_BIN: AGENT,
      FLEET_AGENT_STATE_DIR: path.join(env.root, 'agent-state'),
      FLEET_SSH_PATH: env.sshFail,
      FLEET_SSH_MARKER: marker,
      FLEET_IROH_STUB_ARGV: argvFile,
      FLEET_IROH_STUB_FAIL: undefined,
    });
    const { tools, cleanup } = await register(env.workspace);
    try {
      const exec = tools.find((entry) => entry.name === 'fleet_exec');
      const result = await exec.execute({ host: 'peer', target: 'scratch', argv: ['sh', '-c', 'printf hello'] }, context);
      assert.equal(result.output.exitCode, 0, result.output.stderr);
      assert.equal(result.output.stdout, 'hello');
      assert.equal(fs.existsSync(marker), false, 'the iroh path must not spawn SSH');

      const argv = readJson(argvFile);
      assert.deepEqual(argv, [
        'connect',
        '--node', NODE,
        '--key', path.join(env.root, 'iroh.key'),
        '--relay', 'n0',
        '--connect-timeout-ms', '10000',
      ]);
    } finally {
      await cleanup();
      restore();
    }
  });

  test('a denied helper exit surfaces the diagnostic and never falls back to SSH', async () => {
    const env = e2eWorkspace();
    const marker = path.join(env.root, 'ssh-marker');
    const restore = withEnvironment({
      HOME: env.home,
      FLEET_STATE_DIR: env.stateDir,
      FLEET_IROH_BIN: STUB,
      FLEET_IROH_KEY: path.join(env.root, 'iroh.key'),
      FLEET_AGENT_BIN: AGENT,
      FLEET_SSH_PATH: env.sshFail,
      FLEET_SSH_MARKER: marker,
      FLEET_IROH_STUB_FAIL: 'denied:5',
    });
    try {
      await assert.rejects(
        connectHost(
          { transport: { kind: 'iroh', nodeId: NODE }, root: '/tmp' },
          { helperPath: STUB, keyPath: path.join(env.root, 'iroh.key') },
        ),
        (error) => {
          assert.equal(error.code, 'INVALID_FRAME');
          assert.match(error.message, /denied/);
          return true;
        },
      );
      assert.equal(fs.existsSync(marker), false, 'a denied iroh connect must never spawn SSH');
    } finally {
      restore();
    }
  });

  test('a missing helper fails before any connection', async () => {
    const env = e2eWorkspace();
    const marker = path.join(env.root, 'ssh-marker');
    const restore = withEnvironment({
      HOME: env.home,
      FLEET_STATE_DIR: env.stateDir,
      FLEET_IROH_BIN: path.join(env.root, 'missing-fleet-iroh'),
      FLEET_SSH_PATH: env.sshFail,
      FLEET_SSH_MARKER: marker,
    });
    try {
      await assert.rejects(
        connectHost({ transport: { kind: 'iroh', nodeId: NODE }, root: '/tmp' }),
        /iroh transport unavailable: .* is not an executable file/,
      );
      assert.equal(fs.existsSync(marker), false);
    } finally {
      restore();
    }
  });
});

describe('supervisor protocol 3 and protocol-2 handover', () => {
  function harness(store, directory = '/tmp/project') {
    const notifications = [];
    const ctx = {
      location: { directory },
      session: { synthetic: async (input) => { notifications.push(input); return {}; } },
      storage: {
        get: async () => undefined,
        set: async () => {},
        scan: async () => ({ entries: [] }),
      },
    };
    return { ctx, notifications };
  }

  function config(transport = { kind: 'ssh', ssh: 'test@127.0.0.1', port: 22 }) {
    const host = { alias: 'node', transport, root: '/tmp', tags: [], maxReplicas: 4, replicaIdleHours: 168 };
    return {
      name: 'iroh-supervised',
      dir: '/tmp/project',
      file: '/tmp/project/fleet.json',
      hosts: { node: host },
      excludes: [],
      env: {},
      shell: 'bash',
    };
  }

  function startInput(configValue) {
    return {
      config: configValue,
      host: configValue.hosts.node,
      sessionID: 'ses_iroh_supervised',
      argv: ['true'],
      env: {},
      ...(configValue.hosts.node.transport.kind === 'ssh'
        ? { agentPath: 'fleet-agent' }
        : { helperPath: '/opt/fleet-iroh', keyPath: '/state/iroh.key' }),
    };
  }

  function discovery(store, overrides = {}) {
    store.writeSupervisor({
      protocol: SUPERVISOR_PROTOCOL,
      version: '0.15.0',
      instance: 'v3',
      pid: process.pid,
      startedAt: 1,
      bootTime: currentBootTime(),
      updatedAt: Date.now(),
      stateRoot: store.root,
      activeJobs: 0,
      ...overrides,
    });
  }

  test('only protocol 3 is admitted for new work; 1 and 2 stay visible', () => {
    for (const protocol of [1, 2]) {
      const live = {
        protocol,
        version: 'old',
        instance: `v${protocol}`,
        pid: process.pid,
        startedAt: 1,
        bootTime: currentBootTime(),
        updatedAt: Date.now(),
        stateRoot: '/state',
        activeJobs: 0,
      };
      assert.equal(supervisorAlive(live), true);
      assert.equal(supervisorHealthy(live), false);
      assert.equal(lockActive({
        protocol,
        version: 'old',
        instance: `l${protocol}`,
        pid: process.pid,
        startedAt: 1,
        bootTime: currentBootTime(),
      }), true);
    }
    const current = {
      protocol: SUPERVISOR_PROTOCOL,
      version: '0.15.0',
      instance: 'v3',
      pid: process.pid,
      startedAt: 1,
      bootTime: currentBootTime(),
      updatedAt: Date.now(),
      stateRoot: '/state',
      activeJobs: 0,
    };
    assert.equal(supervisorAlive(current), true);
    assert.equal(supervisorHealthy(current), true);
  });

  test('a live protocol-2 supervisor takes no v3 iroh work: drain, in-process, no request file', async () => {
    const store = new JobStore(temp('fleet-iroh-handover-'));
    store.ensure();
    discovery(store, { protocol: 2, instance: 'v2' });
    const { ctx } = harness(store);
    const supervised = new SupervisedJobRegistry(ctx, { store, pollMs: 20, startupWaitMs: 0 });
    const marker = path.join(temp('fleet-iroh-handover-marker-'), 'ssh-marker');
    const sshFail = path.join(temp('fleet-iroh-handover-ssh-'), 'ssh-fail');
    fs.writeFileSync(sshFail, `#!/bin/sh\nprintf 'spawned\\n' >> "${marker}"\nexit 99\n`, { mode: 0o755 });
    const previousSsh = process.env.FLEET_SSH_PATH;
    process.env.FLEET_SSH_PATH = sshFail;
    try {
      const input = startInput(config({ kind: 'iroh', nodeId: NODE }));
      assert.equal(await supervised.start(input), null);
      assert.equal(store.readDrain()?.instance, 'v2');
      assert.deepEqual(store.listRequestIds(), []);

      const calls = [];
      const background = new BackgroundJobs(ctx, 'fleet-agent', {
        supervised,
        inProcess: {
          start: async () => {
            calls.push('inProcess');
            return { jobId: `job-${'d'.repeat(24)}`, state: 'running' };
          },
        },
        connect: async () => {
          throw new Error('the handover must not open a connection');
        },
      });
      const started = await background.start(input);
      assert.equal(started.jobId, `job-${'d'.repeat(24)}`);
      assert.deepEqual(calls, ['inProcess']);
      assert.equal(fs.existsSync(marker), false);
      assert.deepEqual(store.listRequestIds(), []);
    } finally {
      if (previousSsh === undefined) delete process.env.FLEET_SSH_PATH;
      else process.env.FLEET_SSH_PATH = previousSsh;
      supervised.cleanup();
    }
  });

  test('a protocol-2 SSH job is not grace-interrupted during the v3 handover', async () => {
    const store = new JobStore(temp('fleet-iroh-v2-job-'));
    store.ensure();
    discovery(store, { protocol: 2, instance: 'v2' });
    const jobId = 'job-eeeeeeeeeeeeeeeeeeeeeeee';
    store.writeJob(record({ jobId, state: 'running', supervisor: { pid: process.pid, instance: 'v2', startedAt: 1, version: '0.14.0' } }));
    const { ctx, notifications } = harness(store, '/tmp/iroh');
    const registry = new SupervisedJobRegistry(ctx, { store, pollMs: 10, graceMs: 20 });
    await registry.recover();
    await new Promise((resolve) => setTimeout(resolve, 120));
    assert.equal(store.readJob(jobId).state, 'running');
    assert.equal(notifications.length, 0);
    assert.equal(store.readDrain()?.instance, 'v2');
    registry.cleanup();
  });

  test('a live protocol-2 lock without discovery prevents a second supervisor', () => {
    const store = new JobStore(temp('fleet-iroh-v2-lock-'));
    store.ensure();
    const v2Lock = {
      protocol: 2,
      version: '0.14.0',
      instance: 'v2-lock',
      pid: process.pid,
      startedAt: 1,
      bootTime: currentBootTime(),
    };
    assert.equal(store.createLock(v2Lock), true);
    assert.equal(store.readSupervisor(), null);
    assert.equal(lockActive(store.readLock()), true);
    assert.equal(acquireLock(store, {
      protocol: SUPERVISOR_PROTOCOL,
      version: '0.15.0',
      instance: 'v3-lock',
      pid: process.pid,
      startedAt: 2,
      bootTime: currentBootTime(),
    }, Date.now()), false);
    assert.equal(store.readLock().protocol, 2);
  });

  test('a stale protocol-3 lock is invisible to 0.14 and cleared by 0.15', () => {
    const store = new JobStore(temp('fleet-iroh-rollback-'));
    store.ensure();
    const stale = {
      protocol: SUPERVISOR_PROTOCOL,
      version: '0.15.0',
      instance: 'stale',
      pid: 2_147_483_647,
      startedAt: 1,
      bootTime: currentBootTime(),
    };
    assert.equal(store.createLock(stale), true);
    // 0.15 reads the lock (known set {1,2,3}) and sees that it is dead.
    assert.deepEqual(store.readLock(), stale);
    assert.equal(oldIsSupervisorLock(stale), false);
    assert.equal(lockActive(stale), false);
    // 0.14's readLock() returned null, so its acquire path could never clear the file.
    assert.equal(
      acquireLock(store, {
        protocol: SUPERVISOR_PROTOCOL,
        version: '0.15.0',
        instance: 'replacement',
        pid: process.pid,
        startedAt: 2,
        bootTime: currentBootTime(),
      }, Date.now()),
      true,
    );
    assert.equal(store.readLock().instance, 'replacement');
  });
});
