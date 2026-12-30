// Bakes the sculpture into src/assets/hoplite.webp: what a light needs to know about each point.
//
//   node sculpture/bake.mjs            needs Chrome or Chromium: CHROME_PATH=/path/to/chrome
//
// The image is a 2 x 2 sheet of the same view:
//   normal (xyz)                       | material, ambient occlusion, how close the surface is
//   shadow of a low light from the     | shadow of a high light from the
//   left, the middle and the right     | left, the middle and the right
// The page lights it again on each move of the pointer, so it never walks the distance field.
import fs from 'node:fs';
import path from 'node:path';
import { chromium } from 'playwright-core';
import sharp from 'sharp';

const here = import.meta.dirname;
const W = 512, H = 558; // the ratio of 128 x 76 cells of 6 x 11 pixels
const sculpture = fs.readFileSync(path.join(here, 'hoplite.glsl'), 'utf8');

// One program for each sheet, so that each one compiles only what it needs.
const shader = (sheet) => `#version 300 es
#define SHEET ${sheet}
precision highp float;
out vec4 color;
uniform vec2 size;
uniform float SIDE;
${sculpture}
const float YAW = .56;
vec3 normalAt(vec3 p) {
  vec2 e = vec2(.004, -.004);
  return normalize(e.xyy * map(p + e.xyy).x + e.yyx * map(p + e.yyx).x + e.yxy * map(p + e.yxy).x + e.xxx * map(p + e.xxx).x);
}
float shadow(vec3 p, vec3 l) {
  float t = .05, s = 1.;
  for (int i = 0; i < 60; i++) {
    float h = map(p + l * t).x;
    s = min(s, 10. * h / t);
    t += clamp(h * .7, .015, .2);
    if (s < .002 || t > 5.) break;
  }
  return clamp(s, 0., 1.);
}
vec3 at(vec2 frag) {
  vec2 u = (frag / size - .5) * vec2(4.6 * size.x / size.y, 4.6) + vec2(-.06, -.44);
  mat2 turn = mat2(cos(YAW), -sin(YAW), sin(YAW), cos(YAW));
  vec3 ro = vec3(u, 6.), rd = vec3(0, 0, -1);
  ro.xz = turn * ro.xz; rd.xz = turn * rd.xz;
  float t = 3.;
  vec2 h = vec2(1);
  for (int i = 0; i < 260; i++) { h = map(ro + rd * t); if (h.x < .0010 || t > 10.) break; t += h.x * .6; }
  if (t > 10.) return SHEET == 0 ? vec3(.5, .5, 1.) : vec3(0);
  vec3 p = ro + rd * t, n = normalAt(p), seen = n;
  seen.xz = transpose(turn) * seen.xz; // as the camera sees it
#if SHEET == 0
  return seen * .5 + .5;
#elif SHEET == 1
  float ao = 0., w = 1.;
  for (int i = 1; i < 7; i++) { float d = .055 * float(i); ao += (d - map(p + n * d).x) * w; w *= .78; }
  return vec3(h.y / 5., clamp(1. - 1.35 * ao, 0., 1.), clamp((8. - t) / 4., 0., 1.));
#else
  vec3 l = normalize(vec3(SIDE * 1.15, SHEET == 2 ? .12 : 1.05, .75));
  l.xz = turn * l.xz;
  return vec3(shadow(p + n * .02, l));
#endif
}
void main() { color = vec4(at(gl_FragCoord.xy), 1); }`;

const browser = await chromium.launch({
  executablePath: process.env.CHROME_PATH,
  args: ['--use-angle=swiftshader', '--enable-unsafe-swiftshader'],
});

/** Draws one sheet, twice as large when it is to be averaged down. */
async function draw(sheet, side, scale) {
  const page = await browser.newPage();
  const png = await page.evaluate(({ source, w, h, side }) => {
    const canvas = Object.assign(document.createElement('canvas'), { width: w, height: h });
    const gl = canvas.getContext('webgl2', { preserveDrawingBuffer: true });
    const program = gl.createProgram();
    const add = (type, text) => {
      const s = gl.createShader(type);
      gl.shaderSource(s, text);
      gl.compileShader(s);
      if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(s));
      gl.attachShader(program, s);
    };
    add(gl.VERTEX_SHADER, `#version 300 es
      void main() { vec2 p = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2); gl_Position = vec4(p * 2. - 1., 0, 1); }`);
    add(gl.FRAGMENT_SHADER, source);
    gl.linkProgram(program);
    gl.useProgram(program);
    gl.uniform2f(gl.getUniformLocation(program, 'size'), w, h);
    gl.uniform1f(gl.getUniformLocation(program, 'SIDE'), side);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
    return canvas.toDataURL('image/png').split(',')[1];
  }, { source: shader(sheet), w: W * scale, h: H * scale, side });
  await page.close();
  const image = sharp(Buffer.from(png, 'base64')).removeAlpha();
  return scale === 1 ? image.png().toBuffer() : image.resize(W, H, { kernel: 'cubic' }).png().toBuffer();
}

/** Three grey sheets, one for each side the light comes from, as the channels of one. */
async function shadows(sheet) {
  const sides = [];
  for (const side of [-1, 0, 1]) sides.push(await sharp(await draw(sheet, side, 1)).extractChannel(0).raw().toBuffer());
  const rgb = Buffer.alloc(W * H * 3);
  for (let i = 0; i < W * H; i++) for (let c = 0; c < 3; c++) rgb[i * 3 + c] = sides[c][i];
  return sharp(rgb, { raw: { width: W, height: H, channels: 3 } }).png().toBuffer();
}

const timed = async (name, work) => {
  const from = Date.now();
  const result = await work;
  console.log(`${name}: ${((Date.now() - from) / 1000).toFixed(1)} s`);
  return result;
};
const sheets = await Promise.all([
  timed('normals', draw(0, 0, 2)),
  timed('materials', draw(1, 0, 1)),
  timed('low light', shadows(2)),
  timed('high light', shadows(3)),
]);
await browser.close();

const out = path.join(here, '..', 'src', 'assets', 'hoplite.webp');
const at = [[0, 0], [W, 0], [0, H], [W, H]];
await sharp({ create: { width: W * 2, height: H * 2, channels: 3, background: '#000' } })
  .composite(sheets.map((png, i) => ({ input: png, left: at[i][0], top: at[i][1] })))
  .webp({ lossless: true, effort: 6 })
  .toFile(out);
console.log(`${path.relative(process.cwd(), out)}: ${(fs.statSync(out).size / 1024).toFixed(0)} KB`);
