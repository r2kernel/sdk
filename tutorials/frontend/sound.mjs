// Makes the speaker of the simulated robot audible. The robot plays through its
// gateway into the simulator, and this page fetches that audio.

const POLL_INTERVAL_MS = 100;
// Audio is this late, so that a slow request leaves no gap.
const LEAD_S = 0.2;

export function decodeSamples(base64) {
  const text = atob(base64);
  const view = new DataView(new ArrayBuffer(text.length));
  for (let index = 0; index < text.length; index += 1) {
    view.setUint8(index, text.charCodeAt(index));
  }
  const samples = new Float32Array(text.length >> 1);
  for (let index = 0; index < samples.length; index += 1) {
    samples[index] = view.getInt16(2 * index, true) / 32768;
  }
  return samples;
}

/** Cursor of this page. The first answer has no audio and says where to begin. */
export class SoundFollower {
  constructor() {
    this.sessionId = null;
    this.next = null;
  }

  path() {
    if (this.sessionId === null) {
      return '/sound';
    }
    return `/sound?session=${encodeURIComponent(this.sessionId)}&next=${this.next}`;
  }

  accept(answer) {
    this.sessionId = answer.session_id;
    this.next = answer.first_frame_index + answer.frame_count;
    return decodeSamples(answer.payload);
  }
}

/** Plays what the follower gets, one piece directly after the other. */
export class SoundPlayer {
  constructor({ fetchJson, createContext, onError }) {
    this.fetchJson = fetchJson;
    this.createContext = createContext;
    this.onError = onError;
    this.follower = new SoundFollower();
    this.context = null;
    this.playUntil = 0;
    this.inFlight = false;
    this.lastError = '';
  }

  /** A browser allows sound only after the first click or key press, so call this from there. */
  start() {
    if (this.context) {
      return;
    }
    this.context = this.createContext();
    setInterval(() => this.poll(), POLL_INTERVAL_MS);
  }

  async poll() {
    if (this.inFlight) {
      return;
    }
    this.inFlight = true;
    try {
      const answer = await this.fetchJson(this.follower.path());
      this.schedule(this.follower.accept(answer), answer.sample_rate_hz);
      this.lastError = '';
    } catch (error) {
      const message = error.message || String(error);
      if (message !== this.lastError) {
        this.lastError = message;
        this.onError(message);
      }
    } finally {
      this.inFlight = false;
    }
  }

  schedule(samples, sampleRate) {
    if (!samples.length) {
      return;
    }
    const buffer = this.context.createBuffer(1, samples.length, sampleRate);
    buffer.copyToChannel(samples, 0);
    const source = this.context.createBufferSource();
    source.buffer = buffer;
    source.connect(this.context.destination);
    if (this.playUntil < this.context.currentTime) {
      this.playUntil = this.context.currentTime + LEAD_S;
    }
    source.start(this.playUntil);
    this.playUntil += samples.length / sampleRate;
  }
}
