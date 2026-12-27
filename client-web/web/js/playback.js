// Runs on the audio thread. Holds back just enough sound to cover the jitter
// of the path, and gives up the surplus after a stall.
const RATE = 48000;
const MIN = RATE * 0.04;
const MAX = RATE * 0.16;

class Playback extends AudioWorkletProcessor {
  constructor() {
    super();
    this.port.onmessage = ({ data }) => {
      if (!data) return this.clear();
      this.queue.push(data);
      this.held += data[0].length;
    };
    this.target = MIN;
    this.clear();
  }

  clear() {
    this.queue = [];
    this.offset = 0;
    this.held = 0;
    this.playing = false;
    this.lowest = Infinity;
    this.blocks = 0;
  }

  skip(count) {
    this.held -= count;
    this.offset += count;
    while (this.queue.length && this.offset >= this.queue[0][0].length) {
      this.offset -= this.queue.shift()[0].length;
    }
  }

  process(_, [output]) {
    const need = output[0].length;
    if (!this.playing && this.held >= this.target) this.playing = true;
    if (this.playing && this.held < need) {
      // Ran dry. The path is less even than assumed.
      this.playing = false;
      this.target = Math.min(MAX, this.target + RATE * 0.02);
    }
    if (this.playing) {
      let done = 0;
      while (done < need) {
        const [left, right] = this.queue[0];
        const take = Math.min(need - done, left.length - this.offset);
        output[0].set(left.subarray(this.offset, this.offset + take), done);
        (output[1] ?? output[0]).set(right.subarray(this.offset, this.offset + take), done);
        done += take;
        this.skip(take);
      }
      this.lowest = Math.min(this.lowest, this.held);
    }
    // Every two seconds: what was never needed is only delay.
    if (++this.blocks * need >= RATE * 2) {
      const surplus = Math.floor(this.lowest - this.target);
      if (this.playing && surplus > RATE * 0.02) this.skip(surplus);
      else if (this.playing) this.target = Math.max(MIN, this.target - RATE * 0.002);
      this.lowest = Infinity;
      this.blocks = 0;
      this.port.postMessage(Math.round((this.held / RATE) * 1000));
    }
    if (this.held > RATE) this.skip(Math.floor(this.held - this.target));
    return true;
  }
}

registerProcessor('playback', Playback);
