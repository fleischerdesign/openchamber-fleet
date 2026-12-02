import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, before, describe, test } from 'node:test';
import { acquireClaim } from '../../dist/protocol/claim.js';
import { compileMatcherDigest } from '../../dist/protocol/operations.js';
import {
  compileMatcherAst,
  matcherDigestOf,
  parseMatcherAst,
} from '../../dist/protocol/matcher.js';
import { connectProcess, openWorkspace } from '../../dist/protocol/operations.js';

const binary = process.env.FLEET_AGENT_BIN ?? path.resolve('agent/target/debug/fleet-agent');
const available = fs.existsSync(binary);
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-matcher-'));
const state = path.join(base, 'state');
process.env.FLEET_AGENT_STATE_DIR = state;
fs.mkdirSync(state, { recursive: true });

let client;

before(async () => {
  if (!available) return;
  client = await connectProcess(binary);
});

after(async () => {
  client?.close();
  fs.rmSync(base, { recursive: true, force: true });
});

function rng(seed) {
  let value = seed >>> 0;
  return () => {
    value = (value + 0x6d2b79f5) >>> 0;
    let result = value;
    result = Math.imul(result ^ (result >>> 15), result | 1);
    result ^= result + Math.imul(result ^ (result >>> 7), result | 61);
    return ((result ^ (result >>> 14)) >>> 0) / 0x100000000;
  };
}

