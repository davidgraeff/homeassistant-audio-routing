// The activity list (activity.js) and what the player writes into it: phone commands and
// their outcomes, and "add to queue" leaving the playing song alone.

import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';
import Activity from '../activity.js';
import MpvPlayer from '../player.js';
import { FakeCatalogue, FakeMpv, quietLogger, settle } from './fakes.js';

test('entries come back oldest first, after the seq a reader already has', () => {
  const a = new Activity();
  a.command('phone', 'Play');
  const second = a.ok('Playing');
  assert.deepEqual(a.since(0).entries.map((e) => e.text), [ 'Play', 'Playing' ]);
  assert.deepEqual(a.since(second - 1).entries.map((e) => e.text), [ 'Playing' ]);
  assert.equal(a.since(0).last, second);
});

test('a burst with one coalesce key is one entry, and every version names the same burst', () => {
  const a = new Activity();
  const first = a.command('phone', 'Volume 97%', { coalesce: 'volume' });
  a.command('phone', 'Volume 94%', { coalesce: 'volume' });
  a.command('phone', 'Volume 91%', { coalesce: 'volume' });
  const { entries } = a.since(0);
  assert.deepEqual(entries.map((e) => e.text), [ 'Volume 91%' ]);
  assert.equal(entries[0].burst, first, 'a reader showing the first version can replace it');
  a.command('phone', 'Pause');
  a.command('phone', 'Volume 50%', { coalesce: 'volume' });
  assert.equal(a.since(0).entries.length, 3, 'another entry in between ends the burst');
});

test('the list keeps only the newest entries', () => {
  const a = new Activity({ max: 3 });
  for (let i = 1; i <= 5; i++) {
    a.info(`e${i}`);
  }
  assert.deepEqual(a.since(0).entries.map((e) => e.text), [ 'e3', 'e4', 'e5' ]);
});

// --- the player ----------------------------------------------------------------------

const A = 'aaaaaaaaaaa';
const B = 'bbbbbbbbbbb';
const C = 'ccccccccccc';

let mpv;
let activity;
let player;

beforeEach(() => {
  mpv = new FakeMpv();
  activity = new Activity();
  player = new MpvPlayer(mpv, null, null, { catalogue: new FakeCatalogue({ pages: {} }), activity });
  player.setLogger(quietLogger);
  player.queue.setLogger(quietLogger);
  // Neighbours straight from the list, as castqueue.js answers them.
  player.queue.setRequestHandler({
    async getPreviousNextVideosAbortable(target, playlist) {
      const ids = playlist.videoIds;
      const at = ids.indexOf(target.id);
      const near = (i) => (ids[i] ? { id: ids[i], client: target.client, context: { index: i } } : null);
      return { previous: near(at - 1), next: near(at + 1) };
    },
    reset() {},
    setLogger() {},
  });
});

/** What YouTubeApp does with a phone's setPlaylist: update, compare, restart if moved. */
async function phoneSetPlaylist(payload, AID = 'AID1') {
  const before = player.queue.getState();
  await player.queue.updateByMessage({ name: 'setPlaylist', payload }, null);
  const after = player.queue.getState();
  const moved = before.current?.id !== after.current?.id
    || before.current?.context?.index !== after.current?.context?.index;
  if (moved && after.current) {
    await player.stop(AID);
    await player.play(after.current, 0, AID);
  }
  return moved;
}

test('"add to queue" on the phone does not replace the song that plays', async () => {
  await phoneSetPlaylist({ listId: 'PLphone', videoIds: `${A},${B}`, currentIndex: '0', videoId: A });
  await settle();
  assert.equal(mpv.loaded.length, 1);

  // The add, as it arrived on 2026-12-05: the added song named as current.
  const moved = await phoneSetPlaylist({ listId: 'PLphone', videoIds: `${A},${B},${C}`, currentIndex: '2', videoId: C,
    eventDetails: JSON.stringify({ eventType: 'VIDEO_ADDED', videoId: C }) });
  await settle();
  assert.equal(moved, false, 'the library sees no change, so it does not restart playback');
  assert.equal(mpv.loaded.length, 1, 'nothing new was loaded');
  assert.equal(player.queue.current.id, A);
  assert.equal(player.queue.getState().next?.id, B, 'next is the song after the playing one, not after the added one');
  const texts = activity.since(0).entries.map((e) => e.text);
  assert.ok(texts.includes(`Added ${C} to the queue`), texts.join(' | '));
  assert.ok(texts.some((t) => t.startsWith('Kept playing')), texts.join(' | '));
});

