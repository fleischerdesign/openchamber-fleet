import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, test } from 'node:test';
import { manifestDigest, scanWorkspace } from '../../dist/protocol/workspace.js';

const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-workspace-unit-'));
process.on('exit', () => fs.rmSync(base, { recursive: true, force: true }));

function entry(entryPath, type = 'file') {
  return {
    path: entryPath,
    type,
    mode: type === 'dir' ? '0755' : '0644',
    size: type === 'file' ? 1 : 0,
    mtimeMs: 1,
    ...(type === 'file' ? { digest: 'sha256:' + '1'.repeat(64) } : {}),
  };
}

describe('manifest digest order', () => {
  test('hashes by path bytes, matching the agent, without mutating input', () => {
    const scanOrder = [entry('a', 'dir'), entry('a/x'), entry('a.txt')];
    const agentOrder = [entry('a', 'dir'), entry('a.txt'), entry('a/x')];
    assert.equal(manifestDigest(scanOrder), manifestDigest(agentOrder));
    assert.deepEqual(scanOrder.map((value) => value.path), ['a', 'a/x', 'a.txt']);
  });

  test('scan digest uses the same order for a directory and a prefix sibling', async () => {
    const source = path.join(base, 'tree');
    fs.mkdirSync(path.join(source, 'a'), { recursive: true });
    fs.writeFileSync(path.join(source, 'a', 'x'), 'x');
    fs.writeFileSync(path.join(source, 'a.txt'), 'x');
    const scanned = await scanWorkspace(source, { matches: () => false });
    const agentOrder = [...scanned.entries].sort((left, right) =>
      Buffer.compare(Buffer.from(left.path, 'utf8'), Buffer.from(right.path, 'utf8')));
    assert.equal(scanned.digest, manifestDigest(agentOrder));
    assert.deepEqual(scanned.entries.map((value) => value.path), ['a', 'a/x', 'a.txt']);
  });
});

describe('identity mode', () => {
  test('drops setuid, setgid and sticky bits and counts the entries that carried them', async () => {
    const source = path.join(base, 'modes');
    fs.mkdirSync(path.join(source, 'private'), { recursive: true });
    fs.writeFileSync(path.join(source, 'private', 'key'), 'k');
    fs.writeFileSync(path.join(source, 'exec'), '#!/bin/sh\n');
    fs.writeFileSync(path.join(source, 'plain'), 'p');
    fs.chmodSync(path.join(source, 'private'), 0o700);
    fs.chmodSync(path.join(source, 'private', 'key'), 0o600);
    fs.chmodSync(path.join(source, 'plain'), 0o644);
    // A sandbox may refuse setuid and setgid, or accept the chmod and silently drop the bit.
    // Sticky is enough to exercise the mask; only a bit that survives on disk counts.
    let specialMode = null;
    for (const mode of [0o4755, 0o2755, 0o1755]) {
      try {
        fs.chmodSync(path.join(source, 'exec'), mode);
      } catch (error) {
        if (error.code !== 'EPERM') throw error;
        continue;
      }
      const actual = fs.statSync(path.join(source, 'exec')).mode & 0o7000;
      if (actual !== 0) {
        specialMode = actual;
        break;
      }
    }
    assert.notEqual(specialMode, null, 'no special permission bit can be set here');

    const scanned = await scanWorkspace(source, { matches: () => false });
    const modes = Object.fromEntries(scanned.entries.map((value) => [value.path, value.mode]));
    assert.equal(modes.private, '0700');
    assert.equal(modes['private/key'], '0600');
    assert.equal(modes.plain, '0644');
    assert.equal(modes.exec, '0755');
    assert.equal(scanned.specialModeCount, 1);
    assert.equal(scanned.source.specialModeBits.count, 1);
    assert.deepEqual(scanned.source.specialModeBits.sample, ['exec']);
  });
});

describe('scan source report', () => {
  test('samples FIFOs and non-UTF-8 names without failing the scan', async () => {
    const source = path.join(base, 'report');
    fs.mkdirSync(source);
    execFileSync('mkfifo', [path.join(source, 'pipe')]);
    const invalidName = Buffer.from([0xff, 0xfe]);
    fs.writeFileSync(Buffer.concat([Buffer.from(source + path.sep), invalidName]), 'x');
    // U+FFFD is a valid UTF-8 character; a name that contains it must not be mistaken for a
    // non-UTF-8 name.
    const replacement = 'replacement-\uFFFD.txt';
    fs.writeFileSync(path.join(source, replacement), 'r');

    const scanned = await scanWorkspace(source, { matches: () => false });
    assert.equal(scanned.source.unrepresentable.count, 2);
    assert.deepEqual(
      scanned.source.unrepresentable.sample,
      [
        { path: 'pipe', kind: 'fifo' },
        { path: `hex:${invalidName.toString('hex')}`, kind: 'non-utf8' },
      ],
      'samples are sorted by raw path bytes',
    );
    assert.equal(scanned.entries.some((entry) => entry.path === replacement), true);
    assert.equal(scanned.entries.some((entry) => entry.path === 'pipe'), false);
  });
});
