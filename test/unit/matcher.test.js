import assert from 'node:assert/strict';
import fs from 'node:fs';
import { describe, test } from 'node:test';
import {
  MATCHER_VERSION,
  compileMatcherAst,
  matcherDigestOf,
  matcherEnvelopeJson,
  matchesWithAncestors,
  parseMatcherAst,
} from '../../dist/protocol/matcher.js';

const fixture = JSON.parse(fs.readFileSync(
  new URL('../../protocol/fixtures/matcher.json', import.meta.url),
  'utf8',
));

/**
 * Test-only mirror of the agent's `compile_pattern`. Production code never compiles patterns on
 * the controller; this exists so the normative fixture can drive the evaluator without a binary.
 * The differential test compares the real agent's AST and the same evaluator.
 */
function fixtureAst(patterns) {
  return {
    version: MATCHER_VERSION,
    patterns: patterns.map((pattern) => {
      const anchored = pattern.startsWith('/');
      const dirOnly = pattern.endsWith('/');
      const body = pattern.replace(/^\/+/, '').replace(/\/+$/, '');
      return {
        anchored,
        dirOnly,
        hasSlash: body.includes('/'),
        segments: body.split('/').map((segment) => (segment === '**'
          ? { kind: 'any-depth' }
          : { kind: 'glob', glob: segment })),
      };
    }),
  };
}

describe('portable matcher fixture', () => {
  for (const matcherCase of fixture.cases) {
    test(matcherCase.name, () => {
      const ast = fixtureAst(matcherCase.patterns);
      const matcher = compileMatcherAst(ast);
      for (const entry of matcherCase.paths) {
        assert.equal(
          matcher.matches(entry.path, entry.isDir),
          entry.excluded,
          `${entry.path} isDir=${entry.isDir}`,
        );
      }
    });
  }

  test('directory glob matches the directory itself', () => {
    const ast = fixtureAst(['build/**']);
    assert.equal(matchesWithAncestors(ast.patterns, 'build', true), true);
    assert.equal(matchesWithAncestors(ast.patterns, 'build/x', false), true);
    assert.equal(matchesWithAncestors(ast.patterns, 'buildx', true), false);
  });

  test('question mark consumes one Unicode scalar value', () => {
    const ast = fixtureAst(['?.txt']);
    assert.equal(matchesWithAncestors(ast.patterns, '😀.txt', false), true);
    assert.equal(matchesWithAncestors(ast.patterns, 'ab.txt', false), false);
  });

  test('empty path never matches', () => {
    const ast = fixtureAst(['**', '*.log', '**/tmp/']);
    assert.equal(matchesWithAncestors(ast.patterns, '', false), false);
    assert.equal(matchesWithAncestors(ast.patterns, '', true), false);
  });

  test('canonical envelope and digest', () => {
    const ast = fixtureAst(['build/**', '/dist']);
    assert.equal(
      matcherEnvelopeJson(ast),
      '{"version":1,"patterns":[{"anchored":false,"dirOnly":false,"hasSlash":true,"segments":[{"kind":"glob","glob":"build"},{"kind":"any-depth"}]},{"anchored":true,"dirOnly":false,"hasSlash":false,"segments":[{"kind":"glob","glob":"dist"}]}]}',
    );
    assert.match(matcherDigestOf(ast), /^sha256:[0-9a-f]{64}$/);
  });

  test('rejects a malformed agent AST', () => {
    assert.throws(() => parseMatcherAst({ version: 2, patterns: [] }), (error) => error.code === 'INVALID_REQUEST');
    assert.throws(() => parseMatcherAst({ version: 1, patterns: [{ anchored: false }] }), (error) => error.code === 'INVALID_REQUEST');
    assert.throws(
      () => parseMatcherAst({ version: 1, patterns: [{ anchored: false, dirOnly: false, hasSlash: false, segments: [{ kind: 'regex' }] }] }),
      (error) => error.code === 'INVALID_REQUEST',
    );
  });
});
