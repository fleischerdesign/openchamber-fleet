import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import { selectHost } from '../../dist/hosts.js';
import {
  compileExcludes,
  configPaths,
  createProjectFromRegistry,
  defaultWorkspaceName,
  initProjectConfig,
  isOpenChamberInternalDirectory,
  loadConfig,
  loadConfigDocuments,
  loadDefaults,
  loadHostsOnlyConfig,
  loadHostRegistry,
  loadProjectConfig,
  loadSessionConfig,
  saveConfigDocuments,
  saveDefaults,
} from '../../dist/config.js';

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-config-'));
after(() => fs.rmSync(tmp, { recursive: true, force: true }));

function writeConfig(value) {
  const dir = fs.mkdtempSync(path.join(tmp, 'ws-'));
  fs.writeFileSync(path.join(dir, 'tug.json'), typeof value === 'string' ? value : JSON.stringify(value));
  return dir;
}

function projectDraft(overrides = {}) {
  return {
    version: 1,
    name: 'project',
    roots: {},
    excludes: [],
    env: {},
    shell: 'bash',
    ...overrides,
  };
}

function aliasesOf(workspace, configDir) {
  return Object.keys(loadConfig(workspace, { configDir }).hosts).sort();
}

describe('tug.json validation (CFG-01…CFG-08)', () => {
  test('rejects a missing file', () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'missing-config-'));
    assert.throws(() => loadConfig(tmp, { configDir }), (error) => error.code === 'config-missing');
  });

  test('rejects unknown top-level keys', () => {
    const dir = writeConfig({ name: 'x', hosts: { a: { ssh: 'u@h' } }, exclueds: [] });
    assert.throws(() => loadConfig(dir), /unknown key/);
  });

  test('rejects an invalid workspace name', () => {
    const dir = writeConfig({ name: 'Bad Name', hosts: { a: { ssh: 'u@h' } } });
    assert.throws(() => loadConfig(dir), /workspace name/);
  });

  test('rejects a host without ssh', () => {
    const dir = writeConfig({ name: 'x', hosts: { a: {} } });
    assert.throws(() => loadConfig(dir), /ssh/);
  });

  test('rejects an invalid ssh target', () => {
    const dir = writeConfig({ name: 'x', hosts: { a: { ssh: 'no-at-sign' } } });
    assert.throws(() => loadConfig(dir), /user@host/);
  });

  test('rejects a relative root (CFG-05)', () => {
    const dir = writeConfig({ name: 'x', hosts: { a: { ssh: 'u@h', root: 'relative' } } });
    assert.throws(() => loadConfig(dir), /absolute/);
  });

  test('rejects non-string env values (CFG-08)', () => {
    const dir = writeConfig({ name: 'x', hosts: { a: { ssh: 'u@h' } }, env: { A: 1 } });
    assert.throws(() => loadConfig(dir), /must be a string/);
  });

  test('applies defaults and strips a trailing slash from root', () => {
    const dir = writeConfig({ name: 'x', hosts: { a: { ssh: 'u@h', root: '/srv/x/' } } });
    const config = loadConfig(dir);
    assert.equal(config.hosts.a.transport.port, 22);
    assert.equal(config.hosts.a.root, '/srv/x');
    assert.equal(config.shell, "bash");
  });

  test('defaults the replica root from the workspace name', () => {
    const dir = writeConfig({ name: 'proj', hosts: { a: { ssh: 'u@h' } } });
    assert.equal(loadConfig(dir).hosts.a.root, '~/.cache/tug/proj');
  });

  test('accepts 1000 excludes', () => {
    const excludes = Array.from({ length: 1000 }, (_, index) => `dir-${index}/`);
    const dir = writeConfig({ name: 'x', hosts: { a: { ssh: 'u@h' } }, excludes });
    assert.equal(loadConfig(dir).excludes.length, 1000);
  });
});

