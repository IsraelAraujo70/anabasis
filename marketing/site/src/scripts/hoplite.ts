// Draws the sculpture in letters. Each cell looks at six points of the lit sculpture and takes the
// letter whose own ink is laid out most like them, so an edge gets a letter that leans its way.
//
// It draws only when the light moves: at rest, nothing runs.

const LETTERS = ' .,:;\'`"-_~^=+*!|/\\()[]{}<>?iclrsvxzjtfLTYJ7123456890#%&@$ΑΒΓΔΕΖΗΘΛΞΠΣΦΨΩ';
/** A cell in CSS pixels. A phone has a small screen and many pixels, so its letters are smaller. */
const cellFor = (width: number) => (width < 560 ? { w: 4, h: 7 } : { w: 6, h: 10 });
/** Width over height of the baked view. */
const RATIO = 512 / 558;

const VERTEX = `#version 300 es
void main() { vec2 p = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2); gl_Position = vec4(p * 2. - 1., 0, 1); }`;

const LIGHT = `#version 300 es
precision highp float;
uniform sampler2D sheet;
uniform vec2 cells;
uniform vec2 light;   // where the lamp is, in the view: 0..1, y up
uniform float power;
uniform vec3 ink[COUNT * 2]; // how much ink each letter has in its 2 x 3 parts
out vec4 cell;

vec3 look(vec2 uv, vec2 corner) { // corner: which quarter of the sheet, from the top left
  uv = clamp(uv, .002, .998);
  return texture(sheet, (vec2(uv.x, 1. - uv.y) + corner) * .5).rgb;
}
float lit(vec2 uv, out float material) {
  vec3 info = texelFetch(sheet, ivec2((vec2(clamp(uv.x, .002, .998), 1. - clamp(uv.y, .002, .998)) + vec2(1, 0)) * .5 * vec2(textureSize(sheet, 0))), 0).rgb;
  material = floor(info.r * 5. + .5);
  if (material < .5) return 0.;
  vec3 n = normalize(look(uv, vec2(0, 0)) * 2. - 1.);
  const float ratio = ${RATIO.toFixed(4)};
  vec2 away = (light - uv) * vec2(ratio, 1.) * 2.1;
  vec3 l = normalize(vec3(away, .95 - .25 * info.b));
  float reach = 1. / (1. + .32 * dot(away, away));
  // The shadows were baked for six lamps: this one is somewhere between them.
  vec2 from = clamp((light - vec2(.45, .5)) * vec2(2.4, 1.9), -1., 1.);
  vec3 side = vec3(max(-from.x, 0.), 1. - abs(from.x), max(from.x, 0.));
  float shade = mix(dot(look(uv, vec2(0, 1)), side), dot(look(uv, vec2(1, 1)), side), clamp(from.y + .3, 0., 1.));
  shade = mix(.16, 1., shade);
  float ao = info.g;
  float diffuse = max(dot(n, l), 0.);
  // A weak second lamp, always at the right, keeps the far side from going flat.
  float fill = max(dot(n, vec3(.80, .22, .56)), 0.);
  // What stands out catches light and what is cut in loses it, as in an engraving.
  vec2 d = vec2(2.2) / vec2(512, 558);
  float relief = look(uv + vec2(d.x, 0), vec2(0)).x - look(uv - vec2(d.x, 0), vec2(0)).x
               + look(uv + vec2(0, d.y), vec2(0)).y - look(uv - vec2(0, d.y), vec2(0)).y;
  vec3 r = reflect(vec3(0, 0, -1), n);
  float shine = max(dot(r, l), 0.);
  float edge = pow(1. - max(n.z, 0.), 2.6);
  float v;
  if (material < 1.5) v = .05 + diffuse * .46 * shade + pow(shine, 10.) * .70 * shade + fill * .13 + edge * .16 + .09 * smoothstep(.2, .9, r.y);
  else if (material < 2.5) v = .07 + diffuse * .56 * shade + fill * .26 + edge * .10;
  else if (material < 3.5) v = .06 + diffuse * .64 * shade + fill * .17 + edge * .12;
  else if (material < 4.5) v = .05 + diffuse * .46 * shade + fill * .11 + edge * .08;
  else v = diffuse * .05;
  v *= mix(.22, 1., ao) * mix(.6, 1.12, reach) * power;
  v *= 1. + clamp(relief * 1.9, -.75, .8);
  // The bust ends in fewer and fewer letters.
  return clamp(v, 0., 1.) * smoothstep(.0, .17, uv.y);
}

float chance(vec2 p) { return fract(sin(dot(p, vec2(12.9898, 78.233))) * 43758.5453); }

void main() {
  vec2 at = floor(gl_FragCoord.xy);
  float v[6];
  float top = 0., least = 1., sum = 0., material = 0., m;
  for (int i = 0; i < 6; i++) {
    vec2 part = (vec2(float(i % 2), float(2 - i / 2)) + .5) / vec2(2, 3);
    v[i] = lit((at + part) / cells, m);
    if (v[i] >= top) { top = v[i]; material = m; }
    least = min(least, v[i]);
    sum += v[i];
  }
  sum /= 6.;
  if (top < .045) { cell = vec4(0); return; }
  // More contrast inside the cell, so that its lines come out.
  vec3 a, b;
  float full = pow(top, .82);
  for (int i = 0; i < 3; i++) { a[i] = pow(v[i] / top, 1.7) * full; b[i] = pow(v[i + 3] / top, 1.7) * full; }
  float even = least / top;
  float best = 1e9; int letter = 0;
  for (int i = 0; i < COUNT; i++) {
    vec3 da = ink[i * 2] - a, db = ink[i * 2 + 1] - b;
    // Among letters that look alike, chance decides: an even part of the bust is not one letter.
    float d = dot(da, da) + dot(db, db) + (.04 + .34 * even * even) * full * chance(at + float(i) * 7.13);
    if (d < best) { best = d; letter = i; }
  }
  cell = vec4(float(letter) / 255., sum, material / 5., 1.);
}`;

