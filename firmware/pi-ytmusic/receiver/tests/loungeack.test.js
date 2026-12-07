// loungeack.js: an unprompted send acknowledges the last message received, not one more.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { acknowledgeHonestly } from '../loungeack.js';

async function bindParams() {
  assert.equal(await acknowledgeHonestly({ logger: { warn() {}, info() {} } }), true);
  const dist = new URL('.', import.meta.resolve('yt-cast-receiver')).href;
  const { default: BindParams } = await import(new URL('lib/app/BindParams.js', dist).href);
  const p = new BindParams({ deviceId: 'd', screenName: 'n', screenApp: 'ytcr', theme: 'm', brand: 'b', model: 'm' });
  Object.assign(p, { loungeIdToken: 't', SID: 's', gsessionid: 'g' });
  return p;
}

const aid = (query) => Number(new URLSearchParams(query).get('AID'));

test('reports nobody asked for all acknowledge the last message received', async () => {
  const p = await bindParams();
  p.updateWithMessage({ name: 'seekTo', AID: 19, payload: {} });
  assert.equal(aid(p.toQueryString('sendMessage', null)), 19);
  assert.equal(aid(p.toQueryString('sendMessage', null)), 19, 'not 20: message 20 has not arrived');
  assert.equal(aid(p.toQueryString('sendMessage', null)), 19);
  p.updateWithMessage({ name: 'getNowPlaying', AID: 20, payload: {} });
  assert.equal(aid(p.toQueryString('sendMessage', 20)), 20, 'a reply names the message it answers');
  assert.equal(aid(p.toQueryString('sendMessage', null)), 20);
});

test('wrapping twice wraps once', async () => {
  await bindParams();
  assert.equal(await acknowledgeHonestly({ logger: { warn() {} } }), true);
  const dist = new URL('.', import.meta.resolve('yt-cast-receiver')).href;
  const { default: BindParams } = await import(new URL('lib/app/BindParams.js', dist).href);
  assert.equal(BindParams.prototype.toQueryString.honestAck, true);
});