describe('split host registry and project configuration', () => {
  test('init writes outside the workspace and resolves the selected host', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'project-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'config-'));
    const documents = initProjectConfig(workspace, {
      alias: 'mob',
      ssh: 'philipp@10.10.100.30',
      port: 2222,
      root: '/srv/nixfiles',
      name: 'nixfiles',
      configDir,
    });

    assert.equal(fs.existsSync(path.join(workspace, 'tug.json')), false);
    assert.equal(path.dirname(documents.hostsFile), configDir);
    assert.equal(path.dirname(documents.projectFile), path.join(configDir, 'workspaces'));

    const config = loadConfig(workspace, { configDir });
    assert.equal(config.name, 'nixfiles');
    assert.equal(config.hosts.mob.transport.ssh, 'philipp@10.10.100.30');
    assert.equal(config.hosts.mob.transport.port, 2222);
    assert.equal(config.hosts.mob.root, '/srv/nixfiles');
    assert.equal(config.source, 'project');
  });

  test('one host registry serves multiple projects', () => {
    const first = fs.mkdtempSync(path.join(tmp, 'first-'));
    const second = fs.mkdtempSync(path.join(tmp, 'second-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'shared-'));
    const documents = initProjectConfig(first, {
      alias: 'mob',
      ssh: 'philipp@10.10.100.30',
      name: 'first',
      configDir,
    });
    saveConfigDocuments(second, documents.hosts, {
      ...documents.project,
      name: 'second',
      hosts: ['mob'],
      excludes: ['target/'],
    }, { configDir });

    assert.equal(loadConfig(first, { configDir }).hosts.mob.transport.ssh, 'philipp@10.10.100.30');
    const secondConfig = loadConfig(second, { configDir });
    assert.equal(secondConfig.label, path.basename(second).toLowerCase());
    assert.equal(secondConfig.source, 'project');
    assert.deepEqual(secondConfig.excludes, ['target/']);
  });

  test('a real project without a project file is CONFIG_MISSING until tug init', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'missing-project-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'missing-config-'));
    fs.writeFileSync(path.join(configDir, 'hosts.json'), JSON.stringify({
      version: 1,
      hosts: { node: { ssh: 'u@h' } },
    }));

    assert.throws(
      () => loadConfig(workspace, { configDir }),
      (error) => error.code === 'config-missing' && /tug init/.test(error.details?.hint ?? ''),
    );
    const documents = loadConfigDocuments(workspace, { configDir });
    assert.equal(documents.configMissing, true);
    assert.equal(documents.project.name, path.basename(workspace).toLowerCase());
    assert.deepEqual(Object.keys(documents.hosts.hosts), ['node']);

    initProjectConfig(workspace, { alias: 'node', ssh: 'u@h', configDir });
    const config = loadConfig(workspace, { configDir });
    assert.equal(config.source, 'project');
    assert.match(config.name, /^[a-z0-9._-]+-[0-9a-f]{10}$/);
  });

  test('checkout scope gives two checkouts distinct workspace identities', () => {
    const first = path.join(tmp, 'same-name', 'a', 'project');
    const second = path.join(tmp, 'same-name', 'b', 'project');
    fs.mkdirSync(first, { recursive: true });
    fs.mkdirSync(second, { recursive: true });
    const configDir = fs.mkdtempSync(path.join(tmp, 'same-name-config-'));

    initProjectConfig(first, { alias: 'node', ssh: 'u@h', name: 'project', scope: 'checkout', configDir });
    initProjectConfig(second, { alias: 'node', ssh: 'u@h', name: 'project', scope: 'checkout', configDir });
    const left = loadConfig(first, { configDir });
    const right = loadConfig(second, { configDir });
    assert.equal(left.label, 'project');
    assert.equal(right.label, 'project');
    assert.notEqual(left.name, right.name);
    assert.notEqual(left.hosts.node.root, right.hosts.node.root);
  });

  test('saving a project-less editor creates checkout scope per checkout', () => {
    const remote = 'https://example.invalid/team/shared.git';
    const first = path.join(tmp, 'scoped', 'first');
    const second = path.join(tmp, 'scoped', 'second');
    fs.mkdirSync(first, { recursive: true });
    fs.mkdirSync(second, { recursive: true });
    for (const checkout of [first, second]) {
      execFileSync('git', ['init', '-q', checkout]);
      execFileSync('git', ['-C', checkout, 'remote', 'add', 'origin', remote]);
    }
    const configDir = fs.mkdtempSync(path.join(tmp, 'scoped-config-'));
    fs.writeFileSync(path.join(configDir, 'hosts.json'), JSON.stringify({
      version: 1,
      hosts: { node: { ssh: 'u@h' } },
    }));

    const documents = loadConfigDocuments(first, { configDir });
    assert.equal(documents.configMissing, true);
    const saved = saveConfigDocuments(first, documents.hosts, documents.project, { configDir });
    assert.equal(saved.project.scope, 'checkout');

    const left = loadConfig(first, { configDir });
    const right = loadConfig(second, { configDir });
    assert.equal(left.label, 'first');
    assert.equal(right.label, 'second');
    assert.notEqual(left.name, right.name);
    assert.notEqual(left.hosts.node.root, right.hosts.node.root);
  });

  test('a real project without a project file does not borrow the default', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'missing-vs-default-'));
    const defaultProject = fs.mkdtempSync(path.join(tmp, 'missing-default-project-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'missing-default-config-'));
    initProjectConfig(defaultProject, { alias: 'node', ssh: 'u@h', name: 'default-project', configDir });
    saveDefaults(defaultProject, { configDir });

    assert.throws(
      () => loadSessionConfig(workspace, { configDir }),
      (error) => error.code === 'config-missing' && /tug init/.test(error.details?.hint ?? ''),
    );
  });

  test('an implicit project uses every registry host', () => {
    const first = fs.mkdtempSync(path.join(tmp, 'implicit-all-first-'));
    const second = fs.mkdtempSync(path.join(tmp, 'implicit-all-second-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'implicit-all-config-'));
    initProjectConfig(first, { alias: 'mob', ssh: 'u@mob', name: 'first', configDir });
    initProjectConfig(second, { alias: 'work', ssh: 'u@work', name: 'second', configDir });

    assert.deepEqual(aliasesOf(first, configDir), ['mob', 'work']);
    assert.deepEqual(aliasesOf(second, configDir), ['mob', 'work']);
  });

  test('init keeps an implicit project implicit and extends an explicit allowlist', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'init-allowlist-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-allowlist-config-'));
    initProjectConfig(workspace, { alias: 'mob', ssh: 'u@mob', configDir });
    const implicit = initProjectConfig(workspace, { alias: 'work', ssh: 'u@work', configDir });
    assert.equal(implicit.project.hosts, undefined);

    saveConfigDocuments(workspace, implicit.hosts, projectDraft({ hosts: ['mob'] }), { configDir });
    const explicit = initProjectConfig(workspace, { alias: 'work', ssh: 'u@work', configDir });
    assert.deepEqual(explicit.project.hosts, ['mob', 'work']);
    assert.deepEqual(aliasesOf(workspace, configDir), ['mob', 'work']);
  });

  test('an explicit hosts allowlist restricts the registry', () => {
    const first = fs.mkdtempSync(path.join(tmp, 'allowlist-first-'));
    const second = fs.mkdtempSync(path.join(tmp, 'allowlist-second-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'allowlist-config-'));
    initProjectConfig(first, { alias: 'mob', ssh: 'u@mob', name: 'first', configDir });
    const documents = initProjectConfig(second, {
      alias: 'work',
      ssh: 'u@work',
      name: 'second',
      configDir,
    });
    saveConfigDocuments(second, documents.hosts, projectDraft({
      name: 'second',
      hosts: ['mob'],
    }), { configDir });

    assert.deepEqual(aliasesOf(second, configDir), ['mob']);
    assert.deepEqual(aliasesOf(first, configDir), ['mob', 'work']);
  });

  test('requires filters hosts by every tag', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'requires-workspace-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'requires-config-'));
    initProjectConfig(workspace, { alias: 'gpu', ssh: 'u@gpu', tags: ['linux', 'gpu'], configDir });
    const documents = initProjectConfig(workspace, { alias: 'cpu', ssh: 'u@cpu', tags: ['linux'], configDir });
    assert.deepEqual(aliasesOf(workspace, configDir), ['cpu', 'gpu']);

    const linuxOnly = saveConfigDocuments(workspace, documents.hosts, projectDraft({
      name: 'linux-only',
      requires: ['linux'],
    }), { configDir });
    assert.deepEqual(aliasesOf(workspace, configDir), ['cpu', 'gpu']);

    saveConfigDocuments(workspace, linuxOnly.hosts, projectDraft({
      name: 'linux-gpu',
      requires: ['linux', 'gpu'],
    }), { configDir });
    assert.deepEqual(aliasesOf(workspace, configDir), ['gpu']);
  });

  test('a selected host must satisfy requires', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'requires-selected-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'requires-selected-config-'));
    initProjectConfig(workspace, { alias: 'linux', ssh: 'u@linux', tags: ['linux'], configDir });
    const documents = initProjectConfig(workspace, {
      alias: 'gpu',
      ssh: 'u@gpu',
      tags: ['gpu'],
      configDir,
    });

    assert.throws(
      () => saveConfigDocuments(workspace, documents.hosts, projectDraft({
        hosts: ['linux', 'gpu'],
        requires: ['linux'],
      }), { configDir }),
      /do not satisfy project\.requires: gpu lacks linux/,
    );
  });

  test('an empty or duplicate allowlist is rejected', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'invalid-allowlist-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'invalid-allowlist-config-'));
    initProjectConfig(workspace, { alias: 'mob', ssh: 'u@h', configDir });
    const documents = loadConfigDocuments(workspace, { configDir });

    assert.throws(
      () => saveConfigDocuments(workspace, documents.hosts, projectDraft({ hosts: [] }), { configDir }),
      /project\.hosts is an empty allowlist/,
    );
    assert.throws(
      () => saveConfigDocuments(workspace, documents.hosts, projectDraft({ hosts: ['mob', 'mob'] }), { configDir }),
      /project\.hosts contains duplicate/,
    );
    assert.throws(
      () => saveConfigDocuments(workspace, documents.hosts, projectDraft({
        requires: ['linux', 'linux'],
      }), { configDir }),
      /project\.requires contains duplicate/,
    );
  });

  test('an empty allowlist is repairable in the editor but refused when loading', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'repair-allowlist-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'repair-allowlist-config-'));
    const documents = initProjectConfig(workspace, { alias: 'mob', ssh: 'u@h', configDir });
    fs.writeFileSync(documents.projectFile, JSON.stringify({
      ...documents.project,
      hosts: [],
    }, null, 2));

    const editable = loadConfigDocuments(workspace, { configDir });
    assert.deepEqual(editable.project.hosts, []);
    assert.throws(() => loadConfig(workspace, { configDir }), /empty allowlist/);

    const repaired = saveConfigDocuments(workspace, editable.hosts, {
      ...editable.project,
      hosts: undefined,
    }, { configDir });
    assert.equal(repaired.project.hosts, undefined);
    assert.deepEqual(aliasesOf(workspace, configDir), ['mob']);
  });

  test('no host satisfying requires is a configuration error', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'requires-none-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'requires-none-config-'));
    initProjectConfig(workspace, { alias: 'cpu', ssh: 'u@cpu', tags: ['linux'], configDir });
    const documents = loadConfigDocuments(workspace, { configDir });

    assert.throws(
      () => saveConfigDocuments(workspace, documents.hosts, projectDraft({
        requires: ['gpu'],
      }), { configDir }),
      /no configured host satisfies requires: gpu/,
    );
  });

  test('a replica root must target a selected host', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'root-selected-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'root-selected-config-'));
    initProjectConfig(workspace, { alias: 'linux', ssh: 'u@linux', tags: ['linux'], configDir });
    const documents = initProjectConfig(workspace, {
      alias: 'gpu',
      ssh: 'u@gpu',
      tags: ['gpu'],
      configDir,
    });

    assert.throws(
      () => saveConfigDocuments(workspace, documents.hosts, projectDraft({
        requires: ['linux'],
        roots: { gpu: '/srv/gpu' },
      }), { configDir }),
      /roots for unselected host/,
    );
    assert.throws(
      () => saveConfigDocuments(workspace, documents.hosts, projectDraft({
        hosts: ['linux'],
        roots: { gpu: '/srv/gpu' },
      }), { configDir }),
      /roots for unselected host/,
    );
  });

  test('rejects a project that selects an undefined host', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'missing-host-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'missing-host-config-'));
    assert.throws(
      () => saveConfigDocuments(workspace, {
        version: 1,
        hosts: { other: { ssh: 'u@h' } },
      }, {
        version: 1,
        name: 'proj',
        hosts: ['nope'],
        roots: {},
        excludes: [],
        env: {},
        shell: 'bash',
      }, { configDir }),
      /unknown host alias/,
    );
  });

  test('init migrates a legacy tug.json without losing project settings', () => {
    const workspace = writeConfig({
      name: 'legacy',
      hosts: { old: { ssh: 'u@old', port: 2222, root: '/srv/old' } },
      excludes: ['secret/'],
      env: { TOKEN: 'token' },
      shell: 'zsh',
    });
    const configDir = fs.mkdtempSync(path.join(tmp, 'legacy-config-'));
    const legacy = loadConfig(workspace, { configDir });
    assert.equal(legacy.source, 'legacy');
    assert.equal(legacy.name, 'legacy');

    initProjectConfig(workspace, { alias: 'new', ssh: 'u@new', configDir });
    const migrated = loadConfig(workspace, { configDir });
    assert.equal(migrated.source, 'project');
    assert.equal(migrated.name, 'legacy');
    assert.deepEqual(Object.keys(migrated.hosts).sort(), ['new', 'old']);
    assert.equal(migrated.hosts.old.transport.ssh, 'u@old');
    assert.equal(migrated.hosts.old.transport.port, 2222);
    assert.equal(migrated.hosts.old.root, '/srv/old');
    assert.equal(migrated.hosts.new.root, '~/.cache/tug/legacy');
    assert.deepEqual(migrated.excludes, ['secret/']);
    assert.deepEqual(migrated.env, { TOKEN: 'token' });
    assert.equal(migrated.shell, 'zsh');
  });

  test('host operation allowances are parsed, enforced and round-tripped', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'allow-ops-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'allow-ops-config-'));
    initProjectConfig(workspace, { alias: 'node', ssh: 'u@h', configDir });
    fs.writeFileSync(path.join(configDir, 'hosts.json'), JSON.stringify({
      version: 1,
      hosts: { scratch: { ssh: 'u@h', allow: ['scratch'] } },
    }));
    const config = loadConfig(workspace, { configDir });
    assert.deepEqual(config.hosts.scratch.allow, ['scratch']);
    assert.equal(selectHost(config, { operation: 'scratch' }).alias, 'scratch');
    assert.throws(
      () => selectHost(config, { operation: 'workspace' }),
      /not allowed|no configured host matches/,
    );
    const documents = loadConfigDocuments(workspace, { configDir });
    assert.deepEqual(documents.hosts.hosts.scratch.allow, ['scratch']);
  });

  test('invalid host operation allowances are refused', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'bad-allow-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'bad-allow-config-'));
    initProjectConfig(workspace, { alias: 'node', ssh: 'u@h', configDir });
    fs.writeFileSync(path.join(configDir, 'hosts.json'), JSON.stringify({
      version: 1,
      hosts: { node: { ssh: 'u@h', allow: ['everything'] } },
    }));
    assert.throws(() => loadConfig(workspace, { configDir }), /allow entries must be one of/);
  });

  test('host tags round-trip through the split documents', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'tags-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'tags-config-'));
    const documents = initProjectConfig(workspace, {
      alias: 'mob',
      ssh: 'u@h',
      name: 'tagged',
      tags: ['linux', 'gpu'],
      configDir,
    });
    assert.deepEqual(documents.hosts.hosts.mob.tags, ['linux', 'gpu']);
    assert.deepEqual(loadConfig(workspace, { configDir }).hosts.mob.tags, ['linux', 'gpu']);

    const editable = loadConfigDocuments(workspace, { configDir });
    saveConfigDocuments(workspace, editable.hosts, editable.project, { configDir });
    assert.deepEqual(loadConfig(workspace, { configDir }).hosts.mob.tags, ['linux', 'gpu']);
  });

  test('rejects invalid host tags', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'bad-tag-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'bad-tag-config-'));
    assert.throws(
      () => initProjectConfig(workspace, { alias: 'mob', ssh: 'u@h', tags: ['Bad Tag'], configDir }),
      /host tag/,
    );
  });

  test('legacy host tags survive migration', () => {
    const workspace = writeConfig({
      name: 'legacy-tags',
      hosts: { old: { ssh: 'u@h', tags: ['legacy'] } },
    });
    const configDir = fs.mkdtempSync(path.join(tmp, 'legacy-tags-config-'));
    initProjectConfig(workspace, { alias: 'new', ssh: 'u@h', configDir });
    const config = loadConfig(workspace, { configDir });
    assert.deepEqual(config.hosts.old.tags, ['legacy']);
    assert.deepEqual(config.hosts.new.tags, []);
  });

  test('init selects an existing host without rebinding it', () => {
    const first = fs.mkdtempSync(path.join(tmp, 'select-first-'));
    const second = fs.mkdtempSync(path.join(tmp, 'select-second-'));
    const third = fs.mkdtempSync(path.join(tmp, 'select-third-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'select-config-'));
    initProjectConfig(first, { alias: 'mob', ssh: 'u@h', name: 'first', configDir });

    const documents = initProjectConfig(second, { alias: 'mob', ssh: 'u@h', name: 'second', configDir });
    // A new project does not pin machines; it uses the global registry.
    assert.equal(documents.project.hosts, undefined);
    assert.equal(loadConfig(second, { configDir }).hosts.mob.transport.ssh, 'u@h');
    assert.throws(
      () => initProjectConfig(third, { alias: 'mob', ssh: 'u@other', configDir }),
      /different SSH target/,
    );
    const forced = initProjectConfig(third, { alias: 'mob', ssh: 'u@other', configDir, force: true });
    assert.equal(forced.hosts.hosts.mob.ssh, 'u@other');
  });

  test('init refuses the reserved managed-legacy suffix', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'reserved-name-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'reserved-name-config-'));
    assert.throws(
      () => initProjectConfig(workspace, {
        alias: 'mob',
        ssh: 'u@h',
        name: 'proj.managed-legacy',
        configDir,
      }),
      (error) => error.code === 'config-invalid' && /managed-legacy/.test(error.message),
    );
  });

  test('init refuses to change an existing project identity without --force', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'identity-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'identity-config-'));
    initProjectConfig(workspace, {
      alias: 'mob',
      ssh: 'u@h',
      name: 'first',
      scope: 'checkout',
      configDir,
    });

    // Adding and selecting hosts keeps working without --force.
    initProjectConfig(workspace, { alias: 'gpu', ssh: 'u@gpu', configDir });
    assert.equal(loadConfigDocuments(workspace, { configDir }).project.name, 'first');
    assert.deepEqual(loadHostRegistry(path.join(configDir, 'hosts.json')).hosts.gpu.ssh, 'u@gpu');

    assert.throws(
      () => initProjectConfig(workspace, { alias: 'mob', ssh: 'u@h', name: 'second', configDir }),
      (error) => error.code === 'config-invalid' && /--force/.test(error.details?.hint ?? ''),
    );
    assert.throws(
      () => initProjectConfig(workspace, { alias: 'mob', ssh: 'u@h', scope: 'name', configDir }),
      (error) => error.code === 'config-invalid' && /--force/.test(error.details?.hint ?? ''),
    );

    const forced = initProjectConfig(workspace, {
      alias: 'mob',
      ssh: 'u@h',
      name: 'second',
      scope: 'name',
      configDir,
      force: true,
    });
    assert.equal(forced.project.name, 'second');
    assert.equal(forced.project.scope, 'name');
    // Repeating the now-recorded identity needs no force.
    initProjectConfig(workspace, {
      alias: 'mob',
      ssh: 'u@h',
      name: 'second',
      scope: 'name',
      configDir,
    });
  });

  test('save rejects an invalid exclude instead of writing a broken project', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'invalid-exclude-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'invalid-exclude-config-'));
    initProjectConfig(workspace, { alias: 'mob', ssh: 'u@h', configDir });
    const documents = loadConfigDocuments(workspace, { configDir });
    assert.throws(
      () => saveConfigDocuments(workspace, documents.hosts, {
        ...documents.project,
        excludes: ['../secret'],
      }, { configDir }),
      /must not contain/,
    );
  });

  test('save rejects a stale revision and accepts a fresh one', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'revision-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'revision-config-'));
    initProjectConfig(workspace, { alias: 'mob', ssh: 'u@h', configDir });
    const documents = loadConfigDocuments(workspace, { configDir });

    const hostsFile = path.join(configDir, 'hosts.json');
    const changed = JSON.parse(fs.readFileSync(hostsFile, 'utf8'));
    changed.hosts.other = { ssh: 'u@other' };
    fs.writeFileSync(hostsFile, JSON.stringify(changed, null, 2));

    assert.throws(
      () => saveConfigDocuments(workspace, documents.hosts, documents.project, {
        configDir,
        expectedRevision: documents.revision,
      }),
      /changed since it was loaded/,
    );

    const fresh = loadConfigDocuments(workspace, { configDir });
    const saved = saveConfigDocuments(workspace, fresh.hosts, {
      ...fresh.project,
      excludes: ['target/'],
    }, { configDir, expectedRevision: fresh.revision });
    assert.equal(saved.project.excludes[0], 'target/');
  });

  test('a legacy revision covers the legacy file itself', () => {
    const workspace = writeConfig({ name: 'legacy', hosts: { old: { ssh: 'u@h' } } });
    const configDir = fs.mkdtempSync(path.join(tmp, 'legacy-revision-config-'));
    const documents = loadConfigDocuments(workspace, { configDir });
    assert.equal(documents.legacy, true);

    fs.writeFileSync(path.join(workspace, 'tug.json'), JSON.stringify({
      name: 'changed',
      hosts: { old: { ssh: 'u@other' } },
    }));
    assert.throws(
      () => saveConfigDocuments(workspace, documents.hosts, documents.project, {
        configDir,
        expectedRevision: documents.revision,
      }),
      /changed since it was loaded/,
    );
  });

  test('save refuses to delete a host another project selects explicitly', () => {
    const first = fs.mkdtempSync(path.join(tmp, 'shared-first-'));
    const second = fs.mkdtempSync(path.join(tmp, 'shared-second-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'shared-config-'));
    const firstDocuments = initProjectConfig(first, { alias: 'mob', ssh: 'u@h', name: 'first', configDir });
    saveConfigDocuments(first, firstDocuments.hosts, {
      ...firstDocuments.project,
      hosts: ['mob'],
    }, { configDir });
    const secondDocuments = initProjectConfig(second, {
      alias: 'mob',
      ssh: 'u@h',
      name: 'second',
      configDir,
    });

    assert.throws(
      () => saveConfigDocuments(second, {
        version: 1,
        hosts: { other: { ssh: 'u@h' } },
      }, {
        ...secondDocuments.project,
        hosts: ['other'],
      }, { configDir }),
      /still referenced by another project/,
    );
  });

  test('save refuses to delete a host another project uses as a replica root', () => {
    const first = fs.mkdtempSync(path.join(tmp, 'root-first-'));
    const second = fs.mkdtempSync(path.join(tmp, 'root-second-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'root-config-'));
    const firstDocuments = initProjectConfig(first, { alias: 'mob', ssh: 'u@h', name: 'first', configDir });
    saveConfigDocuments(first, firstDocuments.hosts, {
      ...firstDocuments.project,
      roots: { mob: '/srv/first' },
    }, { configDir });
    const secondDocuments = initProjectConfig(second, {
      alias: 'mob',
      ssh: 'u@h',
      name: 'second',
      configDir,
    });

    assert.throws(
      () => saveConfigDocuments(second, {
        version: 1,
        hosts: { other: { ssh: 'u@h' } },
      }, {
        ...secondDocuments.project,
        hosts: ['other'],
      }, { configDir }),
      /still referenced by another project/,
    );
  });

  test('an implicit project follows host removal from the global registry', () => {
    const first = fs.mkdtempSync(path.join(tmp, 'implicit-first-'));
    const second = fs.mkdtempSync(path.join(tmp, 'implicit-second-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'implicit-config-'));
    initProjectConfig(first, { alias: 'mob', ssh: 'u@mob', name: 'first', configDir });
    initProjectConfig(second, { alias: 'work', ssh: 'u@work', name: 'second', configDir });

    assert.deepEqual(Object.keys(loadConfig(first, { configDir }).hosts).sort(), ['mob', 'work']);

    const documents = loadConfigDocuments(second, { configDir });
    saveConfigDocuments(second, {
      version: 1,
      hosts: { work: { ssh: 'u@work' } },
    }, documents.project, { configDir });

    assert.deepEqual(Object.keys(loadConfig(first, { configDir }).hosts), ['work']);
  });

  test('a project-less editor view keeps the shared host registry', () => {
    const first = fs.mkdtempSync(path.join(tmp, 'editor-first-'));
    const second = fs.mkdtempSync(path.join(tmp, 'editor-second-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'editor-config-'));
    initProjectConfig(first, { alias: 'mob', ssh: 'u@h', name: 'first', configDir });

    const documents = loadConfigDocuments(second, { configDir });
    assert.equal(documents.configMissing, true);
    assert.deepEqual(Object.keys(documents.hosts.hosts), ['mob']);
    assert.equal(documents.project.hosts, undefined);

    // Saving the first-run form creates project b and must not drop the host registry that
    // project a uses implicitly.
    const saved = saveConfigDocuments(second, documents.hosts, {
      ...documents.project,
      hosts: ['mob'],
    }, { configDir });
    assert.equal(saved.configMissing, false);
    assert.deepEqual(Object.keys(loadConfig(first, { configDir }).hosts), ['mob']);
    assert.deepEqual(Object.keys(loadConfig(second, { configDir }).hosts), ['mob']);
  });

  test('an editor view still shows a project whose registry is missing', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'editor-missing-registry-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'editor-missing-registry-config-'));
    const documents = initProjectConfig(workspace, {
      alias: 'mob',
      ssh: 'u@h',
      name: 'kept',
      configDir,
    });
    fs.rmSync(documents.hostsFile);

    const editable = loadConfigDocuments(workspace, { configDir });
    assert.equal(editable.project.name, 'kept');
    assert.equal(editable.project.hosts, undefined);
    assert.deepEqual(editable.hosts.hosts, {});
  });

  test('a split project is not reported as legacy while tug.json remains', () => {
    const workspace = writeConfig({ name: 'legacy', hosts: { old: { ssh: 'u@h' } } });
    const configDir = fs.mkdtempSync(path.join(tmp, 'editor-legacy-config-'));
    initProjectConfig(workspace, { alias: 'new', ssh: 'u@h', configDir });

    const documents = loadConfigDocuments(workspace, { configDir });
    assert.equal(documents.legacy, false);
    assert.deepEqual(documents.project.hosts.sort(), ['new', 'old']);
  });

  test('documents default cleanly and round-trip through save', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'docs-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'docs-config-'));
    const empty = loadConfigDocuments(workspace, { configDir });
    assert.equal(empty.configMissing, true);
    assert.equal(empty.project.hosts, undefined);
    assert.equal(empty.hosts.hosts && Object.keys(empty.hosts.hosts).length, 0);

    const saved = saveConfigDocuments(workspace, {
      version: 1,
      hosts: { build: { ssh: 'u@h' } },
    }, {
      ...empty.project,
      hosts: ['build'],
      excludes: ['.direnv/'],
    }, { configDir });
    assert.equal(saved.project.hosts[0], 'build');
    assert.equal(saved.project.scope, 'checkout');
    const loaded = loadConfig(workspace, { configDir });
    assert.equal(loaded.hosts.build.root, '~/.cache/tug/' + loaded.name);
  });
});

describe('projectless default workspace', () => {
  test('falls back only for OpenChamber chat directories, never for a real project', () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'defaults-'));
    const project = fs.mkdtempSync(path.join(tmp, 'default-project-'));
    initProjectConfig(project, { alias: 'mob', ssh: 'u@h', name: 'default-project', configDir });
    const chat = path.join(tmp, '.config', 'openchamber', 'chats', 'session-1');
    fs.mkdirSync(chat, { recursive: true });
    const unconfigured = fs.mkdtempSync(path.join(tmp, 'unconfigured-'));

    assert.equal(isOpenChamberInternalDirectory(chat), true);
    assert.equal(isOpenChamberInternalDirectory(project), false);
    assert.throws(() => loadSessionConfig(chat, { configDir }), (error) => error.code === 'config-missing');
    assert.throws(
      () => loadSessionConfig(unconfigured, { configDir }),
      (error) => error.code === 'config-missing' && /tug init/.test(error.details?.hint ?? ''),
    );

    const saved = saveDefaults(project, { configDir });
    assert.equal(saved.directory, fs.realpathSync(project));
    assert.equal(loadDefaults({ configDir }).directory, fs.realpathSync(project));
    const resolved = loadSessionConfig(chat, { configDir });
    assert.equal(resolved.fallback, true);
    assert.equal(resolved.config.name, 'default-project');
    assert.equal(loadHostsOnlyConfig(chat, { configDir }).hosts.mob.transport.ssh, 'u@h');
    assert.throws(() => loadSessionConfig(unconfigured, { configDir }), (error) => error.code === 'config-missing');

    saveDefaults(null, { configDir });
    assert.throws(() => loadSessionConfig(chat, { configDir }), /no default workspace/);
  });

  test('rejects a default that is not an existing directory', () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'defaults-invalid-'));
    assert.throws(() => saveDefaults(path.join(tmp, 'missing-directory'), { configDir }), /does not exist/);
  });
});

