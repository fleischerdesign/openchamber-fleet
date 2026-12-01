import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import { PanelRequestError, panelLoadNotice } from '../../dist/panel-notice.js';

describe('panel configuration notice', () => {
  test('a missing project shows the fleet init hint instead of an error', () => {
    const notice = panelLoadNotice(new PanelRequestError(
      'no Fleet project configuration at /tmp/x/workspaces/y.json (run `fleet init` in the project to create it)',
      'config-missing',
    ));
    assert.deepEqual(notice, {
      message: 'No Fleet project yet. Run `fleet init` in the project, then reload.',
      tone: 'warning',
    });
  });

  test('the service not-found branch still reaches the same notice', () => {
    assert.match(panelLoadNotice(new Error('route not found'))?.message ?? '', /fleet init/);
  });

  test('other configuration errors keep the generic error path', () => {
    assert.equal(panelLoadNotice(new PanelRequestError('bad excludes', 'config-invalid')), null);
    assert.equal(panelLoadNotice(new Error('something else')), null);
  });
});
