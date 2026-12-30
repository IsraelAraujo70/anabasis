// Draws the bust of the hero in letters, once: what a page without WebGL shows.
//
//   node sculpture/herakles-still.mjs sheet.png JetBrainsMono.ttf out.png     needs @napi-rs/canvas
//
// Each cell takes the letter whose own ink is laid out most like the marble under it.
import fs from 'node:fs';
import { createCanvas, GlobalFonts, loadImage } from '@napi-rs/canvas';

const [sheetFile, fontFile, out] = process.argv.slice(2);
const W = 1536, H = 1674, COLS = 160, ROWS = 108;
const CW = W / COLS, CH = H / ROWS;
const LETTERS = ' .,:;\'`"-_~^=+*!|/\\()[]{}<>?iclrsvxzjtfLTYJ7123456890#%&@$ΑΒΓΔΕΖΗΘΛΞΠΣΦΨΩ';
GlobalFonts.registerFromPath(fontFile, 'Mono');

const sheet = await loadImage(sheetFile);
const flat = createCanvas(sheet.width, sheet.height).getContext('2d');
flat.drawImage(sheet, 0, 0);
const data = flat.getImageData(0, 0, sheet.width, sheet.height).data;
const QW = sheet.width / 2, QH = sheet.height / 2;
const at = (x, y, qx, qy) => {
  const i = ((Math.min(QH - 1, Math.max(0, y)) + qy * QH) * sheet.width + Math.min(QW - 1, Math.max(0, x)) + qx * QW) * 4;
  return [data[i] / 255, data[i + 1] / 255, data[i + 2] / 255];
};
const clamp = (v, a = 0, b = 1) => Math.min(b, Math.max(a, v));
const smooth = (a, b, v) => { const u = clamp((v - a) / (b - a)); return u * u * (3 - 2 * u); };
const unit = (v) => { const n = Math.hypot(...v) || 1; return v.map((x) => x / n); };
const dot = (a, b) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
const KEY = unit([-0.72, 0.62, 0.9]), FAR = unit([1.15, 0.3, 0.1]);

/** The light of a point of the view, and 0 outside the bust. */
function lit(u, v) {
  const x = Math.floor(u * QW), y = Math.floor(v * QH);
  const [material, open, near] = at(x, y, 1, 0);
  if (material < 0.1) return 0;
  const n = unit(at(x, y, 0, 0).map((c) => c * 2 - 1));
  const low = at(x, y, 0, 1), high = at(x, y, 1, 1);
  // The lamp stands between two of the lamps of the sheet, and between low and high.
  const between = (map) => map[0] * 0.6 + map[1] * 0.4;
  const shade = 0.12 + 0.88 * (between(low) * 0.6 + between(high) * 0.4);
  const rim = Math.max(0, dot(n, FAR)) * low[2];
  // What stands out catches light, and what is cut in loses it.
  const d = 4;
  const relief = at(x + d, y, 0, 0)[0] - at(x - d, y, 0, 0)[0] + at(x, y - d, 0, 0)[1] - at(x, y + d, 0, 0)[1];
  let l = 0.035 + 0.86 * Math.max(0, dot(n, KEY)) * shade + 0.26 * rim + 0.1 * (1 - Math.max(0, n[2])) ** 2.5;
  l *= (0.18 + 0.82 * open ** 1.3) * (0.8 + 0.25 * near) * (1 + clamp(relief * 1.1, -0.7, 0.7));
  return clamp(l * 1.12) * smooth(0, 0.2, 1 - v);
}

// How much ink each letter has in its 2 x 3 parts.
const BIG = 5, PW = Math.round(CW * BIG), PH = Math.round(CH * BIG);
const pen = createCanvas(PW, PH).getContext('2d', { willReadFrequently: true });
const font = `600 ${CH * 1.04}px Mono`;
const write = (ctx, letter, x, y) => ctx.fillText(letter, x + CW / 2, y + CH * 0.83);
const ink = [...LETTERS].map((letter) => {
  pen.setTransform(1, 0, 0, 1, 0, 0);
  pen.clearRect(0, 0, PW, PH);
  pen.scale(BIG, BIG);
  Object.assign(pen, { font, textAlign: 'center', fillStyle: '#fff' });
  write(pen, letter, 0, 0);
  const p = pen.getImageData(0, 0, PW, PH).data;
  const parts = Array(6).fill(0);
  for (let y = 0; y < PH; y++) for (let x = 0; x < PW; x++) parts[Math.floor(y / PH * 3) * 2 + Math.floor(x / PW * 2)] += p[(y * PW + x) * 4 + 3];
  return parts;
});
const most = Math.max(...ink.flat());
for (const parts of ink) parts.forEach((v, i) => { parts[i] = v / most; });

const chance = (n) => { const x = Math.sin(n * 12.9898) * 43758.5453; return x - Math.floor(x); };
const mix = (a, b, u) => a.map((v, i) => v + (b[i] - v) * u);
const LOW = [46, 66, 80], MID = [150, 162, 170], HIGH = [250, 247, 238];
const tone = (v) => (v < 0.3 ? mix(LOW, MID, smooth(0.02, 0.3, v)) : mix(MID, HIGH, smooth(0.3, 0.72, v)));

const canvas = createCanvas(W, H);
const ctx = canvas.getContext('2d');
Object.assign(ctx, { font, textAlign: 'center' });
for (let j = 0; j < ROWS; j++) {
  for (let i = 0; i < COLS; i++) {
    const part = Array(6).fill(0);
    for (let y = 0; y < 9; y++) for (let x = 0; x < 6; x++) part[Math.floor(y / 3) * 2 + Math.floor(x / 3)] += lit((i + (x + 0.5) / 6) / COLS, (j + (y + 0.5) / 9) / ROWS) / 9;
    const top = Math.max(...part), even = Math.min(...part) / (top || 1);
    if (top < 0.035) continue;
    const full = top ** 0.75;
    const want = part.map((v) => (v / top) ** 1.6 * full);
    let best = 1e9, pick = 0;
    ink.forEach((have, k) => {
      const far = have.reduce((s, v, p) => s + (v - want[p]) ** 2, 0) + (0.03 + 0.25 * even * even) * full * chance(j * 131 + i * 17 + k * 7.13);
      if (far < best) { best = far; pick = k; }
    });
    ctx.fillStyle = `rgb(${tone(part.reduce((a, b) => a + b) / 6).map(Math.round)})`;
    write(ctx, LETTERS[pick], i * CW, j * CH);
  }
}
fs.writeFileSync(out, canvas.toBuffer('image/png'));