describe('exclude semantics (SYNC-35…SYNC-38)', () => {
  test('name/ matches a directory at any depth and its contents', () => {
    const matcher = compileExcludes(['target/']);
    assert.equal(matcher.matches('target', true), true);
    assert.equal(matcher.matches('a/target', true), true);
    assert.equal(matcher.matches('a/target/file', false), true);
    assert.equal(matcher.matches('target.txt', false), false);
    assert.equal(matcher.matches('target', false), false);
  });

  test('/dist is anchored', () => {
    const matcher = compileExcludes(['/dist']);
    assert.equal(matcher.matches('dist', true), true);
    assert.equal(matcher.matches('dist/app.bin', false), true);
    assert.equal(matcher.matches('pkg/dist', true), false);
  });

  test('*.log matches basenames at any depth', () => {
    const matcher = compileExcludes(['*.log']);
    assert.equal(matcher.matches('a/b.log', false), true);
    assert.equal(matcher.matches('b.log', false), true);
    assert.equal(matcher.matches('a/blog', false), false);
    assert.equal(matcher.matches('logs.log/x', false), true);
  });

  test('dir/** matches the subtree', () => {
    const matcher = compileExcludes(['build/**']);
    assert.equal(matcher.matches('build/a/b', false), true);
    assert.equal(matcher.matches('build', true), false);
    assert.equal(matcher.matches('pkg/build/a', false), true);
  });

  test('**/tmp/ matches at any depth', () => {
    const matcher = compileExcludes(['**/tmp/']);
    assert.equal(matcher.matches('a/b/tmp', true), true);
    assert.equal(matcher.matches('a/b/tmp/x', false), true);
    assert.equal(matcher.matches("tmp", true), true);
  });
});