const PRINT = `#version 300 es
precision highp float;
uniform sampler2D page;    // one texel for each cell
uniform sampler2D letters; // all the letters, side by side
uniform vec2 cells;
uniform vec2 size;
out vec4 color;
vec3 tone(float m, float v) {
  vec3 low, mid, high;
  if (m < 1.5) { low = vec3(.17, .38, .37); mid = vec3(.80, .55, .28); high = vec3(1., .90, .70); }
  else if (m < 2.5) { low = vec3(.30, .15, .17); mid = vec3(.74, .31, .22); high = vec3(.98, .68, .52); }
  else if (m < 3.5) { low = vec3(.20, .28, .34); mid = vec3(.62, .66, .68); high = vec3(.97, .96, .92); }
  else if (m < 4.5) { low = vec3(.22, .26, .29); mid = vec3(.66, .60, .53); high = vec3(.96, .90, .82); }
  else return vec3(.16, .22, .25);
  return v < .34 ? mix(low, mid, smoothstep(.02, .34, v)) : mix(mid, high, smoothstep(.34, .82, v));
}
void main() {
  vec2 p = gl_FragCoord.xy / size * cells;
  vec4 c = texelFetch(page, ivec2(p), 0);
  if (c.a < .5) { color = vec4(0); return; }
  float letter = floor(c.r * 255. + .5);
  vec2 in_ = fract(p);
  float ink = texture(letters, vec2((letter + in_.x) / float(COUNT), 1. - in_.y)).r;
  color = vec4(tone(c.b * 5., c.g) * ink, ink);
}`;

