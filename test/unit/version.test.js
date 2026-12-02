import assert from 'node:assert/strict';
import fs from 'node:fs';
import { test } from 'node:test';
import { FLEET_VERSION } from '../../dist/version.js';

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
  assert.equal(FLEET_VERSION, versionOf('../../package.json'));
  assert.equal(FLEET_VERSION, versionOf('../../extensions/openchamber/package.json'));
});

test('every shipped manifest and the protocol example carry the same version', () => {
  assert.equal(FLEET_VERSION, tomlVersionOf('../../agent/Cargo.toml'));
  assert.equal(FLEET_VERSION, tomlVersionOf('../../transport/Cargo.toml'));

  const lock = JSON.parse(fs.readFileSync(new URL('../../package-lock.json', import.meta.url), 'utf8'));
  assert.equal(lock.version, FLEET_VERSION);
  assert.equal(lock.packages[''].version, FLEET_VERSION);

  // The normative handshake example must not advertise a version the release does not ship.
  const spec = fs.readFileSync(new URL('../../protocol/SPEC.md', import.meta.url), 'utf8');
  assert.ok(
    spec.includes(`"agent":{"version":"${FLEET_VERSION}"`),
    `protocol/SPEC.md does not show agent version ${FLEET_VERSION}`,
  );
});
