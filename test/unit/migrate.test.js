import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { configPaths, loadConfig } from '../../dist/config.js';
import {
  LEGACY_WORKSPACE_FILE,
  WORKSPACE_FILE,
  compatEnv,
  migrateControllerState,
  resetMigrationWarningsForTest,
} from '../../dist/migrate.js';

const base = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-migrate-'));
after(() => fs.rmSync(base, { recursive: true, force: true }));

function temp(name) {
  const dir = fs.mkdtempSync(path.join(base, `${name}-`));
  return dir;
}

function envFor(home, xdg) {
  return { HOME: home, XDG_CONFIG_HOME: xdg };
}

describe('controller state migration', () => {
  test('moves the old config and state directories', () => {
    const home = temp('home');
    const xdg = temp('xdg');
    const oldConfig = path.join(xdg, 'openchamber-fleet');
    const oldState = path.join(home, '.local', 'state', 'openchamber-fleet');
    fs.mkdirSync(path.join(oldConfig, 'workspaces'), { recursive: true });
    fs.writeFileSync(
      path.join(oldConfig, 'workspaces', 'project.json'),
      JSON.stringify({ version: 1, name: 'proj', roots: {}, excludes: [], env: {}, shell: 'bash' }),
    );
    fs.mkdirSync(path.join(oldState, 'jobs'), { recursive: true });
    fs.writeFileSync(path.join(oldConfig, 'hosts.json'), '{"version":1,"hosts":{}}');
    fs.writeFileSync(path.join(oldState, 'iroh.key'), 'key-bytes');
    fs.writeFileSync(path.join(oldState, 'jobs', 'j.json'), '{}');

    migrateControllerState(envFor(home, xdg));

    assert.equal(fs.existsSync(oldConfig), false);
    assert.equal(fs.existsSync(oldState), false);
    assert.equal(fs.readFileSync(path.join(xdg, 'openchamber-tug', 'hosts.json'), 'utf8'), '{"version":1,"hosts":{}}');
    assert.equal(fs.readFileSync(path.join(home, '.local', 'state', 'openchamber-tug', 'iroh.key'), 'utf8'), 'key-bytes');
    assert.equal(fs.existsSync(path.join(home, '.local', 'state', 'openchamber-tug', 'jobs', 'j.json')), true);
  });

  test('is idempotent', () => {
    const home = temp('home');
    const xdg = temp('xdg');
    fs.mkdirSync(path.join(xdg, 'openchamber-fleet'), { recursive: true });
    fs.mkdirSync(path.join(home, '.local', 'state', 'openchamber-fleet'), { recursive: true });
    migrateControllerState(envFor(home, xdg));
    migrateControllerState(envFor(home, xdg));
    assert.equal(fs.existsSync(path.join(xdg, 'openchamber-tug')), true);
    assert.equal(fs.existsSync(path.join(home, '.local', 'state', 'openchamber-tug')), true);
  });

  test('refuses when both directories exist and names both paths', () => {
    const home = temp('home');
    const xdg = temp('xdg');
    const oldState = path.join(home, '.local', 'state', 'openchamber-fleet');
    const newState = path.join(home, '.local', 'state', 'openchamber-tug');
    fs.mkdirSync(oldState, { recursive: true });
    fs.mkdirSync(newState, { recursive: true });

    assert.throws(
      () => migrateControllerState(envFor(home, xdg)),
      (error) => {
        assert.equal(error.code, 'migration-conflict');
        assert.match(error.message, /MIGRATION_CONFLICT/);
        assert.ok(error.message.includes(oldState));
        assert.ok(error.message.includes(newState));
        return true;
      },
    );
    assert.equal(fs.existsSync(oldState), true);
    assert.equal(fs.existsSync(newState), true);
  });

  test('an explicit TUG_STATE_DIR skips the default move', () => {
    const home = temp('home');
    const xdg = temp('xdg');
    const oldState = path.join(home, '.local', 'state', 'openchamber-fleet');
    fs.mkdirSync(oldState, { recursive: true });
    const env = envFor(home, xdg);
    env.TUG_STATE_DIR = path.join(temp('custom'));
    migrateControllerState(env);
    assert.equal(fs.existsSync(oldState), true);
  });
});

describe('environment compatibility', () => {
  test('the new name wins over the old name', () => {
    const env = { TUG_STATE_DIR: '/new', FLEET_STATE_DIR: '/old' };
    assert.equal(compatEnv('TUG_STATE_DIR', 'FLEET_STATE_DIR', env), '/new');
  });

  test('the old name is a warning fallback, once per process', () => {
    resetMigrationWarningsForTest();
    const warnings = [];
    const original = console.warn;
    console.warn = (message) => warnings.push(String(message));
    try {
      assert.equal(compatEnv('TUG_STATE_DIR', 'FLEET_STATE_DIR', { FLEET_STATE_DIR: '/old' }), '/old');
      assert.equal(compatEnv('TUG_STATE_DIR', 'FLEET_STATE_DIR', { FLEET_STATE_DIR: '/old' }), '/old');
    } finally {
      console.warn = original;
    }
    assert.equal(warnings.length, 1);
    assert.match(warnings[0], /FLEET_STATE_DIR is deprecated/);
    assert.match(warnings[0], /TUG_STATE_DIR/);
  });
});

describe('legacy workspace file', () => {
  test('fleet.json is still read; tug.json is the new name', () => {
    const root = temp('project');
    fs.writeFileSync(path.join(root, LEGACY_WORKSPACE_FILE), JSON.stringify({
      name: 'legacy-project',
      hosts: { mob: { ssh: 'u@h' } },
      excludes: [],
      env: {},
      shell: 'bash',
    }));
    const previous = process.env.XDG_CONFIG_HOME;
    process.env.XDG_CONFIG_HOME = temp('xdg-load');
    try {
      const loaded = loadConfig(root);
      assert.equal(loaded.source, 'legacy');
      assert.equal(loaded.name, 'legacy-project');
      assert.equal(loaded.file, path.join(root, LEGACY_WORKSPACE_FILE));
    } finally {
      if (previous === undefined) delete process.env.XDG_CONFIG_HOME;
      else process.env.XDG_CONFIG_HOME = previous;
    }

    fs.renameSync(
      path.join(root, LEGACY_WORKSPACE_FILE),
      path.join(root, WORKSPACE_FILE),
    );
    const renamed = loadConfig(root);
    assert.equal(renamed.source, 'legacy');
    assert.equal(renamed.file, path.join(root, WORKSPACE_FILE));
  });
  test('a migrated project keeps its old default root', () => {
    const root = temp('project-root');
    const xdg = temp('xdg-root');
    const paths = configPaths(root, { configDir: xdg });
    fs.mkdirSync(path.dirname(paths.projectFile), { recursive: true });
    fs.writeFileSync(paths.hostsFile, JSON.stringify({
      version: 1,
      hosts: { mob: { ssh: 'u@h' } },
    }));
    fs.writeFileSync(paths.projectFile, JSON.stringify({
      version: 1,
      name: 'proj',
      scope: 'name',
      roots: {},
      rootBase: '~/.cache/openchamber-fleet',
      excludes: [],
      env: {},
      shell: 'bash',
    }));
    const loaded = loadConfig(root, { configDir: xdg });
    assert.equal(loaded.hosts.mob.root, '~/.cache/openchamber-fleet/proj');
  });

});
