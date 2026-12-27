import assert from 'node:assert/strict';
import test from 'node:test';

import { SoundFollower, SoundPlayer, decodeSamples } from '../frontend/sound.mjs';


const encode = (values) => Buffer.from(Int16Array.from(values).buffer).toString('base64');
const answer = (first, values, session = 'run-1') => ({
  session_id: session, sample_rate_hz: 16000, first_frame_index: first, frame_count: values.length, payload: encode(values),
});

class FakeContext {
  constructor() {
    this.currentTime = 10;
    this.destination = {};
    this.started = [];
  }

  createBuffer(channels, length, sampleRate) {
    return { copyToChannel: (samples) => { this.last = { samples, sampleRate }; } };
  }

  createBufferSource() {
    return { connect() {}, start: (time) => this.started.push(time) };
  }
}

function player(answers) {
  const errors = [];
  const paths = [];
  const context = new FakeContext();
  const fetchJson = async (path) => {
    paths.push(path);
    const next = answers.shift();
    if (next instanceof Error) {
      throw next;
    }
    return next;
  };
  const created = new SoundPlayer({ fetchJson, createContext: () => context, onError: (message) => errors.push(message) });
  created.context = context;
  return { created, context, errors, paths };
}

test('decodes signed little-endian samples to the range from -1 to 1', () => {
  assert.deepEqual([...decodeSamples(encode([0, 16384, -32768]))], [0, 0.5, -1]);
  assert.equal(decodeSamples('').length, 0);
});

test('the follower continues after the last frame and adopts a new simulator run', () => {
  const follower = new SoundFollower();
  assert.equal(follower.path(), '/sound');
  assert.equal(follower.accept(answer(40, [])).length, 0);
  assert.equal(follower.path(), '/sound?session=run-1&next=40');
  assert.equal(follower.accept(answer(40, [1, 2, 3])).length, 3);
  assert.equal(follower.path(), '/sound?session=run-1&next=43');
  follower.accept(answer(0, [], 'run-2'));
  assert.equal(follower.path(), '/sound?session=run-2&next=0');
});

test('pieces are played directly after each other, and a pause starts with a new lead', async () => {
  const piece = new Array(1600).fill(1);
  const { created, context } = player([answer(0, []), answer(0, piece), answer(1600, piece), answer(3200, piece)]);
  await created.poll();
  assert.equal(context.started.length, 0);
  await created.poll();
  await created.poll();
  assert.ok(context.started[0] > context.currentTime);
  assert.ok(Math.abs(context.started[1] - context.started[0] - 0.1) < 1e-9);
  context.currentTime = 20;
  await created.poll();
  assert.ok(context.started[2] > 20);
});

test('an unreachable simulator is reported once and polling goes on', async () => {
  const { created, errors, paths } = player([new Error('down'), new Error('down'), answer(0, []), new Error('down')]);
  for (let count = 0; count < 4; count += 1) {
    await created.poll();
  }
  assert.deepEqual(errors, ['down', 'down']);
  assert.equal(paths.length, 4);
});
