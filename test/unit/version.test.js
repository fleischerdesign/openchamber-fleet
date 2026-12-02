import assert from 'node:assert/strict';
import fs from 'node:fs';
import { test } from 'node:test';
import { TUG_VERSION } from '../../dist/version.js';

function versionOf(relative) {
  const value = JSON.parse(fs.readFileSync(new URL(relative, import.meta.url), 'utf8'));
  return value.version;
}

function tomlVersionOf(relative) {
  const text = fs.readFileSync(new URL(relative, import.meta.url), 'utf8');
  const match = /^version = "([^"]+)"$/m.exec(text);
  assert.ok(match, `no package version in ${relative}`);
  return match[1];
}

test('the handshake version matches the package and the extension manifest', () => {
  const rootPackage = JSON.parse(fs.readFileSync(new URL('../../package.json', import.meta.url), 'utf8'));
  const extensionPackage = JSON.parse(fs.readFileSync(new URL('../../extensions/openchamber/package.json', import.meta.url), 'utf8'));
  assert.equal(rootPackage.name, '@fleischerdesign/tug');
  assert.equal(extensionPackage.name, '@fleischerdesign/tug-extension');
  assert.equal(TUG_VERSION, versionOf('../../package.json'));
  assert.equal(TUG_VERSION, versionOf('../../extensions/openchamber/package.json'));
});

test('every shipped manifest and the protocol example carry the same version', () => {
  assert.equal(TUG_VERSION, tomlVersionOf('../../agent/Cargo.toml'));
  assert.equal(TUG_VERSION, tomlVersionOf('../../transport/Cargo.toml'));

  const lock = JSON.parse(fs.readFileSync(new URL('../../package-lock.json', import.meta.url), 'utf8'));
  assert.equal(lock.name, '@fleischerdesign/tug');
  assert.equal(lock.version, TUG_VERSION);
  assert.equal(lock.packages[''].version, TUG_VERSION);

  // The normative handshake example must not advertise a version the release does not ship.
  const spec = fs.readFileSync(new URL('../../protocol/SPEC.md', import.meta.url), 'utf8');
  assert.ok(
    spec.includes(`"agent":{"version":"${TUG_VERSION}"`),
    `protocol/SPEC.md does not show agent version ${TUG_VERSION}`,
  );

  const handshake = JSON.parse(
    fs.readFileSync(new URL('../../protocol/fixtures/handshake.json', import.meta.url), 'utf8'),
  );
  const client = handshake.cases[0].frames[0].send.params.client;
  assert.equal(client.name, 'tug');
  assert.equal(client.version, TUG_VERSION);

  const release = fs.readFileSync(new URL('../../.github/workflows/release.yml', import.meta.url), 'utf8');
  assert.ok(release.includes('tug-extension-${version}.zip'));
  assert.ok(release.includes('npm pack --pack-destination release'));
});
