import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, test } from 'node:test';
import { manifestDigest, scanWorkspace } from '../../dist/v1/workspace.js';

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
