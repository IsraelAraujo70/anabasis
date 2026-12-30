// node film/sound.mjs   writes out/sound.wav. All of it is made here: a plucked
// lyre, struck metal, a low drum and air, on the times that the picture uses.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { CUTS, DURATION, LOCK, RACE } from './film.mjs'

const SR = 48000
const N = DURATION * SR
const L = new Float32Array(N)
const R = new Float32Array(N)
const wetL = new Float32Array(N)
const wetR = new Float32Array(N)
let seed = 7
const noise = () => ((seed = (seed * 16807) % 2147483647) / 2147483647) * 2 - 1
const hz = (midi) => 440 * 2 ** ((midi - 69) / 12)

function put(at, len, gain, pan, send, f) {
  const a = Math.round(at * SR)
  const n = Math.round(len * SR)
  const l = Math.cos(((pan + 1) * Math.PI) / 4) * gain
  const r = Math.sin(((pan + 1) * Math.PI) / 4) * gain
  for (let i = 0; i < n; i++) {
    const s = f(i / SR, i)
    const k = a + i
    if (k < 0 || k >= N) continue
    L[k] += s * l
    R[k] += s * r
    wetL[k] += s * l * send
    wetR[k] += s * r * send
  }
}

/** A string, plucked: noise that goes round a loop and loses its top. */
function lyre(at, midi, gain = 0.3, pan = 0, len = 2.4) {
  const p = SR / hz(midi)
  const size = Math.floor(p)
  const buf = Float32Array.from({ length: size }, noise)
  for (let k = 0; k < 2; k++) for (let i = 1; i < size; i++) buf[i] = (buf[i] + buf[i - 1]) / 2
  let prev = 0
  put(at, len, gain * 1.7, pan, 0.45, (t, i) => {
    const j = i % size
    const x = buf[j]
    buf[j] = (x * 0.5 + prev * 0.5) * 0.9965
    prev = x
    return x * Math.min(1, (len - t) * 8)
  })
}

const drum = (at, gain = 0.8) =>
  put(at, 0.7, gain, 0, 0.12, (t) => Math.sin(2 * Math.PI * (46 * t + 7 * (1 - Math.exp(-t * 26)))) * Math.exp(-t * 7) + noise() * 0.12 * Math.exp(-t * 90))

/** Struck metal: the coin. */
const metal = (at, gain = 0.2, pan = 0, f = 2100, long = 1) =>
  put(at, 1.6 * long, gain, pan, 0.5, (t) => {
    let s = 0
    for (const [m, a, d] of [[1, 1, 4], [1.51, 0.7, 5], [2.32, 0.5, 7], [3.17, 0.35, 10], [4.4, 0.2, 14]]) s += a * Math.sin(2 * Math.PI * f * m * t) * Math.exp((-t * d) / long)
    return s * 0.4
  })

const tick = (at, gain = 0.2, pan = 0, f = 900) =>
  put(at, 0.09, gain, pan, 0.2, (t) => (Math.sin(2 * Math.PI * f * t) + noise() * 0.5) * Math.exp(-t * 60))

/** Air that opens towards a cut. */
function air(to, len, gain = 0.16) {
  let y = 0
  put(to - len, len, gain, 0, 0.3, (t) => {
    const u = t / len
    y += (0.03 + 0.4 * u * u) * (noise() - y)
    return y * u * u
  })
}

const drone = (at, len, midi, gain = 0.09) =>
  put(at, len, gain, 0, 0.3, (t) => {
    const f = hz(midi)
    const e = Math.min(1, t / 0.6, (len - t) / 0.5)
    return e * (Math.sin(2 * Math.PI * f * t) + 0.5 * Math.sin(2 * Math.PI * f * 1.003 * t) + 0.35 * Math.sin(2 * Math.PI * f * 2 * t) + 0.18 * Math.sin(2 * Math.PI * f * 3.001 * t))
  })

const thud = (at, gain = 0.5) => put(at, 0.25, gain, 0, 0.1, (t) => (Math.sin(2 * Math.PI * 130 * t) + noise() * 0.4) * Math.exp(-t * 28))

