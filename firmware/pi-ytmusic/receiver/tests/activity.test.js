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

/** A player whose only connected remotes are phone apps (`phones`), as index.js reports them. */
function playerWith(phones) {
  const p = new MpvPlayer(mpv, null, null, { catalogue: new FakeCatalogue({ pages: {} }), activity, buttonSenders: () => phones });
  p.setLogger(quietLogger);
  return p;
}

test('a press on the phone moves the volume by at least 5, and the phone is told the level applied', async () => {
  player = playerWith(true);
  const levels = [];
  player.on('state', ({ current }) => levels.push(current.volume.level));
  await player.setVolume({ level: 97, muted: false }, 'AID1'); // one press from 100
  assert.equal(mpv.props.volume, 95);
  await player.setVolume({ level: 94, muted: false }, 'AID2'); // a second press before our answer arrived
  assert.equal(mpv.props.volume, 90);
  await new Promise((r) => setTimeout(r, 500)); // the report waits for the presses to settle
  assert.deepEqual(levels, [ 90 ], 'one report to the phone, with the level applied');
  await player.setVolume({ level: 70, muted: false }, 'AID3'); // a big step is taken as asked
  assert.equal(mpv.props.volume, 70);
});

test('a slider level is taken exactly, also one between an earlier request and the current level', async () => {
  // The web player's slider, 2026-12-07: set to 90 at 50, and the receiver stayed at 50.
  player = playerWith(false);
  await player.setVolume({ level: 95, muted: false }, 'AID1');
  await player.setVolume({ level: 50, muted: false }, 'AID2');
  await player.setVolume({ level: 90, muted: false }, 'AID3');
  assert.equal(mpv.props.volume, 90);
  await player.setVolume({ level: 88, muted: false }, 'AID4'); // a small slider step is not a button press
  assert.equal(mpv.props.volume, 88);
});

test('volume set here or by Home Assistant is applied exactly, and mute passes through', async () => {
  await player.setVolume({ level: 63, muted: false });
  assert.equal(mpv.props.volume, 63);
  await player.setVolume({ level: 63, muted: true }, 'AID1');
  assert.equal(mpv.props.mute, true);
  assert.equal(mpv.props.volume, 63);
});

test('a run of slider levels is answered once, with the level it stopped at', async () => {
  player = playerWith(false);
  const reports = [];
  player.on('state', ({ AID, current, previous }) => reports.push({ AID, level: current.volume.level, from: previous.volume.level }));
  for (const [ i, level ] of [ 30, 33, 35, 39, 44 ].entries()) {
    await player.setVolume({ level, muted: false }, `AID${i}`);
  }
  assert.deepEqual(reports, [], 'nothing is answered while the slider moves');
  await new Promise((r) => setTimeout(r, 500));
  assert.deepEqual(reports, [ { AID: 'AID4', level: 44, from: 100 } ]);
  assert.equal(mpv.props.volume, 44);
});

test('state changes that are not a remote\x27s volume are reported at once', async () => {
  player = playerWith(false);
  const reports = [];
  player.on('state', () => reports.push(1));
  await player.setVolume({ level: 40, muted: false }); // the admin page / Home Assistant
  assert.equal(reports.length, 1);
});

test('a song that ends moves on without reporting a pause', async () => {
  await phoneSetPlaylist({ listId: 'PLphone', videoIds: `${A},${B}`, currentIndex: '0', videoId: A });
  await settle();
  const reports = [];
  player.on('state', ({ current }) => reports.push({ status: current.status, id: current.queue.current?.id, cpn: current.cpn }));
  const first = (await player.getState()).cpn;
  mpv.playing = false;
  mpv.emit('end-file', { reason: 'eof' });
  await settle();
  await new Promise((r) => setTimeout(r, 50));
  await settle();
  assert.equal(player.queue.current.id, B);
  assert.ok(reports.length > 0, 'the next song was reported');
  assert.ok(!reports.some((r) => r.status === 2), `no paused report between the songs: ${JSON.stringify(reports)}`);
  assert.ok(reports.every((r) => r.id === B), 'every report is about the next song');
  // One cpn for the player's lifetime, as the library keeps it: a new one per song made
  // YouTube Music's web player stop following (2026-12-07).
  assert.ok(reports.every((r) => r.cpn === first));
});

test('the end of the queue is still reported as a stop', async () => {
  await phoneSetPlaylist({ listId: 'PLphone', videoIds: A, currentIndex: '0', videoId: A });
  await settle();
  const statuses = [];
  player.on('state', ({ current }) => statuses.push(current.status));
  mpv.playing = false;
  mpv.emit('end-file', { reason: 'eof' });
  await settle();
  await new Promise((r) => setTimeout(r, 50));
  await settle();
  assert.ok(statuses.includes(4), `stopped is reported: ${statuses}`);
  assert.ok(!statuses.includes(2));
});

test('at the end of a cast list the autoplay song plays and joins the list, so another follows it', async () => {
  const R = 'rrrrrrrrrrr';
  // Neighbours from the list, and past its end the song's "radio" (as castqueue.js gives it).
  player.queue.setRequestHandler({
    async getPreviousNextVideosAbortable(target, playlist) {
      const ids = playlist.videoIds;
      const at = ids.indexOf(target.id);
      const after = at >= 0 && at < ids.length - 1 ? ids[at + 1] : `${target.id.slice(0, 10)}x`;
      return { previous: null, next: { id: at === ids.length - 1 ? R : after, client: target.client,
        context: { playlistId: playlist.id, index: (at >= 0 ? at : ids.length) + 1 } } };
    },
    reset() {},
    setLogger() {},
  });
  await player.queue.setAutoplayMode('ENABLED');
  await phoneSetPlaylist({ listId: 'RQcloud', videoIds: A, currentIndex: '0', videoId: A });
  await settle();
  assert.equal(player.queue.autoplay?.id, R, 'the radio song is the autoplay song');
  mpv.playing = false;
  mpv.emit('end-file', { reason: 'eof' });
  await settle();
  await new Promise((r) => setTimeout(r, 50));
  await settle();
  assert.equal(player.queue.current.id, R, 'it plays');
  assert.deepEqual(player.queue.videoIds, [ A, R ], 'and joins the list');
  assert.equal(player.queue.current.context.index, 1);
  assert.ok(player.queue.autoplay || player.queue.getState().next, 'something follows it');
});
