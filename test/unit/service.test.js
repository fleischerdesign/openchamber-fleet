import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { initProjectConfig, saveDefaults } from '../../dist/config.js';

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-service-'));
after(() => fs.rmSync(tmp, { recursive: true, force: true }));

async function freePort() {
  const server = net.createServer();
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const address = server.address();
  const port = typeof address === 'object' && address ? address.port : 0;
  await new Promise((resolve) => server.close(resolve));
  return port;
}

async function startService() {
  const port = await freePort();
  const token = 'service-test-token';
  const configDir = fs.mkdtempSync(path.join(tmp, 'config-'));
  const dataDir = fs.mkdtempSync(path.join(tmp, 'data-'));
  const stateDir = fs.mkdtempSync(path.join(tmp, 'state-'));
  const temp = fs.mkdtempSync(path.join(tmp, 'tmp-'));
  const child = spawn(process.execPath, [path.resolve('extensions/openchamber/service/main.js')], {
    env: {
      ...process.env,
      OPENCHAMBER_SERVICE_PORT: String(port),
      OPENCHAMBER_SERVICE_TOKEN: token,
      OPENCHAMBER_SERVICE_DATA_DIR: dataDir,
      FLEET_CONFIG_DIR: configDir,
      FLEET_STATE_DIR: stateDir,
      FLEET_SUPERVISOR: 'off',
      TMPDIR: temp,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let stderr = '';
  child.stderr.on('data', (chunk) => { stderr += String(chunk); });

  const base = `http://127.0.0.1:${port}`;
  for (let attempt = 0; attempt < 100; attempt += 1) {
    try {
      const response = await fetch(`${base}/health`, { headers: { authorization: `Bearer ${token}` } });
      if (response.ok) return { child, base, token, configDir, stderr: () => stderr };
    } catch {
      // The listener is not up yet.
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  child.kill();
  throw new Error(`Fleet service did not start: ${stderr}`);
}

async function request(service, method, route, body) {
  const response = await fetch(`${service.base}${route}`, {
    method,
    headers: {
      authorization: `Bearer ${service.token}`,
      ...(body === undefined ? {} : { 'content-type': 'application/json' }),
    },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
  return { status: response.status, body: await response.json() };
}

describe('Fleet service configuration route', () => {
  test('status view distinguishes a chat location from an unconfigured project', async () => {
    const service = await startService();
    const chat = path.join(tmp, '.config', 'openchamber', 'chats', 'session-1');
    const project = path.join(tmp, 'unconfigured-project');
    fs.mkdirSync(chat, { recursive: true });
    fs.mkdirSync(project, { recursive: true });
    try {
      const chatView = await request(service, 'GET', `/status-view?directory=${encodeURIComponent(chat)}`);
      assert.equal(chatView.status, 200);
      assert.equal(chatView.body.rows[0].tone, 'muted');
      assert.match(chatView.body.rows[0].text, /No project selected/);
      assert.match(chatView.body.rows[0].text, /fleet init/);

      const projectView = await request(service, 'GET', `/status-view?directory=${encodeURIComponent(project)}`);
      assert.equal(projectView.status, 200);
      assert.equal(projectView.body.rows[0].tone, 'warning');
      assert.match(projectView.body.rows[0].text, /Fleet is not configured/);
      assert.match(projectView.body.rows[0].text, /legacy fleet\.json is not required/);
    } finally {
      service.child.kill();
    }
  });

  test('status view uses the default workspace in a chat location', async () => {
    const service = await startService();
    const project = fs.mkdtempSync(path.join(tmp, 'default-project-'));
    const chat = path.join(tmp, '.config', 'openchamber', 'chats', 'session-default');
    fs.mkdirSync(chat, { recursive: true });
    initProjectConfig(project, { alias: 'mob', ssh: 'test@127.0.0.1', port: 1, name: 'defaulted', configDir: service.configDir });
    saveDefaults(project, { configDir: service.configDir });
    try {
      const view = await request(service, 'GET', `/status-view?directory=${encodeURIComponent(chat)}`);
      assert.equal(view.status, 200);
      assert.equal(view.body.rows[0].id, 'default');
      assert.match(view.body.rows[0].text, /Default workspace: defaulted/);
      assert.ok(view.body.rows.some((row) => row.id === 'mob'));
    } finally {
      service.child.kill();
    }
  });

  test('panel routes edit the default project for a chat location', async () => {
    const service = await startService();
    const project = fs.mkdtempSync(path.join(tmp, 'default-panel-project-'));
    const chat = path.join(tmp, '.config', 'openchamber', 'chats', 'session-panel-default');
    fs.mkdirSync(chat, { recursive: true });
    initProjectConfig(project, {
      alias: 'mob',
      ssh: 'test@127.0.0.1',
      port: 1,
      name: 'defaulted',
      configDir: service.configDir,
    });
    saveDefaults(project, { configDir: service.configDir });
    try {
      const initial = await request(service, 'GET', `/config?directory=${encodeURIComponent(chat)}`);
      assert.equal(initial.status, 200);
      assert.equal(initial.body.result.project.name, 'defaulted');
      assert.equal(initial.body.result.project.hosts, undefined);

      const saved = await request(service, 'POST', '/config', {
        directory: chat,
        hosts: initial.body.result.hosts,
        project: { ...initial.body.result.project, excludes: ['target/'] },
        revision: initial.body.result.revision,
      });
      assert.equal(saved.status, 200);
      assert.equal(saved.body.result.project.name, 'defaulted');
      assert.deepEqual(saved.body.result.project.excludes, ['target/']);

      // The chat directory is not a project: status must reach the default
      // project's host and fail on the connection, never with config-missing.
      const status = await request(service, 'POST', '/status', { directory: chat, host: 'mob' });
      assert.equal(status.status, 400);
      assert.notEqual(status.body.error.code, 'CONFIG_MISSING');
      assert.doesNotMatch(status.body.error.message, /no Fleet (host registry|project configuration)/);
    } finally {
      service.child.kill();
    }
  });

  test('reads and writes the default workspace', async () => {
    const service = await startService();
    const project = fs.mkdtempSync(path.join(tmp, 'default-route-project-'));
    try {
      const empty = await request(service, 'GET', '/default');
      assert.equal(empty.status, 200);
      assert.equal(empty.body.result.directory, undefined);

      const missing = await request(service, 'POST', '/default', {});
      assert.equal(missing.status, 400);
      assert.equal(missing.body.error.code, 'INVALID_REQUEST');

      const chat = path.join(tmp, '.config', 'openchamber', 'chats', 'default-route-chat');
      fs.mkdirSync(chat, { recursive: true });
      const internal = await request(service, 'POST', '/default', { directory: chat });
      assert.equal(internal.status, 400);

      const saved = await request(service, 'POST', '/default', { directory: project });
      assert.equal(saved.status, 200);
      assert.equal(saved.body.result.directory, fs.realpathSync(project));

      const current = await request(service, 'GET', '/default');
      assert.equal(current.body.result.directory, fs.realpathSync(project));

      const cleared = await request(service, 'POST', '/default', { directory: null });
      assert.equal(cleared.status, 200);
      assert.equal(cleared.body.result.directory, undefined);
    } finally {
      service.child.kill();
    }
  });

  test('reads and saves the split documents outside the project', async () => {
    const service = await startService();
    const workspace = fs.mkdtempSync(path.join(tmp, 'workspace-'));
    fs.writeFileSync(path.join(service.configDir, 'hosts.json'), JSON.stringify({
      version: 1,
      hosts: { mob: { ssh: 'u@h' } },
    }));
    try {
      const initial = await request(service, 'GET', `/config?directory=${encodeURIComponent(workspace)}`);
      assert.equal(initial.status, 200);
      assert.equal(initial.body.ok, true);
      assert.equal(initial.body.result.configMissing, true);
      assert.deepEqual(Object.keys(initial.body.result.hosts.hosts), ['mob']);

      const saved = await request(service, 'POST', '/config', {
        directory: workspace,
        hosts: initial.body.result.hosts,
        project: { ...initial.body.result.project, name: 'service-test', hosts: ['mob'], excludes: ['target/'] },
        revision: initial.body.result.revision,
      });
      assert.equal(saved.status, 200);
      assert.equal(saved.body.ok, true);
      assert.equal(saved.body.result.project.name, 'service-test');
      assert.equal(fs.existsSync(path.join(service.configDir, 'hosts.json')), true);
      assert.equal(fs.existsSync(path.join(workspace, 'fleet.json')), false);

      const edited = await request(service, 'GET', `/config?directory=${encodeURIComponent(workspace)}`);
      assert.equal(edited.status, 200);
      assert.equal(edited.body.result.project.name, 'service-test');
      assert.equal(edited.body.result.configMissing, false);
      assert.deepEqual(Object.keys(edited.body.result.hosts.hosts), ['mob']);

      const invalid = await request(service, 'POST', '/config', {
        directory: workspace,
        hosts: saved.body.result.hosts,
        project: { ...saved.body.result.project, excludes: ['../secret'] },
        revision: saved.body.result.revision,
      });
      assert.equal(invalid.status, 400);
      assert.equal(invalid.body.error.code, 'config-invalid');

      const stale = await request(service, 'POST', '/config', {
        directory: workspace,
        hosts: saved.body.result.hosts,
        project: saved.body.result.project,
        revision: 'stale',
      });
      assert.equal(stale.status, 400);
      assert.match(stale.body.error.message, /changed since it was loaded/);
    } finally {
      service.child.kill();
    }
  });
});