const c = CUTS
// The coin, then the second one: the same sound twice.
metal(0.02, 0.2, -0.3)
drum(1, 1)
metal(1, 0.26, -0.45)
metal(1.09, 0.26, 0.45)
air(c.fast, 0.6)
drone(1, 7.4, 38)
// D minor, eighth notes, thinner where words are read.
const PHRASE = [50, 57, 62, 65, 64, 62, 57, 60]
for (let t = c.fast, i = 0; t < c.keep; t += 0.25, i++) lyre(t, PHRASE[i % 8] + (i % 16 > 7 ? 3 : 0), 0.2, i % 2 ? 0.35 : -0.35, 1.4)
drum(c.fast, 0.9)
for (let i = 0; i < 26; i++) tick(c.mocks + i * 0.022, 0.07, (i % 5) / 2.5 - 1, 1500 + (i % 7) * 90)
drum(c.mocks, 0.6)
drum(c.mocks + 1.15, 0.8)
metal(c.mocks + 1.6, 0.14, 0, 1500)
// Three things to keep: three chords.
;[[50, 57, 62], [53, 60, 65], [57, 62, 69]].forEach((ch, i) => {
  ch.forEach((m, k) => lyre(c.keep + 0.1 + i * 0.75 + k * 0.025, m, 0.26, k * 0.3 - 0.3, 2.6))
  drum(c.keep + 0.1 + i * 0.75, 0.5)
})
air(c.never, 0.5)
drone(c.never, 8, 38, 0.08)
drum(c.never, 0.7)
for (let i = 0; i < 24; i++) tick(c.never + 0.6 + i * 0.045, 0.045, (i % 3) * 0.2 - 0.2, 2200 + (i % 4) * 120)
lyre(c.never + 1.9, 69, 0.3)
lyre(c.never + 2.4, 65, 0.24)
lyre(c.never + 2.9, 62, 0.24)
// One note for each level of the search.
drum(c.check, 0.7)
;[50, 53, 57, 62, 65, 69, 74].forEach((m, i) => { lyre(c.check + 0.15 + i * 0.27, m, 0.3, i * 0.2 - 0.6, 2); tick(c.check + 0.15 + i * 0.27, 0.08, 0, 1800) })
metal(c.check + 1.9, 0.12, 0.3, 2640)
drum(c.check + 1.9, 0.6)
for (let i = 0; i < 6; i++) lyre(c.check + 2.4 + i * 0.25, [62, 69, 65, 74, 69, 65][i], 0.16, 0.2, 1.5)
air(c.run, 0.4)
drum(c.run + 0.1, 0.7)
thud(c.run + 0.8, 0.3)
thud(c.run + 0.9, 0.3)
drum(c.run + 1.25, 0.7)
metal(c.run + 1.25, 0.2, -0.3)
drum(c.run + 2, 1.1)
metal(c.run + 2, 0.24, 0.3)
drone(c.run + 2, 2, 37, 0.13)
drone(c.run + 2, 2, 38, 0.09)
// The race: a pulse, and each side of the picture has its own string.
air(c.control, 0.4)
drum(c.control, 0.9)
lyre(c.control + 0.05, 50, 0.3)
drone(c.control, 7, 38, 0.09)
for (let i = 0; i < 4; i++) drum(c.control + 1 + i * 0.5, 0.35)
RACE.forEach((t, i) => {
  const one = [0, 5, 6, 7].includes(i)
  const late = i >= 5
  thud(t, 0.42)
  lyre(t, one ? (late ? 49 : 50) : 57 + i, 0.32, one ? -0.6 : 0.6, 1.6)
  tick(t, 0.16, one ? -0.6 : 0.6, late ? 700 : 1300)
  if (late) drum(t, 0.7)
})
air(c.verdict, 0.5, 0.22)
drum(c.verdict, 1.1)
metal(c.verdict, 0.26, -0.45)
metal(c.verdict + 0.09, 0.26, 0.45)
drum(c.verdict + 0.4, 0.8)
drone(c.verdict, 3, 37, 0.1)
// The lock: the second hit is stopped dead.
for (let i = 0; i < 10; i++) tick(c.lock + 0.1 + i * 0.033, 0.06, 0, 2300)
drone(c.lock, 6.4, 41, 0.08)
LOCK.forEach((t, i) => {
  const one = i === 2 || i === 5
  thud(t, i === 2 ? 0.8 : 0.35)
  if (i !== 2) lyre(t, [53, 57, 0, 60, 65, 69][i], 0.3, one ? -0.6 : 0.6, 1.8)
})
drum(c.held, 1)
metal(c.held, 0.26, 0, 2100, 1.6)
;[53, 60, 65, 69, 72].forEach((m, i) => lyre(c.held + 0.1 + i * 0.13, m, 0.26, i * 0.3 - 0.6, 2.8))
;[60, 65, 69].forEach((m, i) => lyre(c.held + 0.85 + i * 0.12, m + 5, 0.2, 0.3 - i * 0.3, 2.4))
// The bust: strings that climb, then rest on the name.
air(c.bust + 0.5, 0.9, 0.24)
drone(c.bust, 7, 38, 0.1)
drone(c.bust, 7, 45, 0.06)
const CLIMB = [50, 57, 62, 64, 65, 69, 74, 76, 77, 81, 77, 76]
CLIMB.forEach((m, i) => lyre(c.bust + i * 0.25, m, 0.22, Math.sin(i) * 0.6, 2.6))
drum(c.bust, 0.7)
air(c.logo, 0.7, 0.2)
drum(c.logo + 0.5, 1.1)
metal(c.logo + 0.5, 0.2, -0.2, 2100, 2)
;[50, 57, 62, 66, 69, 74].forEach((m, i) => lyre(c.logo + 0.5 + i * 0.04, m, 0.32, i * 0.24 - 0.6, 3.4))
lyre(c.logo + 1.5, 78, 0.16, 0.4, 2.4)
lyre(c.logo + 2, 81, 0.14, -0.4, 1.9)