test('choosing a song on the phone still switches to it', async () => {
  await phoneSetPlaylist({ listId: 'PLphone', videoIds: `${A},${B}`, currentIndex: '0', videoId: A });
  await settle();
  const moved = await phoneSetPlaylist({ listId: 'PLphone', videoIds: `${A},${B}`, currentIndex: '1', videoId: B,
    eventDetails: JSON.stringify({ eventType: 'VIDEO_SELECTED', videoId: B }) });
  await settle();
  assert.equal(moved, true);
  assert.equal(player.queue.current.id, B);
  assert.equal(mpv.loaded.length, 2);
});

test("phone commands are listed with their source; the receiver's own calls are not commands", async () => {
  await phoneSetPlaylist({ listId: 'PLphone', videoIds: `${A},${B}`, currentIndex: '0', videoId: A });
  await settle();
  await player.pause('AID2');
  await player.pause(); // e.g. the skip after a failed song
  const entries = activity.since(0).entries;
  const commands = entries.filter((e) => e.level === 'command').map((e) => `${e.source}: ${e.text}`);
  assert.deepEqual(commands, [ 'phone: Cast a list of 2 songs', `phone: Play ${A}`, 'phone: Pause' ]);
  assert.ok(entries.some((e) => e.level === 'ok' && e.text === `Playing ${A}`), 'the outcome is listed too');
});

test('a song that cannot be played is listed as skipped, with the reason', async () => {
  mpv.failOpens = 1;
  await phoneSetPlaylist({ listId: 'PLphone', videoIds: `${A},${B}`, currentIndex: '0', videoId: A });
  await settle();
  const errors = activity.since(0).entries.filter((e) => e.level === 'error');
  assert.equal(errors.length, 1);
  assert.equal(errors[0].text, `Could not play ${A} — skipping to the next song`);
  assert.equal(errors[0].detail, 'the stream did not open');
});

test('a press on the phone moves the volume by at least 5, and the phone is told the level applied', async () => {
  const levels = [];
  player.on('state', ({ current }) => levels.push(current.volume.level));
  await player.setVolume({ level: 97, muted: false }, 'AID1'); // one press from 100
  assert.equal(mpv.props.volume, 95);
  await player.setVolume({ level: 94, muted: false }, 'AID2'); // a second press before our answer arrived
  assert.equal(mpv.props.volume, 90);
  assert.equal(levels.at(-1), 90, 'the state the library reports to the phone');
  await player.setVolume({ level: 70, muted: false }, 'AID3'); // a big step is taken as asked
  assert.equal(mpv.props.volume, 70);
});

test('a slider drag on the phone does not bounce back while the phone catches up', async () => {
  await player.setVolume({ level: 99, muted: false }, 'AID1'); // 100 -> 95
  for (const asked of [ 98, 97, 96, 95 ]) {
    await player.setVolume({ level: asked, muted: false }, 'AID1');
    assert.equal(mpv.props.volume, 95, `${asked} is inside the step already taken`);
  }
  await player.setVolume({ level: 94, muted: false }, 'AID1');
  assert.equal(mpv.props.volume, 90);
});

test('volume set here or by Home Assistant is applied exactly, and mute passes through', async () => {
  await player.setVolume({ level: 63, muted: false });
  assert.equal(mpv.props.volume, 63);
  await player.setVolume({ level: 63, muted: true }, 'AID1');
  assert.equal(mpv.props.mute, true);
  assert.equal(mpv.props.volume, 63);
});