describe('agent matcher is the controller oracle', { skip: !available && `agent binary not built at ${binary}` }, () => {
  test('policy.compile returns the canonical AST and digest', async () => {
    const compiled = await client.request('policy.compile', { excludes: ['build/**', '/dist', '*.log'] });
    const ast = parseMatcherAst(compiled.ast);
    assert.equal(ast.version, 1);
    assert.equal(compiled.matcherDigest, matcherDigestOf(ast));
    // JSON object key order is not semantic on the wire; the digest's canonical order is
    // documented separately and checked by matcherDigestOf above.
    assert.deepEqual(compiled.ast.patterns, [
      {
        anchored: false,
        dirOnly: false,
        hasSlash: true,
        segments: [{ kind: 'glob', glob: 'build' }, { kind: 'any-depth' }],
      },
      { anchored: true, dirOnly: false, hasSlash: false, segments: [{ kind: 'glob', glob: 'dist' }] },
      { anchored: false, dirOnly: false, hasSlash: false, segments: [{ kind: 'glob', glob: '*.log' }] },
    ]);
  });

  test('policy.compile and policy.classify enforce describe bounds', async () => {
    await assert.rejects(
      client.request('policy.compile', { excludes: ['..'] }),
      (error) => error.code === 'INVALID_REQUEST',
    );
    await assert.rejects(
      client.request('policy.compile', { excludes: ['x'.repeat(4097)] }),
      (error) => error.code === 'INVALID_REQUEST',
    );
    await assert.rejects(
      client.request('policy.compile', { excludes: [Array(65).fill('a').join('/')] }),
      (error) => error.code === 'INVALID_REQUEST',
    );
    await assert.rejects(
      client.request('policy.compile', { excludes: Array(4097).fill('a') }),
      (error) => error.code === 'INVALID_REQUEST',
    );

    const compiled = await client.request('policy.compile', { excludes: ['*.log'] });
    await assert.rejects(
      client.request('policy.classify', {
        excludes: ['*.log'],
        matcherDigest: `sha256:${'0'.repeat(64)}`,
        entries: [{ path: 'a.log', isDir: false }],
      }),
      (error) => error.code === 'POLICY_MISMATCH',
    );
    await assert.rejects(
      client.request('policy.classify', {
        excludes: ['*.log'],
        matcherDigest: compiled.matcherDigest,
        entries: Array.from({ length: 10001 }, (_, index) => ({ path: `p${index}`, isDir: false })),
      }),
      (error) => error.code === 'INVALID_REQUEST',
    );
    await assert.rejects(
      client.request('policy.classify', {
        excludes: ['*.log'],
        matcherDigest: compiled.matcherDigest,
        entries: [{ path: 'x'.repeat(4097), isDir: false }],
      }),
      (error) => error.code === 'INVALID_REQUEST',
    );
  });

  test('seeded random patterns agree between the TS evaluator and policy.classify', async () => {
    const random = rng(0x5eed1234);
    const patternNames = ['build', 'dist', 'tmp', 'src', 'result', 'a', 'b', '*.log', 'x*', '?', 'é', '資料', '[ab]', '**'];
    const pathNames = ['build', 'dist', 'tmp', 'src', 'x', 'y', 'results.ts', 'app.log', 'é', '資料', '[ab]', 'a b', 'build.log', 'tmp.txt'];

    for (let round = 0; round < 40; round += 1) {
      const count = 1 + Math.floor(random() * 3);
      const parts = [];
      for (let index = 0; index < count; index += 1) {
        parts.push(patternNames[Math.floor(random() * patternNames.length)]);
      }
      let pattern = parts.join('/');
      if (random() < 0.25) pattern = `/${pattern}`;
      if (random() < 0.25) pattern = `${pattern}/`;
      const excludes = [pattern];
      const compiled = await client.request('policy.compile', { excludes });
      const ast = parseMatcherAst(compiled.ast);
      const matcher = compileMatcherAst(ast);
      assert.equal(compiled.matcherDigest, matcherDigestOf(ast), `round ${round}: ${pattern}`);

      const entries = [];
      for (let index = 0; index < 120; index += 1) {
        if (random() < 0.05) {
          entries.push({ path: '', isDir: random() < 0.5 });
          continue;
        }
        const depth = Math.floor(random() * 4);
        const segments = [];
        for (let part = 0; part < depth; part += 1) {
          segments.push(pathNames[Math.floor(random() * pathNames.length)]);
        }
        const joined = segments.join('/');
        const candidate = random() < 0.1 ? `/${joined}` : joined;
        entries.push({ path: candidate, isDir: random() < 0.5 });
      }
      const classified = await client.request('policy.classify', {
        excludes,
        matcherDigest: compiled.matcherDigest,
        entries,
      });
      assert.equal(classified.excluded.length, entries.length);
      for (let index = 0; index < entries.length; index += 1) {
        const entry = entries[index];
        assert.equal(
          classified.excluded[index],
          matcher.matches(entry.path, entry.isDir),
          `round ${round}, pattern ${pattern}, path ${JSON.stringify(entry.path)} isDir=${entry.isDir}`,
        );
      }
    }
  });

  test('sync.begin rejects a mismatched matcher digest before a journal', async () => {
    const workspaceId = `matcher-begin-${process.pid}`;
    const root = path.join(base, 'roots', workspaceId);
    await openWorkspace(client, workspaceId, root, true);
    const claim = await acquireClaim(client, {
      workspaceId,
      root,
      operationId: 'matcher-begin',
      createDerived: false,
      excludes: [],
      matcherDigest: await compileMatcherDigest(client, []),
    });
    try {
      const compiled = await client.request('policy.compile', { excludes: ['build/**'] });
      await assert.rejects(
        client.request('sync.begin', {
          workspaceId,
          claimId: claim.id,
          baseGeneration: claim.generation,
          policy: { excludes: ['build/**'] },
          matcherDigest: `sha256:${'1'.repeat(64)}`,
        }),
        (error) => error.code === 'POLICY_MISMATCH',
      );
      assert.equal(fs.existsSync(path.join(state, workspaceId, 'journal.json')), false);
      assert.equal(typeof compiled.matcherDigest, 'string');
    } finally {
      await claim.release();
    }
  });

  test('streamed entries under a verified digest are rejected, not filtered', async () => {
    const workspaceId = `matcher-stream-${process.pid}`;
    const root = path.join(base, 'roots', workspaceId);
    const compiled = await client.request('policy.compile', { excludes: ['build/**'] });
    const begin = await client.request('sync.previewBegin', {
      workspaceId,
      root,
      policy: { excludes: ['build/**'] },
      matcherDigest: compiled.matcherDigest,
    });
    try {
      await assert.rejects(
        client.request('sync.previewEntries', {
          txnId: begin.txnId,
          entries: [{ path: 'build', type: 'dir', mode: '0755', size: 0, mtimeMs: 0 }],
        }),
        (error) => error.code === 'INVALID_REQUEST',
      );
      await assert.rejects(
        client.request('sync.previewEntries', {
          txnId: begin.txnId,
          entries: [{ path: 'build/x', type: 'file', mode: '0644', size: 1, mtimeMs: 0, digest: `sha256:${'2'.repeat(64)}` }],
        }),
        (error) => error.code === 'INVALID_REQUEST',
      );
    } finally {
      await client.request('sync.previewEnd', { txnId: begin.txnId });
    }
  });
});