describe('host policy and checkout identity', () => {
  test('an explicit empty allowlist denies every operation', () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'allow-empty-'));
    fs.writeFileSync(path.join(configDir, 'hosts.json'), JSON.stringify({
      version: 1,
      hosts: { node: { ssh: 'u@h', allow: [] } },
    }));
    const config = loadHostsOnlyConfig(tmp, { configDir });
    assert.deepEqual(config.hosts.node.allow, []);
    assert.throws(() => selectHost(config, { host: 'node', operation: 'workspace' }), /not allowed/);
    assert.throws(() => selectHost(config, { host: 'node', operation: 'scratch' }), /not allowed/);
    assert.equal(selectHost(config, { host: 'node' }).alias, 'node');
  });

  test('init keeps an existing allowlist when tags or a target change', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'allow-init-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'allow-init-config-'));
    initProjectConfig(workspace, { alias: 'node', ssh: 'u@h', configDir });
    const hostsFile = path.join(configDir, 'hosts.json');
    const hosts = JSON.parse(fs.readFileSync(hostsFile, 'utf8'));
    hosts.hosts.node.allow = ['scratch'];
    fs.writeFileSync(hostsFile, JSON.stringify(hosts));
    initProjectConfig(workspace, { alias: 'node', ssh: 'u@h', tags: ['linux'], configDir });
    const saved = JSON.parse(fs.readFileSync(hostsFile, 'utf8'));
    assert.deepEqual(saved.hosts.node.allow, ['scratch']);
    assert.deepEqual(saved.hosts.node.tags, ['linux']);
  });

  test('init over an existing host registry keeps the old checkout identity without default excludes', () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'checkout-init-config-'));
    const other = fs.mkdtempSync(path.join(tmp, 'checkout-init-other-'));
    initProjectConfig(other, { alias: 'node', ssh: 'u@h', configDir });
    const workspace = fs.mkdtempSync(path.join(tmp, 'checkout-init-'));
    const documents = initProjectConfig(workspace, { alias: 'node', ssh: 'u@h', configDir });
    assert.equal(documents.project.scope, 'checkout');
    assert.deepEqual(documents.project.excludes, []);
    const paths = configPaths(workspace, { configDir });
    const base = defaultWorkspaceName(paths.workspaceRoot).slice(0, 48);
    const digest = crypto.createHash('sha256')
      .update(`${paths.projectId}\0${path.resolve(paths.workspaceRoot)}`)
      .digest('hex').slice(0, 10);
    const loaded = loadConfig(workspace, { configDir });
    assert.equal(loaded.source, 'project');
    assert.equal(loaded.name, `${base}-${digest}`);
  });

  test('a fresh init without hosts keeps the plain default scope and no excludes', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'fresh-init-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'fresh-init-config-'));
    const documents = initProjectConfig(workspace, { alias: 'node', ssh: 'u@h', configDir });
    assert.equal(documents.project.scope, undefined);
    assert.deepEqual(documents.project.excludes, []);
    const loaded = loadConfig(workspace, { configDir });
    assert.equal(loaded.name, defaultWorkspaceName(workspace));
    const matcher = compileExcludes(loaded.excludes);
    assert.equal(matcher.matches('results.ts', false), false);
    assert.equal(matcher.matches('result_parser.go', false), false);
    assert.equal(matcher.matches('app/results/page.tsx', false), false);
  });

  test('checkout scope reproduces the old derived workspace name', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'checkout-name-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'checkout-name-config-'));
    initProjectConfig(workspace, { alias: 'node', ssh: 'u@h', scope: 'checkout', configDir });
    const paths = configPaths(workspace, { configDir });
    const base = defaultWorkspaceName(paths.workspaceRoot).slice(0, 48);
    const digest = crypto.createHash('sha256')
      .update(`${paths.projectId}\0${path.resolve(paths.workspaceRoot)}`)
      .digest('hex').slice(0, 10);
    assert.equal(loadConfig(workspace, { configDir }).name, `${base}-${digest}`);
  });

  test('a checkout-scoped root is a base, never a shared exact root', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'checkout-root-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'checkout-root-config-'));
    initProjectConfig(workspace, {
      alias: 'node',
      ssh: 'u@h',
      root: '/srv/tug',
      scope: 'checkout',
      configDir,
    });
    const loaded = loadConfig(workspace, { configDir });
    assert.equal(loaded.hosts.node.root, `/srv/tug/${loaded.name}`);
  });

  test('legacy aliases still follow the shared allowlist', () => {
    const workspace = writeConfig({ name: 'legacy', hosts: { node: { ssh: 'u@h' } } });
    const configDir = fs.mkdtempSync(path.join(tmp, 'legacy-allow-config-'));
    fs.writeFileSync(path.join(configDir, 'hosts.json'), JSON.stringify({
      version: 1,
      hosts: { node: { ssh: 'u@h', allow: ['scratch'] } },
    }));
    const config = loadConfig(workspace, { configDir });
    assert.deepEqual(config.hosts.node.allow, ['scratch']);
    assert.throws(() => selectHost(config, { host: 'node', operation: 'workspace' }), /not allowed/);
    assert.equal(selectHost(config, { host: 'node', operation: 'scratch' }).alias, 'node');
  });

  test('an explicit name scope survives a save', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'name-scope-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'name-scope-config-'));
    const saved = saveConfigDocuments(workspace, {
      version: 1,
      hosts: { node: { ssh: 'u@h' } },
    }, {
      ...projectDraft({ name: 'shared', scope: 'name' }),
      hosts: ['node'],
    }, { configDir });
    assert.equal(saved.project.scope, 'name');
    assert.equal(loadConfig(workspace, { configDir }).name, 'shared');
  });
});

