// screenidentity.js: screen.json overrides what the Lounge screen reports.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { applyIdentity, readScreenIdentity } from '../screenidentity.js';

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'screen-'));

test('no file is no override, and a file that is not an object is refused', async () => {
  assert.equal(await readScreenIdentity(path.join(dir, 'missing.json')), null);
  fs.writeFileSync(path.join(dir, 'bad.json'), '[1,2]');
  await assert.rejects(readScreenIdentity(path.join(dir, 'bad.json')), /JSON object/);
});

test('deviceInfo is merged, capabilities and app replaced', async () => {
  fs.writeFileSync(path.join(dir, 'screen.json'),
    JSON.stringify({ deviceInfo: { os: 'Android', year: 2023 }, capabilities: 'dsp,vsp' }));
  const identity = await readScreenIdentity(path.join(dir, 'screen.json'));
  const params = { deviceInfo: { brand: 'Generic', os: 'Windows', year: 0 }, capabilities: 'dsp,mic,dpa,ntb', app: 'ytcr' };
  applyIdentity(params, identity);
  assert.deepEqual(params, { deviceInfo: { brand: 'Generic', os: 'Android', year: 2023 }, capabilities: 'dsp,vsp', app: 'ytcr' });
});
