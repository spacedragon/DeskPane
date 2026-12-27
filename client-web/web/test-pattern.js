// Draws a moving window and a 16 bit counter that a test can read from the
// received picture, and reports input without storing it.
const canvas = document.querySelector('canvas');
const context = canvas.getContext('2d');
const log = document.getElementById('log');
const held = new Set();
let count = 0;
let wheel = 0;
let pressed = false;

function draw() {
  const [w, h] = [canvas.width = innerWidth, canvas.height = innerHeight];
  context.fillStyle = '#1c2333';
  context.fillRect(0, 0, w, h);
  context.fillStyle = '#e8ecf4';
  context.fillRect((count * 6) % (w * 0.75), h / 3, w / 4, h / 3);
  // Sixteen cells across the top. White is 1, the lowest bit is on the left.
  for (let bit = 0; bit < 16; bit++) {
    context.fillStyle = (count >> bit) & 1 ? '#fff' : '#000';
    context.fillRect((bit * w) / 16, 0, w / 16 + 1, h / 12);
  }
  // Changes with every press, to measure the way there and back.
  context.fillStyle = pressed ? '#fff' : '#000';
  context.fillRect((15 * w) / 16, h / 12, w / 16 + 1, h / 12);
  count = (count + 1) & 0xffff;
  requestAnimationFrame(draw);
}
draw();

const report = (event) => {
  log.textContent = `${event} · wheel ${wheel} · held: ${[...held].join(' ') || 'nothing'}`;
};
for (const type of ['keydown', 'keyup']) {
  addEventListener(type, (event) => {
    if (type === 'keydown') held.add(event.code);
    else held.delete(event.code);
    report(`${type} ${event.code}`);
  });
}
for (const type of ['pointerdown', 'pointerup']) {
  addEventListener(type, (event) => {
    const name = `button${event.button}`;
    if (type === 'pointerdown') { held.add(name); pressed = !pressed; }
    else held.delete(name);
    report(`${type} ${name} at ${Math.round(event.clientX)},${Math.round(event.clientY)}`);
  });
}
addEventListener('wheel', (event) => { wheel += Math.round(event.deltaY); report('wheel'); });
addEventListener('blur', () => { held.clear(); report('blur'); });
canvas.addEventListener('click', () => document.documentElement.requestFullscreen());

let sound;
document.querySelector('button').addEventListener('click', (event) => {
  if (sound) {
    sound.close();
    sound = null;
  } else {
    sound = new AudioContext();
    const tone = new OscillatorNode(sound, { frequency: 440 });
    tone.connect(new GainNode(sound, { gain: 0.05 })).connect(sound.destination);
    tone.start();
  }
  event.target.textContent = sound ? 'Stop tone' : 'Test tone';
});