describe('host replica pool policy (HOST-12)', () => {
  test('legacy and registry hosts default to 4 replicas and 168 idle hours', () => {
    const workspace = writeConfig({ name: 'pool-defaults', hosts: { node: { ssh: 'u@h' } } });
    const legacy = loadConfig(workspace);
    assert.equal(legacy.hosts.node.maxReplicas, 4);
    assert.equal(legacy.hosts.node.replicaIdleHours, 168);

    const configDir = fs.mkdtempSync(path.join(tmp, 'pool-defaults-config-'));
    fs.writeFileSync(path.join(configDir, 'hosts.json'), JSON.stringify({
      version: 1,
      hosts: { node: { ssh: 'u@h' } },
    }));
    const registry = loadHostsOnlyConfig(workspace, { configDir });
    assert.equal(registry.hosts.node.maxReplicas, 4);
    assert.equal(registry.hosts.node.replicaIdleHours, 168);
  });

  test('accepts the cap values for both keys', () => {
    const workspace = writeConfig({
      name: 'pool-caps',
      hosts: { node: { ssh: 'u@h', maxReplicas: 16, replicaIdleHours: 8760 } },
    });
    const config = loadConfig(workspace);
    assert.equal(config.hosts.node.maxReplicas, 16);
    assert.equal(config.hosts.node.replicaIdleHours, 8760);
  });

  test('rejects out-of-range, zero, float and string values', () => {
    for (const value of [17, 0, -1, 4.5, '4']) {
      const workspace = writeConfig({ name: 'pool-bad', hosts: { node: { ssh: 'u@h', maxReplicas: value } } });
      assert.throws(() => loadConfig(workspace), /maxReplicas must be an integer between 1 and 16/);
    }
    for (const value of [8761, 0, -1, 1.5, '168']) {
      const workspace = writeConfig({ name: 'pool-bad-idle', hosts: { node: { ssh: 'u@h', replicaIdleHours: value } } });
      assert.throws(() => loadConfig(workspace), /replicaIdleHours must be an integer between 1 and 8760/);
    }
  });

  test('a legacy value overrides the registry default; a legacy default keeps the registry policy', () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'pool-legacy-config-'));
    fs.writeFileSync(path.join(configDir, 'hosts.json'), JSON.stringify({
      version: 1,
      hosts: { node: { ssh: 'u@h', maxReplicas: 8, replicaIdleHours: 24 } },
    }));
    const inherited = loadConfig(
      writeConfig({ name: 'pool-legacy', hosts: { node: { ssh: 'u@h' } } }),
      { configDir },
    );
    assert.equal(inherited.hosts.node.maxReplicas, 8);
    assert.equal(inherited.hosts.node.replicaIdleHours, 24);

    const explicit = loadConfig(
      writeConfig({ name: 'pool-legacy-explicit', hosts: { node: { ssh: 'u@h', maxReplicas: 2, replicaIdleHours: 48 } } }),
      { configDir },
    );
    assert.equal(explicit.hosts.node.maxReplicas, 2);
    assert.equal(explicit.hosts.node.replicaIdleHours, 48);
  });

  test('a saved registry keeps a non-default policy', () => {
    const workspace = fs.mkdtempSync(path.join(tmp, 'pool-save-'));
    const configDir = fs.mkdtempSync(path.join(tmp, 'pool-save-config-'));
    const saved = saveConfigDocuments(workspace, {
      version: 1,
      hosts: { node: { ssh: 'u@h', maxReplicas: 12, replicaIdleHours: 72 } },
    }, {
      ...projectDraft({ name: 'pool-save' }),
      hosts: ['node'],
    }, { configDir });
    assert.equal(saved.hosts.hosts.node.maxReplicas, 12);
    assert.equal(saved.hosts.hosts.node.replicaIdleHours, 72);
    const reloaded = loadConfig(workspace, { configDir });
    assert.equal(reloaded.hosts.node.maxReplicas, 12);
    assert.equal(reloaded.hosts.node.replicaIdleHours, 72);
  });
});