// A stone room: four combs and two all-passes on each side.
function room(x, spread) {
  const y = new Float32Array(N)
  for (const [d, g] of [[1687, 0.84], [1601, 0.83], [2053, 0.82], [2251, 0.81]]) {
    const b = new Float32Array(d + spread)
    let low = 0
    for (let i = 0; i < N; i++) {
      const j = i % b.length
      const o = b[j]
      low += 0.45 * (o - low)
      b[j] = x[i] + low * g
      y[i] += o * 0.25
    }
  }
  for (const d of [347 + spread, 113]) {
    const b = new Float32Array(d)
    for (let i = 0; i < N; i++) {
      const j = i % d
      const o = b[j]
      const v = y[i] + o * 0.6
      b[j] = v
      y[i] = o - v * 0.6
    }
  }
  return y
}
const a = room(wetL, 0)
const b = room(wetR, 23)
const pcm = Buffer.alloc(44 + N * 4)
pcm.write('RIFF', 0)
pcm.writeUInt32LE(36 + N * 4, 4)
pcm.write('WAVEfmt ', 8)
pcm.writeUInt32LE(16, 16)
pcm.writeUInt16LE(1, 20)
pcm.writeUInt16LE(2, 22)
pcm.writeUInt32LE(SR, 24)
pcm.writeUInt32LE(SR * 4, 28)
pcm.writeUInt16LE(4, 32)
pcm.writeUInt16LE(16, 34)
pcm.write('data', 36)
pcm.writeUInt32LE(N * 4, 40)
for (let i = 0; i < N; i++) {
  const end = Math.min(1, (N - i) / (SR * 0.6))
  pcm.writeInt16LE(Math.round(Math.tanh((L[i] + a[i] * 0.9) * 0.85) * end * 32000), 44 + i * 4)
  pcm.writeInt16LE(Math.round(Math.tanh((R[i] + b[i] * 0.9) * 0.85) * end * 32000), 46 + i * 4)
}
const out = join(dirname(fileURLToPath(import.meta.url)), '..', 'out')
mkdirSync(out, { recursive: true })
writeFileSync(join(out, 'sound.wav'), pcm)
console.log(join(out, 'sound.wav'))
