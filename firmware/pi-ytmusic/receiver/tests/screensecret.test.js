// screensecret.js: every Lounge request carries the screen's secret, and a stored screen
// without one is replaced.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { ScreenSecrets, rememberScreen, secretFetch, sendScreenSecrets, withScreenSecret } from '../screensecret.js';

const quiet = { warn() {}, info() {} };
const URLS = {
  GENERATE_SCREEN_ID: 'https://www.youtube.com/api/lounge/pairing/generate_screen_id?enable_screen_id_secret_generation=true',
  GET_LOUNGE_TOKEN_BATCH: 'https://www.youtube.com/api/lounge/pairing/get_lounge_token_batch',
  REGISTER_PAIRING_CODE: 'https://www.youtube.com/api/lounge/pairing/register_pairing_code',
  GET_PAIRING_CODE: 'https://www.youtube.com/api/lounge/pairing/get_pairing_code?ctx=pair',
};

/** A fetch that records its calls and answers `generate_screen_id` with `generated`. */
function fakeFetch(generated) {
  const calls = [];
  const fetch = async (url, init) => {
    calls.push({ url, init });
    if (url.startsWith(URLS.GENERATE_SCREEN_ID.split('?')[0])) {
      return new Response(generated, { status: 200 });
    }
    return new Response('{}', { status: 200 });
  };
  return { fetch, calls };
}

async function bindParams(secrets) {
  const dist = new URL('.', import.meta.resolve('yt-cast-receiver')).href;
  const { default: BindParams } = await import(new URL('lib/app/BindParams.js', dist).href);
  const p = new BindParams({ deviceId: 'd', screenName: 'n', screenApp: 'ytcr', theme: 'm', brand: 'b', model: 'm' });
  p.updateWithLoungeToken = rememberScreen(BindParams.prototype.updateWithLoungeToken, secrets);
  p.toQueryString = withScreenSecret(BindParams.prototype.toQueryString);
  return p;
}

test('a generated screen reaches the library as its bare id, and its secret is kept', async () => {
  const secrets = new ScreenSecrets();
  const { fetch } = fakeFetch(JSON.stringify({ screenId: 'scr1', screenIdSecret: 'sec1' }));
  const wrapped = secretFetch(fetch, { urls: URLS, secrets, logger: quiet });
  const response = await wrapped(URLS.GENERATE_SCREEN_ID);
  assert.equal(await response.text(), 'scr1');
  assert.equal(secrets.get('scr1'), 'sec1');
});

test('a stored screen without a secret gets no lounge token, so the library makes a new one', async () => {
  const secrets = new ScreenSecrets();
  secrets.set('known', 'sec');
  const { fetch, calls } = fakeFetch('');
  const wrapped = secretFetch(fetch, { urls: URLS, secrets, logger: quiet });
  await assert.rejects(wrapped(URLS.GET_LOUNGE_TOKEN_BATCH,
    { method: 'POST', body: new URLSearchParams({ screen_ids: 'stored-before-secrets' }) }), TypeError);
  await wrapped(URLS.GET_LOUNGE_TOKEN_BATCH, { method: 'POST', body: new URLSearchParams({ screen_ids: 'known' }) });
  assert.equal(calls.length, 1, 'only the screen with a secret reached YouTube');
});

test('a screen YouTube generated without a secret is not refused again, so nothing loops', async () => {
  const secrets = new ScreenSecrets();
  const { fetch } = fakeFetch('bare-id');
  const wrapped = secretFetch(fetch, { urls: URLS, secrets, logger: quiet });
  assert.equal(await (await wrapped(URLS.GENERATE_SCREEN_ID)).text(), 'bare-id');
  await wrapped(URLS.GET_LOUNGE_TOKEN_BATCH, { method: 'POST', body: new URLSearchParams({ screen_ids: 'bare-id' }) });
});

test('a pairing-code request carries the secret and the screen id', async () => {
  const secrets = new ScreenSecrets();
  secrets.set('scr1', 'sec1');
  const { fetch, calls } = fakeFetch('');
  const wrapped = secretFetch(fetch, { urls: URLS, secrets, logger: quiet });
  await wrapped(URLS.REGISTER_PAIRING_CODE, { method: 'POST', body: new URLSearchParams({ screen_id: 'scr1', pairing_code: '1' }) });
  const sent = calls[0].init.body;
  assert.equal(sent.get('screenIdSecret'), 'sec1');
  assert.equal(sent.get('screenId'), 'scr1');
  assert.equal(sent.get('pairing_code'), '1');
});

test('every bind query carries the secret of the screen its lounge token is for', async () => {
  const secrets = new ScreenSecrets();
  secrets.set('scr1', 'sec1');
  const p = await bindParams(secrets);
  p.updateWithLoungeToken({ screenId: 'scr1', loungeToken: 'tok' });
  Object.assign(p, { SID: 's', gsessionid: 'g' });
  for (const type of [ 'initSession', 'sendMessage', 'rpc' ]) {
    const q = new URLSearchParams(p.toQueryString(type));
    assert.equal(q.get('screenIdSecret'), 'sec1', type);
    assert.equal(q.get('screenId'), 'scr1', type);
    assert.equal(q.get('loungeIdToken'), 'tok', type);
  }
});

test('secrets survive a restart, and only the newest few are kept', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'screensecret-'));
  try {
    const file = path.join(dir, 'screen-secrets.json');
    const first = new ScreenSecrets({ file, logger: quiet });
    for (let i = 0; i < 10; i++) {
      first.set(`scr${i}`, `sec${i}`);
    }
    const again = new ScreenSecrets({ file, logger: quiet });
    assert.equal(again.get('scr9'), 'sec9');
    assert.equal(again.get('scr0'), undefined, 'the oldest were dropped');
    assert.equal(fs.statSync(file).mode & 0o777, 0o600);
  }
  finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('installing asks YouTube for the secret and wraps once', async () => {
  const dist = new URL('.', import.meta.resolve('yt-cast-receiver')).href;
  const { URLS: libUrls } = await import(new URL('lib/Constants.js', dist).href);
  assert.equal(await sendScreenSecrets({ logger: quiet }), true);
  assert.equal(await sendScreenSecrets({ logger: quiet }), true);
  assert.match(libUrls.GENERATE_SCREEN_ID, /\?enable_screen_id_secret_generation=true$/);
  assert.equal(globalThis.fetch.screenSecrets, true);
});