function program(gl: WebGL2RenderingContext, fragment: string) {
  const made = gl.createProgram()!;
  for (const [type, text] of [[gl.VERTEX_SHADER, VERTEX], [gl.FRAGMENT_SHADER, fragment]] as const) {
    const shader = gl.createShader(type)!;
    gl.shaderSource(shader, text.replaceAll('COUNT', String(LETTERS.length)));
    gl.compileShader(shader);
    gl.attachShader(made, shader);
  }
  gl.linkProgram(made);
  if (!gl.getProgramParameter(made, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(made) ?? 'link');
  return { made, at: (name: string) => gl.getUniformLocation(made, name) };
}

/** The letters in one row, and how much ink each one has in each of its 2 x 3 parts. */
function cutLetters(font: string, w: number, h: number) {
  const canvas = Object.assign(document.createElement('canvas'), { width: w * LETTERS.length, height: h });
  const pen = canvas.getContext('2d', { willReadFrequently: true })!;
  pen.fillStyle = '#fff';
  pen.textAlign = 'center';
  pen.textBaseline = 'alphabetic';
  pen.font = `500 ${h * 1.06}px ${font}`;
  [...LETTERS].forEach((letter, i) => {
    pen.save();
    pen.beginPath();
    pen.rect(i * w, 0, w, h);
    pen.clip();
    pen.fillText(letter, (i + 0.5) * w, h * 0.87);
    pen.restore();
  });
  const { data } = pen.getImageData(0, 0, canvas.width, h);
  const ink = new Float32Array(LETTERS.length * 6);
  let most = 0;
  for (let i = 0; i < LETTERS.length; i++) {
    for (let part = 0; part < 6; part++) {
      const x0 = i * w + (part % 2) * (w / 2), y0 = Math.floor(part / 2) * (h / 3);
      let sum = 0, n = 0;
      for (let y = Math.round(y0); y < Math.round(y0 + h / 3); y++) {
        for (let x = Math.round(x0); x < Math.round(x0 + w / 2); x++, n++) sum += data[(y * canvas.width + x) * 4 + 3]!;
      }
      most = Math.max(most, (ink[i * 6 + part] = sum / n / 255));
    }
  }
  return { canvas, ink: ink.map((v) => v / most) };
}

const REST = { x: 0.24, y: 0.78 };

export async function mountHoplite(canvas: HTMLCanvasElement, sheetUrl: string, area: HTMLElement) {
  const gl = canvas.getContext('webgl2', { alpha: true, premultipliedAlpha: true, antialias: false, powerPreference: 'low-power' });
  if (!gl) return;
  const still = matchMedia('(prefers-reduced-motion: reduce)').matches;
  const font = getComputedStyle(canvas).fontFamily;
  const sheet = Object.assign(new Image(), { src: sheetUrl });
  await Promise.all([sheet.decode(), document.fonts.load(`500 11px ${font}`, 'AΣ').catch(() => [])]);

  const lamp = program(gl, LIGHT), print = program(gl, PRINT);
  const texture = (unit: number, filter: number) => {
    const t = gl.createTexture();
    gl.activeTexture(gl.TEXTURE0 + unit);
    gl.bindTexture(gl.TEXTURE_2D, t);
    for (const [k, v] of [[gl.TEXTURE_MIN_FILTER, filter], [gl.TEXTURE_MAG_FILTER, filter], [gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE], [gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE]] as const) gl.texParameteri(gl.TEXTURE_2D, k, v);
    return t;
  };
  gl.pixelStorei(gl.UNPACK_COLORSPACE_CONVERSION_WEBGL, gl.NONE);
  texture(0, gl.LINEAR);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGB8, gl.RGB, gl.UNSIGNED_BYTE, sheet);
  const page = texture(1, gl.NEAREST);
  const frame = gl.createFramebuffer();
  texture(2, gl.LINEAR);

  let cols = 0, rows = 0, cut = '';
  const fit = () => {
    const box = canvas.getBoundingClientRect();
    if (!box.width || !box.height) return false;
    const cell = cellFor(innerWidth);
    const scale = Math.min(3, Math.max(1, Math.ceil(devicePixelRatio)));
    const c = Math.max(1, Math.round(box.width / cell.w)), r = Math.max(1, Math.round(box.height / cell.h));
    const w = cell.w * scale, h = cell.h * scale;
    if (c === cols && r === rows && cut === `${w}x${h}`) return true;
    cols = c; rows = r;
    canvas.width = cols * w;
    canvas.height = rows * h;
    gl.activeTexture(gl.TEXTURE1);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, cols, rows, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
    gl.bindFramebuffer(gl.FRAMEBUFFER, frame);
    gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, page, 0);
    if (cut !== `${w}x${h}`) {
      cut = `${w}x${h}`;
      const letters = cutLetters(font, w, h);
      gl.activeTexture(gl.TEXTURE2);
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, letters.canvas);
      gl.useProgram(lamp.made);
      gl.uniform3fv(lamp.at('ink'), letters.ink);
    }
    return true;
  };

  const draw = (x: number, y: number, power: number) => {
    gl.bindFramebuffer(gl.FRAMEBUFFER, frame);
    gl.viewport(0, 0, cols, rows);
    gl.useProgram(lamp.made);
    gl.uniform1i(lamp.at('sheet'), 0);
    gl.uniform2f(lamp.at('cells'), cols, rows);
    gl.uniform2f(lamp.at('light'), x, y);
    gl.uniform1f(lamp.at('power'), power);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
    gl.bindFramebuffer(gl.FRAMEBUFFER, null);
    gl.viewport(0, 0, canvas.width, canvas.height);
    gl.useProgram(print.made);
    gl.uniform1i(print.at('page'), 1);
    gl.uniform1i(print.at('letters'), 2);
    gl.uniform2f(print.at('cells'), cols, rows);
    gl.uniform2f(print.at('size'), canvas.width, canvas.height);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  };

  // The lamp comes in from the right, once, and rests at the upper left. Then it follows the pointer.
  const now = still ? { ...REST, power: 1 } : { x: 1.05, y: 0.42, power: 0 };
  const goal = { ...REST, power: 1 };
  let pace = still ? 1 : 0.045, running = 0, seen = true;
  const step = () => {
    running = 0;
    for (const k of ['x', 'y', 'power'] as const) now[k] += (goal[k] - now[k]) * pace;
    draw(now.x, now.y, now.power);
    if (Math.abs(goal.x - now.x) + Math.abs(goal.y - now.y) + Math.abs(goal.power - now.power) > 0.002) wake();
  };
  const wake = () => { if (!running && seen) running = requestAnimationFrame(step); };

  if (!fit()) return;
  draw(now.x, now.y, now.power);
  canvas.dataset.ready = '';
  wake();

  new ResizeObserver(() => { if (fit()) draw(now.x, now.y, now.power); }).observe(canvas);
  new IntersectionObserver(([entry]) => { seen = entry!.isIntersecting; if (seen) wake(); }).observe(canvas);
  if (still) return;
  const aim = (event: PointerEvent) => {
    const box = canvas.getBoundingClientRect();
    goal.x = Math.min(1.15, Math.max(-0.25, (event.clientX - box.left) / box.width));
    goal.y = Math.min(1.1, Math.max(-0.05, 1 - (event.clientY - box.top) / box.height));
    pace = 0.11;
    wake();
  };
  area.addEventListener('pointermove', aim, { passive: true });
  area.addEventListener('pointerdown', aim, { passive: true });
  area.addEventListener('pointerleave', () => { Object.assign(goal, REST); pace = 0.05; wake(); });
}