function gitRepository(remote) {
  const root = fs.mkdtempSync(path.join(tmp, 'init-repo-'));
  execFileSync('git', ['init', '-q', root]);
  execFileSync('git', ['-C', root, 'remote', 'add', 'origin', remote]);
  return root;
}

function registryFor(configDir, hosts = { node: { ssh: 'u@h' } }) {
  fs.writeFileSync(path.join(configDir, 'hosts.json'), JSON.stringify({ version: 1, hosts }));
}

function projectFileOf(workspace, configDir) {
  return configPaths(workspace, { configDir }).projectFile;
}

describe('project self-init (tug_init, PROJ-05…PROJ-14)', () => {
  test('a fresh project needs an explicit excludes list and writes nothing without one', async () => {
    const workspace = gitRepository('https://example.invalid/team/fresh');
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-fresh-config-'));
    registryFor(configDir);

    await assert.rejects(
      createProjectFromRegistry(workspace, { configDir }),
      (error) => error.code === 'config-invalid' && /excludes/.test(error.message),
    );
    assert.equal(fs.existsSync(projectFileOf(workspace, configDir)), false);

    const created = await createProjectFromRegistry(workspace, { configDir, excludes: [] });
    assert.equal(created.created, true);
    assert.equal(created.descriptor.source, 'fresh');
    assert.equal(created.config.label, defaultWorkspaceName(workspace));
    assert.match(created.config.name, new RegExp(`^${defaultWorkspaceName(workspace)}-[0-9a-f]{10}$`));
    assert.equal(created.project.scope, 'checkout');
    assert.equal(created.followsRegistry, true);
    assert.equal(created.project.hosts, undefined);
    assert.deepEqual(created.project.excludes, []);
    assert.equal(fs.statSync(created.projectFile).mode & 0o777, 0o600);
    const raw = JSON.parse(fs.readFileSync(created.projectFile, 'utf8'));
    assert.equal(raw.version, 1);
    assert.equal(raw.scope, 'checkout');
    assert.equal(Object.hasOwn(raw, 'roots'), false);
    assert.equal(Object.hasOwn(raw, 'rootBase'), false);
  });

  test('an HTTPS remote finds an SSH-spelled project and copies its settings', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-equivalent-config-'));
    registryFor(configDir);
    const source = gitRepository('git@example.invalid:team/shared.git');
    const sourceProject = await createProjectFromRegistry(source, {
      configDir,
      excludes: ['target/', '*.log'],
    });
    const target = gitRepository('https://example.invalid/team/shared.git');
    const targetProject = await createProjectFromRegistry(target, { configDir });

    assert.equal(targetProject.created, true);
    assert.equal(targetProject.descriptor.source, 'equivalent-remote');
    assert.equal(targetProject.descriptor.sourceId, sourceProject.projectId);
    assert.deepEqual(targetProject.project.excludes, ['target/', '*.log']);
    assert.notEqual(targetProject.projectId, sourceProject.projectId);
    assert.equal(fs.existsSync(sourceProject.projectFile), true);
  });

  test('an ambiguous equivalent match lists the ids and refuses', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-ambiguous-config-'));
    registryFor(configDir);
    const first = gitRepository('git@example.invalid:team/ambiguous.git');
    const second = gitRepository('ssh://git@example.invalid:22/team/ambiguous');
    const firstProject = await createProjectFromRegistry(first, { configDir, excludes: ['one/'] });
    const secondProject = await createProjectFromRegistry(second, { configDir, excludes: ['two/'] });
    const target = gitRepository('https://example.invalid/team/ambiguous.git');

    await assert.rejects(
      createProjectFromRegistry(target, { configDir }),
      (error) => error.code === 'config-invalid'
        && /more than one project/.test(error.message)
        && error.message.includes(firstProject.projectId)
        && error.message.includes(secondProject.projectId),
    );
    assert.equal(fs.existsSync(projectFileOf(target, configDir)), false);
  });

  test('from by URL and by id copies settings and leaves the source in place', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-from-config-'));
    registryFor(configDir);
    const sourceRemote = 'git@old.example.invalid:team/moved.git';
    const source = gitRepository(sourceRemote);
    const sourceProject = await createProjectFromRegistry(source, {
      configDir,
      excludes: ['dist/'],
    });
    const sourceBytes = fs.readFileSync(sourceProject.projectFile);
    const targetByUrl = gitRepository('https://new.example.invalid/team/moved.git');
    const copiedByUrl = await createProjectFromRegistry(targetByUrl, {
      configDir,
      from: sourceRemote,
    });
    assert.equal(copiedByUrl.created, true);
    assert.equal(copiedByUrl.descriptor.source, 'from');
    assert.equal(copiedByUrl.descriptor.sourceId, sourceProject.projectId);
    assert.deepEqual(copiedByUrl.project.excludes, ['dist/']);
    assert.deepEqual(fs.readFileSync(sourceProject.projectFile), sourceBytes);

    const targetById = gitRepository('ssh://git@else.example.invalid/team/moved');
    const copiedById = await createProjectFromRegistry(targetById, {
      configDir,
      from: sourceProject.projectId,
    });
    assert.equal(copiedById.created, true);
    assert.equal(copiedById.descriptor.sourceId, sourceProject.projectId);
    assert.deepEqual(copiedById.project.excludes, ['dist/']);
    assert.deepEqual(fs.readFileSync(sourceProject.projectFile), sourceBytes);
  });

  test('a name-scoped source is refused on the tool path, while the CLI force path may copy it', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-name-source-config-'));
    registryFor(configDir);
    const source = fs.mkdtempSync(path.join(tmp, 'init-name-source-'));
    const sourceDocuments = initProjectConfig(source, {
      alias: 'node',
      ssh: 'u@h',
      name: 'shared',
      scope: 'name',
      configDir,
    });
    const toolTarget = gitRepository('https://tool.example.invalid/team/name');
    await assert.rejects(
      createProjectFromRegistry(toolTarget, { configDir, from: sourceDocuments.projectId }),
      /name-scoped/,
    );
    assert.equal(fs.existsSync(projectFileOf(toolTarget, configDir)), false);

    const cliTarget = gitRepository('https://cli.example.invalid/team/name');
    const copied = await createProjectFromRegistry(cliTarget, {
      configDir,
      from: sourceDocuments.projectId,
      allowNameScope: true,
    });
    assert.equal(copied.created, true);
    assert.equal(copied.project.scope, 'checkout');
  });

  test('an unknown source is an error', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-unknown-source-config-'));
    registryFor(configDir);
    const workspace = gitRepository('https://example.invalid/team/unknown-source');
    await assert.rejects(
      createProjectFromRegistry(workspace, { configDir, from: 'https://missing.invalid/team/none' }),
      /unknown source project/,
    );
    await assert.rejects(
      createProjectFromRegistry(workspace, { configDir, from: '0123456789abcdef0123456789abcdef' }),
      /unknown source project/,
    );
    assert.equal(fs.existsSync(projectFileOf(workspace, configDir)), false);
  });

  test('an existing project is returned byte-identically without a permission', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-existing-config-'));
    registryFor(configDir);
    const workspace = gitRepository('https://example.invalid/team/existing');
    const first = await createProjectFromRegistry(workspace, { configDir, excludes: ['build/'] });
    const before = fs.readFileSync(first.projectFile);
    let authorized = 0;
    const second = await createProjectFromRegistry(workspace, {
      configDir,
      excludes: ['different/'],
      authorize: () => { authorized += 1; },
    });
    assert.equal(second.created, false);
    assert.equal(authorized, 0);
    assert.deepEqual(fs.readFileSync(first.projectFile), before);
    assert.deepEqual(second.project.excludes, ['build/']);
  });

  test('a legacy tug.json is refused and points to the CLI', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-legacy-config-'));
    registryFor(configDir);
    const workspace = fs.mkdtempSync(path.join(tmp, 'init-legacy-'));
    fs.writeFileSync(path.join(workspace, 'tug.json'), JSON.stringify({
      name: 'legacy',
      hosts: { node: { ssh: 'u@h' } },
    }));
    await assert.rejects(
      createProjectFromRegistry(workspace, { configDir, excludes: [] }),
      (error) => error.code === 'config-invalid' && /legacy/.test(error.message) && /tug init/.test(error.details?.hint ?? ''),
    );
    assert.equal(fs.existsSync(projectFileOf(workspace, configDir)), false);
  });

  test('an OpenChamber internal chat directory is refused and points to scratch', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-chat-config-'));
    registryFor(configDir);
    const chat = path.join(tmp, 'openchamber', 'chats', 'session-init');
    fs.mkdirSync(chat, { recursive: true });
    await assert.rejects(
      createProjectFromRegistry(chat, { configDir, excludes: [] }),
      (error) => error.code === 'config-invalid' && /internal chat/.test(error.message) && /scratch/.test(error.details?.hint ?? ''),
    );
  });

  test('invalid excludes write nothing and a denied permission leaves no file', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-denied-config-'));
    registryFor(configDir);
    const workspace = gitRepository('https://example.invalid/team/denied');
    await assert.rejects(
      createProjectFromRegistry(workspace, { configDir, excludes: ['../secret'] }),
      /must not contain/,
    );
    assert.equal(fs.existsSync(projectFileOf(workspace, configDir)), false);

    await assert.rejects(
      createProjectFromRegistry(workspace, {
        configDir,
        excludes: [],
        authorize: () => { throw new Error('denied'); },
      }),
      /denied/,
    );
    assert.equal(fs.existsSync(projectFileOf(workspace, configDir)), false);
  });

  test('the host registry is byte-identical after self-init', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-registry-config-'));
    registryFor(configDir, {
      node: { ssh: 'u@h', tags: ['linux'] },
      other: { ssh: 'u@other' },
    });
    const hostsFile = path.join(configDir, 'hosts.json');
    const before = fs.readFileSync(hostsFile);
    const workspace = gitRepository('https://example.invalid/team/registry');
    const created = await createProjectFromRegistry(workspace, {
      configDir,
      hosts: ['node'],
      requires: ['linux'],
      excludes: ['tmp/'],
    });
    assert.deepEqual(created.hosts.map((host) => host.alias), ['node']);
    assert.equal(created.followsRegistry, false);
    assert.deepEqual(created.project.hosts, ['node']);
    assert.deepEqual(created.project.requires, ['linux']);
    assert.deepEqual(fs.readFileSync(hostsFile), before);
  });

  test('parallel creates produce exactly one winner', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-race-config-'));
    registryFor(configDir);
    const workspace = gitRepository('https://example.invalid/team/race');
    const results = await Promise.all([
      createProjectFromRegistry(workspace, { configDir, excludes: ['race/'] }),
      createProjectFromRegistry(workspace, { configDir, excludes: ['race/'] }),
    ]);
    assert.equal(results.filter((result) => result.created).length, 1);
    assert.equal(results.filter((result) => !result.created).length, 1);
    assert.equal(fs.existsSync(projectFileOf(workspace, configDir)), true);
  });

  test('a worktree resolves the same project file with a different workspaceId', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-worktree-config-'));
    registryFor(configDir);
    const main = gitRepository('https://example.invalid/team/worktree');
    execFileSync('git', ['-C', main, 'config', 'user.email', 'test@example.invalid']);
    execFileSync('git', ['-C', main, 'config', 'user.name', 'Test']);
    execFileSync('git', ['-C', main, 'commit', '-q', '--allow-empty', '-m', 'init']);
    const worktree = path.join(tmp, 'init-worktree-checkout');
    execFileSync('git', ['-C', main, 'worktree', 'add', '-q', '-b', 'w1', worktree]);

    const mainProject = await createProjectFromRegistry(main, { configDir, excludes: ['out/'] });
    const worktreeProject = await createProjectFromRegistry(worktree, { configDir });
    assert.equal(worktreeProject.created, false);
    assert.equal(worktreeProject.projectFile, mainProject.projectFile);
    assert.notEqual(worktreeProject.config.name, mainProject.config.name);
  });

  test('an origin rename is repaired by tug_init from the previous URL', async () => {
    const configDir = fs.mkdtempSync(path.join(tmp, 'init-rename-config-'));
    registryFor(configDir);
    const workspace = gitRepository('git@old.example.invalid:team/renamed.git');
    const original = await createProjectFromRegistry(workspace, {
      configDir,
      excludes: ['target/', '.direnv/'],
    });
    const originalConfig = loadConfig(workspace, { configDir });
    assert.deepEqual(originalConfig.excludes, ['target/', '.direnv/']);

    execFileSync('git', ['-C', workspace, 'remote', 'set-url', 'origin', 'https://new.example.invalid/team/renamed.git']);
    assert.throws(
      () => loadConfig(workspace, { configDir }),
      (error) => error.code === 'config-missing' && /tug_init/.test(error.details?.hint ?? ''),
    );

    const restored = await createProjectFromRegistry(workspace, {
      configDir,
      from: 'git@old.example.invalid:team/renamed.git',
    });
    assert.equal(restored.created, true);
    assert.deepEqual(restored.project.excludes, ['target/', '.direnv/']);
    assert.notEqual(restored.config.name, originalConfig.name);
    assert.equal(fs.existsSync(original.projectFile), true, 'the previous project is never moved or deleted');
    assert.equal(loadConfig(workspace, { configDir }).name, restored.config.name);
  });
});
