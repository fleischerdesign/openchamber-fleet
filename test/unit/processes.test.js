import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, describe, test } from 'node:test';
import {
  PROCESS_SCAN_SCRIPT,
  inspectProcesses,
  joinProcessScan,
  parseProcessScan,
  replicaIdForPath,
} from '../../dist/processes.js';

const base = fs.mkdtempSync(path.join(os.tmpdir(), 'tug-processes-'));
after(() => fs.rmSync(base, { recursive: true, force: true }));

function scan(records, extra = '') {
  return `${records.map(([pid, recordPath]) => `${pid}\0${recordPath}\0`).join('')}${extra}`;
}

describe('process path mapping', () => {
  test('maps replica 0 and derived replicas at path boundaries', () => {
    assert.equal(replicaIdForPath('/srv/app', '/srv/app'), 0);
    assert.equal(replicaIdForPath('/srv/app', '/srv/app/src/main.rs'), 0);
    assert.equal(replicaIdForPath('/srv/app/', '/srv/app/src/main.rs'), 0);
    assert.equal(replicaIdForPath('/srv/app', '/srv/app.tug/replicas/3/src/main.rs'), 3);
    assert.equal(replicaIdForPath('/srv/app', '/srv/app.tug/replicas/3'), 3);
    assert.equal(replicaIdForPath('/srv/app', '/srv/app-old/src'), null);
    assert.equal(replicaIdForPath('/srv/app', '/srv/app.tug/blobs/ab/cd'), null);
    assert.equal(replicaIdForPath('/srv/app', '/srv/app.tug/replicas/next'), null);
    assert.equal(replicaIdForPath('/srv/app', '/srv/other'), null);
  });
});

describe('process scan parsing', () => {
  test('reads pid/path pairs, the unavailable marker and malformed tokens', () => {
    const stdout = `41\0/srv/app\0` + `42\0/srv/app/f\0` + `truncated\0\0` + `nonsense\0x\0`;
    const parsed = parseProcessScan(stdout);
    assert.equal(parsed.available, true);
    assert.equal(parsed.truncated, true);
    assert.deepEqual(parsed.records, [
      { pid: 41, path: '/srv/app' },
      { pid: 42, path: '/srv/app/f' },
    ]);
  });

  test('reports an unavailable scan instead of an empty one', () => {
    const parsed = parseProcessScan(`unavailable\0no-proc\0`);
    assert.equal(parsed.available, false);
    assert.equal(parsed.reason, 'no-proc');
    assert.deepEqual(parsed.records, []);
    assert.deepEqual(parseProcessScan(''), { available: true, reason: null, truncated: false, records: [] });
    assert.deepEqual(parseProcessScan('41\0'), { available: true, reason: null, truncated: false, records: [] });
  });
});

describe('process scan join', () => {
  test('classifies a FREE replica as unclaimed and keeps one row per pid and replica', () => {
    const scanValue = parseProcessScan(scan([
      [10, '/srv/app/src/main.rs'],
      [10, '/srv/app/src/other.rs'],
      [11, '/srv/app.tug/replicas/2/data'],
      [12, '/srv/app.tug/replicas/9/ghost'],
      [13, '/somewhere/else'],
    ]));
    const report = joinProcessScan('/srv/app', scanValue, [
      { replicaId: 0, state: 'FREE' },
      { replicaId: 2, state: 'HELD' },
    ]);
    assert.equal(report.available, true);
    assert.equal(report.scanned, 4);
    assert.deepEqual(report.unclaimed, [
      { pid: 10, replicaId: 0, state: 'FREE', path: '/srv/app/src/main.rs' },
    ]);
    assert.deepEqual(report.claimed, [
      { pid: 11, replicaId: 2, state: 'HELD', path: '/srv/app.tug/replicas/2/data' },
    ]);
    assert.deepEqual(report.stale, []);
    assert.deepEqual(report.unknown, [
      { pid: 12, replicaId: 9, state: null, path: '/srv/app.tug/replicas/9/ghost' },
      { pid: 13, replicaId: null, state: null, path: '/somewhere/else' },
    ]);
  });

  test('keeps a STALE replica separate from unclaimed', () => {
    const scanValue = parseProcessScan(scan([[20, '/srv/app.tug/replicas/1/x']]));
    const report = joinProcessScan('/srv/app', scanValue, [{ replicaId: 1, state: 'STALE' }]);
    assert.deepEqual(report.unclaimed, []);
    assert.equal(report.stale.length, 1);
  });
});

describe('fixed scan script', () => {
  test('matches cwd and fd paths under the root and its replica namespace', () => {
    const real = fs.realpathSync(base);
    const proc = path.join(real, 'proc');
    const root = path.join(real, 'app');
    fs.mkdirSync(path.join(root, 'sub'), { recursive: true });
    fs.mkdirSync(path.join(real, 'app.tug', 'replicas', '2'), { recursive: true });
    fs.writeFileSync(path.join(real, 'app.tug', 'replicas', '2', 'held.txt'), 'x\n');
    fs.mkdirSync(path.join(proc, '101', 'fd'), { recursive: true });
    fs.mkdirSync(path.join(proc, '202', 'fd'), { recursive: true });
    fs.symlinkSync(path.join(root, 'sub'), path.join(proc, '101', 'cwd'));
    fs.symlinkSync(path.join(root, 'sub'), path.join(proc, '202', 'cwd'));
    fs.symlinkSync(path.join(real, 'app.tug', 'replicas', '2', 'held.txt'), path.join(proc, '202', 'fd', '7'));
    fs.writeFileSync(path.join(real, 'outside.txt'), 'x\n');
    fs.symlinkSync(path.join(real, 'outside.txt'), path.join(proc, '101', 'fd', '3'));

    const stdout = execFileSync('sh', ['-c', PROCESS_SCAN_SCRIPT, 'tug-process-scan', root, proc], {
      encoding: 'utf8',
      maxBuffer: 10 * 1024 * 1024,
    });
    const parsed = parseProcessScan(stdout);
    assert.equal(parsed.available, true);
    assert.deepEqual(
      parsed.records.map((record) => [record.pid, record.path]).sort(),
      [
        [101, path.join(root, 'sub')],
        [202, path.join(real, 'app.tug', 'replicas', '2', 'held.txt')],
        [202, path.join(root, 'sub')],
      ],
    );
  });

  test('reports unavailable when the proc root is missing', () => {
    const stdout = execFileSync('sh', ['-c', PROCESS_SCAN_SCRIPT, 'tug-process-scan', '/srv/app', path.join(base, 'no-proc')], { encoding: 'utf8' });
    const parsed = parseProcessScan(stdout);
    assert.equal(parsed.available, false);
    assert.equal(parsed.reason, 'no-proc');
  });
});

describe('process inspection availability', () => {
  test('reports unavailable when the host does not allow scratch, without a request', async () => {
    let requested = false;
    const report = await inspectProcesses({
      request: async () => { requested = true; throw new Error('unexpected'); },
      close() {},
    }, {
      workspaceId: 'workspace',
      host: { alias: 'box', transport: { kind: 'ssh', ssh: 'u@box', port: 22 }, root: '/replica', tags: [], allow: ['workspace'], maxReplicas: 4, replicaIdleHours: 168 },
      root: '/replica',
      seed: base,
    });
    assert.equal(report.available, false);
    assert.match(report.reason, /does not allow scratch/);
    assert.equal(requested, false);
  });
});
