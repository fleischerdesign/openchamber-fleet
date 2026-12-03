import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, test } from 'node:test';
import { parseManifestJson } from '@openchamber/sdk/schemas';
import extensionPlugin from '../../extensions/openchamber/plugin/dist/plugin/index.js';

const root = path.resolve('extensions/openchamber');

describe('OpenChamber extension package', () => {
  test('manifest parses with the public SDK and covers every Tug tool', async () => {
    const manifest = JSON.parse(fs.readFileSync(path.join(root, 'package.json'), 'utf8'));
    assert.equal(manifest.name, '@fleischerdesign/tug-extension');
    assert.equal(JSON.parse(fs.readFileSync(path.join(root, 'plugin/package.json'), 'utf8')).name, '@fleischerdesign/tug-plugin');
    assert.equal(manifest.openchamber.id, 'tug');
    assert.equal(manifest.openchamber.id.startsWith('openchamber-builtin-'), false);
    const parsed = parseManifestJson(JSON.stringify(manifest));
    assert.equal(parsed.ok, true, parsed.ok ? undefined : `${parsed.code}: ${parsed.message}`);
    if (!parsed.ok) return;
    assert.equal(parsed.manifest.contributes.panel.id, 'tug');
    assert.equal(parsed.manifest.contributes.panel.name, 'Tug');
    assert.equal(parsed.manifest.contributes.panel.icon, 'server');
    assert.equal(parsed.manifest.engines.openchamber, '>=2.8.0');
    assert.deepEqual(parsed.manifest.contributes.tools.map((tool) => tool.match).sort(), [
      'tug_download',
      'tug_fetch',
      'tug_hosts',
      'tug_job_cancel',
      'tug_job_status',
      'tug_jobs',
      'tug_recover',
      'tug_run',
      'tug_status',
      'tug_sync',
      'tug_upload',
    ]);
    assert.equal(parsed.manifest.contributes.opencodePlugin, 'plugin');
    assert.equal(parsed.manifest.contributes.service.entry, 'service/main.js');
    assert.equal(parsed.manifest.contributes.statusSection.source.path, '/status-view');
  });

  test('ships built panel, service, supervisor and a loadable dependency-free OpenCode plugin', async () => {
    assert.ok(fs.statSync(path.join(root, 'panel/main.js')).size > 1000);
    assert.ok(fs.statSync(path.join(root, 'service/main.js')).size > 1000);
    assert.ok(fs.statSync(path.join(root, 'supervisor/main.js')).size > 1000);
    const stateDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-extension-state-'));
    process.env.TUG_STATE_DIR = stateDir;
    const tools = [];
    const cleanup = await extensionPlugin.setup({
      location: { directory: process.cwd() },
      tool: { transform: async (edit) => edit({ add: (tool) => tools.push(tool) }) },
      session: { get: async () => ({ location: { directory: process.cwd() } }), synthetic: async () => ({}) },
    });
    try {
      assert.equal(tools.length, 13);
      assert.equal(tools.some((tool) => tool.name === 'tug_exec'), false);
      assert.ok(tools.every((tool) => tool.output));
    } finally {
      await cleanup();
      delete process.env.TUG_STATE_DIR;
      fs.rmSync(stateDir, { recursive: true, force: true });
    }
  });
});
