import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { loadConfig, loadConfigDocuments, saveConfigDocuments } from '../../dist/config.js';
import { isStartRequest, jobHostOf, transportOfJobHost } from '../../dist/jobs/protocol.js';
import { JobStore } from '../../dist/jobs/store.js';
import plugin from '../../dist/plugin/index.js';
import { SupervisorCore } from '../../dist/supervisor/core.js';
import { syncPlanToken } from '../../dist/protocol/operations.js';
import { endpointFields, endpointIdentity, sshArgs } from '../../dist/protocol/transport.js';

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
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`, { mode: 0o600 });
}

const HOST = { ssh: 'philipp@10.0.0.5', port: 2222, root: '/w' };
const CONFIG_DIR = temp('fleet-transport-config-');
process.env.FLEET_CONFIG_DIR = CONFIG_DIR;
process.env.FLEET_STATE_DIR = temp('fleet-transport-state-');
// The scratch tools read the host registry directly, and a legacy workspace consults it for policy.
writeJson(path.join(CONFIG_DIR, 'hosts.json'), {
  version: 1,
  hosts: { box: { ssh: HOST.ssh, port: HOST.port } },
});

function legacyWorkspace() {
  const workspace = temp('fleet-transport-workspace-');
  writeJson(path.join(workspace, 'fleet.json'), {
    name: 'golden',
    hosts: { box: { ssh: HOST.ssh, port: HOST.port, root: HOST.root } },
    excludes: [],
  });
  return workspace;
}

const executableContext = {
  sessionID: 'ses_transport_seam',
  agent: 'build',
  messageID: 'msg_transport_seam',
  id: 'call_transport_seam',
};

async function register(workspace, throwOn) {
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
        if (throwOn.has(input.action)) throw new Error(`permission sentinel: ${input.action}`);
      },
    },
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
  return { tools, permissions, cleanup };
}

function tool(tools, name) {
  const found = tools.find((entry) => entry.name === name);
  assert.ok(found, `missing tool ${name}`);
  return found;
}

const ENDPOINT_ACTIONS = new Set([
  'fleet.sync',
  'fleet.exec',
  'fleet.run',
  'fleet.download',
  'fleet.upload',
  'fleet.recover',
  'fleet.gc',
]);

describe('endpoint-bound permission descriptors', () => {
  // sha256(JSON.stringify([])); the descriptor hashes the merged environment.
  const ENV_DIGEST = '4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945';

  test('all eight endpoint descriptors are byte-stable, key order included', async () => {
    const workspace = legacyWorkspace();
    const out = path.join(workspace, 'out');
    fs.mkdirSync(out);
    fs.writeFileSync(path.join(workspace, 'source.txt'), 'source\n');

    const { tools, permissions, cleanup } = await register(workspace, ENDPOINT_ACTIONS);
    try {
      const capture = async (name, input, action) => {
        const before = permissions.length;
        await assert.rejects(tool(tools, name).execute(input, executableContext), /permission sentinel/);
        const entry = permissions.slice(before).find((candidate) => candidate.action === action);
        assert.ok(entry, `${name} did not request ${action}`);
        return entry;
      };

      const sync = await capture('fleet_sync', { host: 'box', mode: 'apply' }, 'fleet.sync');
      const syncGolden = '{"workspaceId":"golden","host":"box","ssh":"philipp@10.0.0.5","port":2222,"root":"/w","mode":"apply","excludes":[],"planToken":null,"grantOwnership":false}';
      assert.equal(sync.resources[0], syncGolden);
      assert.deepEqual(sync.save, [syncGolden]);

      const exec = await capture('fleet_exec', { host: 'box', argv: ['true'] }, 'fleet.exec');
      const execGolden = `{"workspace":"golden","host":"box","cwd":".","envKeys":[],"envDigest":"${ENV_DIGEST}","argv":["true"],"workspaceId":"golden","ssh":"philipp@10.0.0.5","port":2222,"root":"/w","target":"workspace"}`;
      assert.equal(exec.resources[0], execGolden);
      assert.deepEqual(exec.save, [execGolden]);

      const run = await capture('fleet_run', { host: 'box', argv: ['true'] }, 'fleet.run');
      const runGolden = `{"workspace":"golden","host":"box","cwd":".","envKeys":[],"envDigest":"${ENV_DIGEST}","argv":["true"],"workspaceId":"golden","ssh":"philipp@10.0.0.5","port":2222,"root":"/w","target":"workspace","sync":"auto","excludes":[]}`;
      assert.equal(run.resources[0], runGolden);
      assert.deepEqual(run.save, [runGolden]);

      const fetch = await capture('fleet_fetch', { host: 'box', artifact: 'art.txt', dest: 'out' }, 'fleet.download');
      const fetchTarget = path.join(workspace, 'out', 'art.txt');
      assert.equal(
        fetch.resources[0],
        `box@philipp@10.0.0.5:2222:/w:art.txt->${fetchTarget}:replica:auto`,
      );

      const upload = await capture(
        'fleet_upload',
        { host: 'box', localPath: 'source.txt', remotePath: 'remote.txt' },
        'fleet.upload',
      );
      assert.equal(
        upload.resources[0],
        `box@philipp@10.0.0.5:2222:~/.cache/openchamber-fleet/scratch/7c3459631c0141eb:${path.join(workspace, 'source.txt')}->remote.txt`,
      );

      const download = await capture(
        'fleet_download',
        { host: 'box', remotePath: 'remote.txt', localPath: 'out/downloaded.txt' },
        'fleet.download',
      );
      assert.equal(
        download.resources[0],
        `box@philipp@10.0.0.5:2222:/w:remote.txt->${path.join(workspace, 'out', 'downloaded.txt')}:replica:auto`,
      );

      const recover = await capture('fleet_recover', { host: 'box', mode: 'recover' }, 'fleet.recover');
      const recoverGolden = '{"workspaceId":"golden","host":"box","ssh":"philipp@10.0.0.5","port":2222,"root":"/w","mode":"recover"}';
      assert.equal(recover.resources[0], recoverGolden);
      assert.deepEqual(recover.save, [recoverGolden]);

      const gc = await capture('fleet_gc', { host: 'box' }, 'fleet.gc');
      const gcGolden = '{"workspaceId":"golden","host":"box","ssh":"philipp@10.0.0.5","port":2222,"root":"/w","dryRun":true,"minAgeMs":null}';
      assert.equal(gc.resources[0], gcGolden);
      assert.deepEqual(gc.save, [gcGolden]);
    } finally {
      await cleanup();
    }
  });
});

describe('host endpoint identity and plan tokens', () => {
  test('the endpoint identity is ssh:port, not the alias', () => {
    const workspace = legacyWorkspace();
    const host = loadConfig(workspace, { configDir: CONFIG_DIR }).hosts.box;
    assert.equal(host.transport.kind, 'ssh');
    assert.equal(endpointIdentity(host.transport), 'philipp@10.0.0.5:2222');
    const fields = endpointFields(host.transport);
    assert.deepEqual(Object.keys(fields), ['ssh', 'port']);
    assert.deepEqual(fields, { ssh: 'philipp@10.0.0.5', port: 2222 });
  });

  test('a plan token is bound to the endpoint identity and desired state', () => {
    const input = {
      workspaceId: 'golden',
      hostIdentity: 'philipp@10.0.0.5:2222',
      root: '/w',
      excludes: ['target/', 'dist/'],
      desiredManifestDigest: `sha256:${'a'.repeat(64)}`,
      matcherDigest: `sha256:${'b'.repeat(64)}`,
      foreignDigest: `sha256:${'c'.repeat(64)}`,
    };
    assert.equal(
      syncPlanToken(input),
      'fleet-plan-v2:d14df33b483f511175ad0f9aaf0651c508670e76f44cdd212db079bd47807cad',
    );
  });
});

describe('configuration documents keep the on-disk grammar', () => {
  test('hosts.json parses and saves byte-identically with the full field set', () => {
    const workspace = temp('fleet-transport-hosts-roundtrip-');
    const configDir = temp('fleet-transport-hosts-config-');
    const hostsFile = path.join(configDir, 'hosts.json');
    const fixture = `${JSON.stringify({
      version: 1,
      hosts: {
        box: {
          ssh: 'philipp@10.0.0.5',
          port: 2222,
          tags: ['linux', 'gpu'],
          allow: ['workspace', 'scratch'],
          maxReplicas: 3,
          replicaIdleHours: 24,
        },
        plain: { ssh: 'u@h' },
      },
    }, null, 2)}\n`;
    writeJson(hostsFile, JSON.parse(fixture));
    const before = fs.readFileSync(hostsFile, 'utf8');
    assert.equal(before, fixture);

    const documents = loadConfigDocuments(workspace, { configDir });
    saveConfigDocuments(workspace, documents.hosts, documents.project, {
      configDir,
      expectedRevision: documents.revision,
    });
    assert.equal(fs.readFileSync(hostsFile, 'utf8'), fixture);
  });

  test('a legacy fleet.json round-trips into a stable split registry without rewriting the legacy file', () => {
    const workspace = temp('fleet-transport-legacy-roundtrip-');
    const configDir = temp('fleet-transport-legacy-config-');
    const legacyFile = path.join(workspace, 'fleet.json');
    const fixture = `${JSON.stringify({
      name: 'legacy-golden',
      hosts: {
        box: {
          ssh: 'philipp@10.0.0.5',
          port: 2222,
          root: '/w',
          tags: ['linux'],
          maxReplicas: 2,
          replicaIdleHours: 48,
        },
      },
      excludes: ['target/'],
      env: { TOKEN: 'x' },
      shell: 'zsh',
    }, null, 2)}\n`;
    writeJson(legacyFile, JSON.parse(fixture));
    const legacyBefore = fs.readFileSync(legacyFile, 'utf8');
    assert.equal(legacyBefore, fixture);

    const first = loadConfigDocuments(workspace, { configDir });
    assert.equal(first.legacy, true);
    saveConfigDocuments(workspace, first.hosts, first.project, {
      configDir,
      expectedRevision: first.revision,
    });
    assert.equal(fs.readFileSync(legacyFile, 'utf8'), legacyBefore);
    const hostsFile = path.join(configDir, 'hosts.json');
    const generated = fs.readFileSync(hostsFile, 'utf8');
    assert.equal(generated, `${JSON.stringify({
      version: 1,
      hosts: {
        box: {
          ssh: 'philipp@10.0.0.5',
          port: 2222,
          tags: ['linux'],
          maxReplicas: 2,
          replicaIdleHours: 48,
        },
      },
    }, null, 2)}\n`);

    const second = loadConfigDocuments(workspace, { configDir });
    saveConfigDocuments(workspace, second.hosts, second.project, {
      configDir,
      expectedRevision: second.revision,
    });
    assert.equal(fs.readFileSync(hostsFile, 'utf8'), generated);
    const resolved = loadConfig(workspace, { configDir });
    assert.equal(resolved.hosts.box.transport.ssh, 'philipp@10.0.0.5');
    assert.equal(resolved.hosts.box.transport.port, 2222);
    // The saved project is checkout-scoped, so the configured base root gains the checkout identity.
    assert.ok(resolved.hosts.box.root.startsWith('/w/'));
  });
});

describe('detached job records keep the JobHost shape', () => {
  test('a spooled 0.14.0 StartRequest serializes ssh and port unchanged', () => {
    const store = new JobStore(temp('fleet-transport-job-store-'));
    store.ensure();
    const request = {
      version: 1,
      jobId: `job-${'a'.repeat(24)}`,
      sessionID: 'ses_golden',
      workspace: 'golden',
      directory: '/tmp/golden',
      host: { alias: 'box', ssh: 'philipp@10.0.0.5', port: 2222, root: '/w' },
      argv: ['true'],
      env: {},
      agentPath: 'fleet-agent',
      requestedAt: 1_700_000_000_000,
    };
    store.createRequest(request);
    const file = path.join(store.root, 'requests', `${request.jobId}.json`);
    const raw = fs.readFileSync(file, 'utf8');
    assert.match(
      raw,
      /"host": \{\n    "alias": "box",\n    "ssh": "philipp@10\.0\.0\.5",\n    "port": 2222,\n    "root": "\/w"\n  \}/,
    );
    const parsed = JSON.parse(raw);
    assert.equal(JSON.stringify(parsed.host), '{"alias":"box","ssh":"philipp@10.0.0.5","port":2222,"root":"/w"}');
    assert.equal(isStartRequest(parsed), true);
    assert.equal(
      JSON.stringify(jobHostOf({
        alias: 'box',
        transport: { kind: 'ssh', ssh: 'philipp@10.0.0.5', port: 2222 },
        root: '/w',
      })),
      JSON.stringify(parsed.host),
    );
    assert.deepEqual(
      transportOfJobHost(parsed.host),
      { kind: 'ssh', ssh: 'philipp@10.0.0.5', port: 2222 },
    );
  });
});

describe('admission is keyed by endpoint, not alias', () => {
  test('two aliases on the same ssh:port share one replica-capacity slot', async () => {
    const store = new JobStore(temp('fleet-transport-admission-'));
    store.ensure();
    const calls = { connect: 0, start: 0 };
    const pendings = [];
    const client = {
      request: async (method) => {
        if (method === 'store.unpin') return { released: true };
        throw new Error(`unexpected ${method}`);
      },
      close: () => {},
    };
    const executor = {
      connect: async () => { calls.connect += 1; return client; },
      start: async () => {
        calls.start += 1;
        let resolve;
        const promise = new Promise((done) => { resolve = done; });
        pendings.push({ promise, resolve });
        return {
          jobId: `remote-${calls.start}`,
          result: promise,
          cancel: async () => {},
          close: () => {},
        };
      },
    };
    const core = new SupervisorCore({ store, instance: 'inst', startedAt: 1, version: 'test', executor });
    const base = {
      version: 1,
      sessionID: 'ses_admission',
      workspace: 'shared',
      directory: '/tmp',
      argv: ['true'],
      env: {},
      agentPath: 'fleet-agent',
      requestedAt: 100,
      maxReplicas: 1,
    };
    const first = `job-${'1'.repeat(24)}`;
    const second = `job-${'2'.repeat(24)}`;
    store.createRequest({
      ...base,
      jobId: first,
      host: { alias: 'one', ssh: 'philipp@10.0.0.5', port: 2222, root: '/w' },
    });
    store.createRequest({
      ...base,
      jobId: second,
      host: { alias: 'two', ssh: 'philipp@10.0.0.5', port: 2222, root: '/w' },
    });
    try {
      await core.tick();
      await new Promise((resolve) => setTimeout(resolve, 20));
      assert.equal(calls.connect, 1, 'the second alias must not get a second slot');
      assert.equal(calls.start, 1);
      assert.equal(store.readJob(second).state, 'queued');
      assert.equal(store.readJob(second).waiting.reason, 'replica-capacity');
    } finally {
      for (const pending of pendings) {
        pending.resolve({
          jobId: 'remote-done',
          state: 'succeeded',
          exitCode: 0,
          signal: null,
          stdout: Buffer.alloc(0),
          stderr: Buffer.alloc(0),
        });
      }
      await core.shutdown(0);
    }
  });
});

describe('ssh argv', () => {
  test('is byte-identical for a fixed target', () => {
    assert.deepEqual(
      sshArgs({ ssh: 'philipp@10.0.0.5', port: 2222 }, '/opt/fleet/bin/fleet-agent'),
      [
        '-T',
        '-o', 'BatchMode=yes',
        '-o', 'StrictHostKeyChecking=yes',
        '-o', 'ConnectTimeout=10',
        '-o', 'ServerAliveInterval=15',
        '-o', 'ServerAliveCountMax=4',
        '-p', '2222',
        'philipp@10.0.0.5',
        '/opt/fleet/bin/fleet-agent',
        'stdio',
      ],
    );
  });
});

describe('transport seam architecture', () => {
  // Endpoint fields belong to the transport, the config resolver and the durable job record.
  const allowed = new Set([
    'src/protocol/transport.ts',
    'src/config.ts',
    'src/jobs/protocol.ts',
  ]);

  function sourceFiles(directory) {
    const files = [];
    for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
      const file = path.join(directory, entry.name);
      if (entry.isDirectory()) files.push(...sourceFiles(file));
      else if (file.endsWith('.ts')) files.push(file);
    }
    return files;
  }

  test('no direct host.ssh or host.port reads outside the endpoint owners', () => {
    const offenders = [];
    for (const file of [...sourceFiles('src'), ...sourceFiles('extensions/openchamber/src')]) {
      const relative = file.split(path.sep).join('/');
      if (allowed.has(relative)) continue;
      const matches = [...fs.readFileSync(file, 'utf8').matchAll(/\bhost\.(?:ssh|port)\b/g)];
      if (matches.length > 0) offenders.push(`${relative} (${matches.length})`);
    }
    assert.deepEqual(offenders, []);
  });
});
