import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import { PanelRequestError, panelLoadNotice, panelProjectNotice } from '../../dist/panel-notice.js';

describe('panel project notice', () => {
  test('a missing project offers tug init or saving the form', () => {
    assert.deepEqual(panelProjectNotice(true), {
      message: 'No Tug project yet. Run `tug init` in the project, or save this form to create it here.',
      tone: 'warning',
    });
    assert.equal(panelProjectNotice(false), null);
    assert.equal(panelProjectNotice(undefined), null);
  });

  test('only the explicit config-missing code is treated as a first run', () => {
    assert.match(
      panelLoadNotice(new PanelRequestError('no project file', 'config-missing'))?.message ?? '',
      /tug init/,
    );
    assert.equal(panelLoadNotice(new PanelRequestError('workspace root not found', 'config-invalid')), null);
    assert.equal(panelLoadNotice(new Error('workspace root not found')), null);
  });
});
