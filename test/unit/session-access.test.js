import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import { mayAccessSession, sessionAccessCache, sessionParentId } from '../../dist/plugin/session-access.js';

function context(tree) {
  const calls = [];
  return {
    calls,
    ctx: {
      session: {
        get: async ({ sessionID }) => {
          calls.push(sessionID);
          if (!(sessionID in tree)) throw new Error(`unknown session ${sessionID}`);
          const value = tree[sessionID];
          if (value !== null && typeof value === 'object') return value;
          return { parentID: value };
        },
      },
    },
  };
}

describe('session job access', () => {
  test('the owner needs no lookup', async () => {
    const { ctx, calls } = context({});
    assert.equal(await mayAccessSession(ctx, 'ses_a', 'ses_a'), true);
    assert.deepEqual(calls, []);
  });

  test('a parent and a grandparent may access', async () => {
    const { ctx } = context({ ses_child: 'ses_parent', ses_parent: 'ses_root', ses_root: null });
    assert.equal(await mayAccessSession(ctx, 'ses_parent', 'ses_child'), true);
    assert.equal(await mayAccessSession(ctx, 'ses_root', 'ses_child'), true);
  });

  test('OpenChamber ownWork metadata grants ancestor access without a parentID', async () => {
    for (const kind of ['operator-child', 'workflow-agent']) {
      const { ctx } = context({
        ses_child: { parentID: null, metadata: { openchamber: { kind, parentID: 'ses_lead' } } },
        ses_lead: { parentID: null },
      });
      assert.equal(await mayAccessSession(ctx, 'ses_lead', 'ses_child'), true, kind);
    }
    assert.equal(sessionParentId({
      parentID: null,
      metadata: { openchamber: { kind: 'operator-child', parentID: 'ses_lead' } },
    }), 'ses_lead');
  });

  test('another kind, malformed metadata or a missing metadata parent denies', async () => {
    for (const metadata of [
      { openchamber: { kind: 'child', parentID: 'ses_lead' } },
      { openchamber: { kind: 'operator-child' } },
      { openchamber: { kind: 'workflow-agent', parentID: 42 } },
      { openchamber: 'ses_lead' },
      'ses_lead',
    ]) {
      const { ctx } = context({
        ses_child: { parentID: null, metadata },
        ses_lead: { parentID: null },
      });
      assert.equal(await mayAccessSession(ctx, 'ses_lead', 'ses_child'), false, JSON.stringify(metadata));
    }
    assert.equal(sessionParentId(undefined), undefined);
  });

  test('parentID takes precedence over OpenChamber metadata', async () => {
    const { ctx } = context({
      ses_child: {
        parentID: 'ses_direct',
        metadata: { openchamber: { kind: 'operator-child', parentID: 'ses_other' } },
      },
      ses_direct: { parentID: null },
      ses_other: { parentID: null },
    });
    assert.equal(await mayAccessSession(ctx, 'ses_direct', 'ses_child'), true);
    assert.equal(await mayAccessSession(ctx, 'ses_other', 'ses_child'), false);
    assert.equal(sessionParentId({
      parentID: 'ses_direct',
      metadata: { openchamber: { kind: 'operator-child', parentID: 'ses_other' } },
    }), 'ses_direct');
  });

  test('a sibling, a child and an unrelated session are denied', async () => {
    const { ctx } = context({ ses_child: 'ses_parent', ses_parent: null, ses_sibling: 'ses_parent' });
    assert.equal(await mayAccessSession(ctx, 'ses_sibling', 'ses_child'), false);
    assert.equal(await mayAccessSession(ctx, 'ses_child', 'ses_parent'), false);
    assert.equal(await mayAccessSession(ctx, 'ses_stranger', 'ses_child'), false);
  });

  test('a failed lookup and a missing parent deny', async () => {
    const { ctx } = context({ ses_child: null });
    assert.equal(await mayAccessSession(ctx, 'ses_lead', 'ses_child'), false);
    assert.equal(await mayAccessSession(ctx, 'ses_lead', 'ses_missing'), false);
  });

  test('a cycle is refused', async () => {
    const { ctx } = context({ ses_a: 'ses_b', ses_b: 'ses_a' });
    assert.equal(await mayAccessSession(ctx, 'ses_c', 'ses_a'), false);
  });

  test('a chain longer than the cap is refused', async () => {
    const tree = {};
    for (let index = 0; index < 20; index += 1) tree[`ses_${index}`] = `ses_${index + 1}`;
    tree.ses_20 = null;
    const { ctx } = context(tree);
    assert.equal(await mayAccessSession(ctx, 'ses_5', 'ses_0'), true);
    assert.equal(await mayAccessSession(ctx, 'ses_18', 'ses_0'), false);
  });

  test('the list cache resolves an owner once', async () => {
    const { ctx, calls } = context({ ses_child: 'ses_lead', ses_lead: null });
    const allowed = sessionAccessCache(ctx);
    assert.equal(await allowed('ses_lead', 'ses_child'), true);
    assert.equal(await allowed('ses_lead', 'ses_child'), true);
    assert.deepEqual(calls, ['ses_child']);
  });

  test('the list cache shares a common ancestor between owners', async () => {
    const { ctx, calls } = context({ ses_a: 'ses_mid', ses_b: 'ses_mid', ses_mid: 'ses_lead', ses_lead: null });
    const allowed = sessionAccessCache(ctx);
    assert.equal(await allowed('ses_lead', 'ses_a'), true);
    assert.equal(await allowed('ses_lead', 'ses_b'), true);
    assert.deepEqual(calls, ['ses_a', 'ses_mid', 'ses_b']);
  });
});
