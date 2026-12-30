// node film/sound.mjs   writes out/sound.wav. All of it is made here, on the times
// that the picture uses. 120 BPM, so a bar is two seconds and the film is 28 bars.
// D minor all the way: Dm, Bb, F, C, and D major at the name.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { COURSES, CUTS as c, DURATION, LOCK, RACE, WORDS } from './film.mjs'

const SR = 48000
const N = DURATION * SR
const TAU = 2 * Math.PI
const bus = () => [new Float32Array(N), new Float32Array(N)]
const dry = bus() // what is struck
const bed = bus() // what is held, and gives way to the drum
const hall = bus() // what goes to the room
let seed = 7
const noise = () => ((seed = (seed * 16807) % 2147483647) / 2147483647) * 2 - 1
const hz = (midi) => 440 * 2 ** ((midi - 69) / 12)

function put(to, at, len, gain, pan, send, f) {
  const a = Math.round(at * SR)
  const n = Math.min(Math.round(len * SR), N - a)
  const l = Math.cos(((pan + 1) * Math.PI) / 4) * gain
  const r = Math.sin(((pan + 1) * Math.PI) / 4) * gain
  for (let i = 0; i < n; i++) {
    const s = f(i / SR)
    to[0][a + i] += s * l
    to[1][a + i] += s * r
    hall[0][a + i] += s * l * send
    hall[1][a + i] += s * r * send
  }
}

/** A soft string: each harmonic in tune, and the higher it is the sooner it dies. */
function pluck(at, midi, gain = 0.2, pan = 0, len = 1.8) {
  const f = hz(midi)
  put(dry, at, len, gain, pan, 0.35, (t) => {
    let s = 0
    for (let h = 1; h <= 7 && f * h < 9000; h++) s += (Math.sin(h * 0.9) / h ** 1.25) * Math.sin(TAU * f * h * t) * Math.exp(-t * (1.6 + h * 1.5))
    return s * Math.min(1, t * 400) * Math.min(1, (len - t) * 12)
  })
}

/** A chord that breathes in and out. */
function pad(at, len, notes, gain = 0.05, attack = 0.5, release = 0.35) {
  notes.forEach((m, k) => {
    for (const [cents, side] of [[-7, -0.85], [0, 0], [7, 0.85]]) {
      const f = hz(m + cents / 100)
      const start = (k * 2.1 + cents) % TAU
      put(bed, at, len, gain * 0.65, side, 0.5, (t) => {
        const e = Math.min(1, t / attack, (len - t) / release)
        // It opens and closes: held still, it is an organ.
        const open = 0.25 + 0.75 * Math.sin(Math.PI * Math.min(1, t / len))
        let s = Math.sin(TAU * f * t + start)
        for (let h = 2; h <= 5; h++) s += (open ** (h - 1) * Math.sin(TAU * f * h * t + start * h)) / h ** 2.1
        return s * e * e * (3 - 2 * e)
      })
    }
  })
}

const bass = (at, midi, len = 0.45, gain = 0.3) =>
  put(bed, at, len, gain, 0, 0, (t) => {
    const p = TAU * hz(midi) * t
    return (Math.sin(p) + 0.2 * Math.sin(2 * p) + 0.05 * Math.sin(3 * p)) * Math.min(1, t * 120, (len - t) * 18)
  })

const kicks = []
function kick(at, gain = 0.6) {
  kicks.push([at, gain])
  put(dry, at, 0.4, gain, 0, 0.02, (t) => Math.sin(TAU * (48 * t + 4.2 * (1 - Math.exp(-t * 32)))) * Math.exp(-t * 11) * Math.min(1, t * 900))
}

function hat(at, gain = 0.08, pan = 0.2) {
  let last = 0
  put(dry, at, 0.06, gain, pan, 0.08, (t) => {
    const n = noise()
    const s = n - last
    last = n
    return s * Math.exp(-t * 75)
  })
}

const rim = (at, gain = 0.09) =>
  put(dry, at, 0.12, gain, -0.15, 0.3, (t) => (Math.sin(TAU * 820 * t) + 0.6 * noise()) * Math.exp(-t * 55) * Math.min(1, t * 2000))

/** The weight under a cut. */
function boom(at, gain = 0.8) {
  kicks.push([at, 1])
  put(dry, at, 1.8, gain, 0, 0.25, (t) => Math.sin(TAU * (36.7 * t + 2.6 * (1 - Math.exp(-t * 18)))) * Math.exp(-t * 2.6) * Math.min(1, t * 500))
}

/** The coin: a small bell, always on a note of the chord. */
const coin = (at, midi, gain = 0.12, pan = 0, len = 2.6) =>
  put(dry, at, len, gain, pan, 0.7, (t) => {
    const p = TAU * hz(midi) * t
    return (Math.sin(p) * Math.exp(-t * 2.4) + 0.3 * Math.sin(2 * p) * Math.exp(-t * 4) + 0.16 * Math.sin(3 * p) * Math.exp(-t * 9) + 0.22 * Math.sin(2.756 * p) * Math.exp(-t * 14) + 0.12 * Math.sin(5.404 * p) * Math.exp(-t * 28)) * Math.min(1, t * 700) * Math.min(1, (len - t) * 6)
  })

function air(to, len, gain = 0.1) {
  let y = 0
  put(bed, to - len, len, gain, 0, 0.5, (t) => {
    const u = t / len
    y += (0.02 + 0.2 * u * u) * (noise() - y)
    return y * u * u * Math.min(1, (len - t) * 60)
  })
}

const Dm = [50, 57, 62, 65]
const Bb = [46, 53, 58, 62]
const F = [53, 57, 60, 65]
const C = [48, 55, 60, 64]
const D = [50, 57, 62, 66, 69]
/** Eighth notes over a chord. */
const ARP = [0, 2, 1, 3, 2, 1, 3, 2]
function arp(from, to, chord, gain, up = 12) {
  for (let t = from, i = 0; t < to - 0.01; t += 0.25, i++) pluck(t, chord[ARP[i % 8] % chord.length] + up, gain * (i % 2 ? 0.75 : 1), i % 2 ? 0.4 : -0.4)
}
const beat = (from, to, gain = 0.5) => {
  for (let t = from; t < to - 0.01; t += 0.5) {
    kick(t, gain)
    hat(t + 0.25)
    if (Math.round((t - from) * 2) % 2) rim(t)
  }
}

// One order, charged twice: the same bell, two times.
pad(0, 1.15, [50, 57], 0.05, 0.7)
coin(0.02, 86, 0.17, -0.3)
boom(1, 0.6)
coin(1, 86, 0.24, -0.4)
coin(1.125, 86, 0.24, 0.4)
pad(1, 2.1, Dm, 0.05, 0.1)
air(c.fast, 0.7)
// Code, fast.
beat(c.fast, c.mocks)
arp(c.fast, c.mocks, Dm, 0.17)
for (let t = c.fast; t < c.mocks - 0.01; t += 0.25) bass(t, 38, 0.2, 0.22)
pad(c.fast, 2.6, Dm, 0.035, 0.2)
// The mocks fall, and the drum with them.
kick(c.mocks, 0.6)
pad(c.mocks, 3.1, Bb, 0.06, 0.15)
bass(c.mocks, 34, 2.6, 0.24)
;[74, 70, 65, 62].forEach((m, i) => pluck(c.mocks + 1.25 + i * 0.25, m, 0.13, 0.3 - i * 0.2, 2))
coin(c.mocks + 1.75, 77, 0.07)
// The pyramid: a chord for each course, each higher, and the top opens in major.
;[Bb, F, C, D].forEach((chord, i) => {
  const at = COURSES[i]
  const top = i === 3
  chord.forEach((m, k) => pluck(at + k * 0.025, m + 12, top ? 0.17 : 0.15, k * 0.3 - 0.45, 2.4))
  pad(at, top ? 1.85 : 1.02, chord, 0.055, 0.06)
  bass(at, [34, 41, 36, 38][i], top ? 1.6 : 0.9, 0.26)
  if (top) boom(at, 0.6)
  else kick(at, 0.55)
  coin(at, [77, 81, 84, 86][i], top ? 0.2 : 0.08, i * 0.2 - 0.3)
})
air(COURSES[3], 0.7)
air(c.all, 0.5)
// All that it does: a note for each word, and the wall lights on a chord.
beat(c.all, c.folder - 1, 0.5)
pad(c.all, 2.02, Dm, 0.04, 0.1)
pad(c.all + 2, 1.8, Bb, 0.045, 0.1)
for (let t = c.all; t < c.folder - 0.8; t += 0.25) bass(t, t < c.all + 2 ? 38 : 34, 0.2, 0.22)
WORDS.forEach(({ at }, i) => {
  const m = [62, 65, 69, 74, 72, 69, 70, 74, 77, 74, 77, 82][i]
  pluck(at, m + 12, 0.17, i % 2 ? 0.45 : -0.45, 1.4)
  pluck(at, m, 0.1, i % 2 ? 0.45 : -0.45, 1.4)
  if (i < 3) kick(at, 0.6)
})
kick(c.folder - 0.75, 0.6)
C.forEach((m, k) => pluck(c.folder - 0.75 + k * 0.03, m + 12, 0.15, k * 0.3 - 0.45, 1.6))
pad(c.folder - 0.75, 0.78, C, 0.055, 0.06)
// One folder: it comes to rest, a small note for each file.
kick(c.folder, 0.5)
pad(c.folder, 3.02, F, 0.05, 0.1)
bass(c.folder, 41, 2.6, 0.22)
;[65, 69, 72, 77, 69, 81].forEach((m, i) => pluck(c.folder + 0.55 + i * 0.125, m + 12, 0.13, i * 0.15 - 0.4, 2))
coin(c.folder + 1.5, 84, 0.07)
// The rule.
pad(c.never, 3.52, Bb, 0.05, 0.3)
bass(c.never, 34, 1.9, 0.22)
arp(c.never + 0.5, c.check, Bb, 0.09)
coin(c.never + 1.9, 82, 0.06)
air(c.check, 0.5)
// One note for each level of the search.
beat(c.check, c.run, 0.4)
pad(c.check, 2.02, F, 0.045, 0.1)
pad(c.check + 2, 2.1, C, 0.045, 0.1)
for (let i = 0; i < 16; i++) bass(c.check + i * 0.25, i < 8 ? 41 : 36, 0.2, 0.2)
;[65, 69, 72, 77, 81, 84, 89].forEach((m, i) => pluck(c.check + 0.15 + i * 0.27, m, 0.15, i * 0.2 - 0.6, 2))
arp(c.check + 2, c.run, C, 0.12)
coin(c.check + 1.9, 84, 0.07, 0.3)
// The real service: it holds its breath, and breaks.
kick(c.run + 0.1, 0.5)
pad(c.run, 2.05, [50, 57, 62, 64], 0.05, 0.1)
bass(c.run + 0.1, 38, 1.8, 0.2)
kick(c.run + 1.25, 0.6)
pluck(c.run + 1.25, 69, 0.18, 0.3)
air(c.run + 2, 0.7, 0.13)
boom(c.run + 2, 0.95)
pad(c.run + 2, 2.1, [46, 53, 58, 62], 0.065, 0.05)
coin(c.run + 2, 74, 0.1, 0.3)
// What is left: three notes that fall, then a pulse that comes closer.
;[77, 76, 74].forEach((m, i) => pluck(c.run + 2.5 + i * 0.5, m, 0.12, 0.3 - i * 0.3, 2))
for (let i = 0; i < 12; i++) {
  hat(c.control + i * 0.25, 0.035 + i * 0.0035, i % 2 ? 0.4 : -0.2)
  pluck(c.control + i * 0.25, i % 2 ? 57 : 62, 0.08 + i * 0.004, i % 2 ? 0.4 : -0.4, 0.5)
}
// The race: a pulse, one string on each side. The late ones fall to the A.
kick(c.control, 0.6)
pad(c.control, 3.02, Dm, 0.05, 0.2)
for (let t = c.control; t < c.verdict - 0.01; t += 0.25) bass(t, t < RACE[5] ? 38 : 33, 0.16, t < c.race ? 0.14 : 0.2)
pad(c.race, 2.52, Dm, 0.035, 0.2)
pad(RACE[5], 1.55, [45, 52, 57, 61], 0.055, 0.1)
;[62, 65, 69, 72, 74, 61, 57, 52].forEach((m, i) => {
  const one = i === 0 || i >= 5
  kick(RACE[i], i >= 5 ? 0.6 : 0.42)
  hat(RACE[i] + 0.25, 0.04)
  pluck(RACE[i], m + 12, 0.2, one ? -0.6 : 0.6)
  pluck(RACE[i], m, 0.13, one ? -0.6 : 0.6)
})
air(c.verdict, 0.8, 0.14)
boom(c.verdict, 0.6)
coin(c.verdict, 86, 0.24, -0.4)
coin(c.verdict + 0.125, 86, 0.24, 0.4)
pad(c.verdict, 3.1, Bb, 0.06, 0.08)
bass(c.verdict, 34, 2.6, 0.22)
;[70, 69, 65].forEach((m, i) => pluck(c.verdict + 1 + i * 0.75, m + 12, 0.1, 0.3 - i * 0.3, 2))
for (let t = c.lock + 0.25; t < c.held; t += 0.5) hat(t, 0.05)
// The lock: one side waits, and the music opens.
pad(c.lock, 3.6, F, 0.045, 0.4)
bass(c.lock + 1, 41, 2.3, 0.2)
;[69, 72, 0, 77, 81, 84].forEach((m, i) => {
  if (m) pluck(LOCK[i], m, 0.18, i === 5 ? -0.6 : 0.6, 2)
  kick(LOCK[i], i === 2 ? 0.6 : 0.3)
})
air(c.held, 0.6)
// Held.
boom(c.held, 0.6)
coin(c.held, 84, 0.13, -0.2, 3)
beat(c.held, c.bust, 0.45)
pad(c.held, 1.52, C, 0.055, 0.06)
pad(c.held + 1.5, 1.6, Bb, 0.055, 0.1)
arp(c.held, c.held + 1.5, C, 0.16)
arp(c.held + 1.5, c.bust, Bb, 0.16)
for (let i = 0; i < 12; i++) bass(c.held + i * 0.25, i < 6 ? 36 : 34, 0.2, 0.22)
// The bust: it climbs, and rests on the name.
pad(c.bust, 1.6, Dm, 0.05, 0.5)
pad(c.bust + 1.5, 2.05, [48, 55, 60, 64, 67], 0.06, 0.4)
bass(c.bust, 38, 1.4, 0.2)
bass(c.bust + 1.5, 36, 1.9, 0.22)
;[62, 65, 69, 74, 77, 81, 79, 76, 79, 84, 88, 91, 88, 84].forEach((m, i) => pluck(c.bust + i * 0.25, m, 0.1 + i * 0.006, Math.sin(i * 1.3) * 0.6, 2.2))
air(c.logo + 0.5, 1.4, 0.16)
boom(c.logo + 0.5, 0.95)
coin(c.logo + 0.5, 86, 0.22, 0, 3.2)
pad(c.logo + 0.5, 3.5, D, 0.065, 0.14, 1.6)
bass(c.logo + 0.5, 38, 3.4, 0.24)
D.forEach((m, k) => pluck(c.logo + 0.5 + k * 0.03, m + 12, 0.17, k * 0.3 - 0.6, 3))
;[78, 81, 86].forEach((m, i) => pluck(c.logo + 1.5 + i * 0.25, m, 0.1, 0.4 - i * 0.4, 2))

// The bed gives way to each drum, and comes back.
const duck = new Float32Array(N).fill(1)
for (const [at, gain] of kicks) {
  const a = Math.round(at * SR)
  for (let i = 0; i < SR * 0.3 && a + i < N; i++) duck[a + i] = Math.min(duck[a + i], 1 - gain * 0.6 * Math.exp(-i / (SR * 0.09)) * Math.min(1, i / 200))
}

// The room: the sound through two seconds of noise that dies away, which has no ring of its own.
function fft(re, im, back) {
  const n = re.length
  for (let i = 1, j = 0; i < n; i++) {
    let bit = n >> 1
    for (; j & bit; bit >>= 1) j ^= bit
    j ^= bit
    if (i < j) { [re[i], re[j]] = [re[j], re[i]]; [im[i], im[j]] = [im[j], im[i]] }
  }
  for (let len = 2; len <= n; len <<= 1) {
    const half = len >> 1
    const cos = new Float64Array(half)
    const sin = new Float64Array(half)
    for (let k = 0; k < half; k++) { cos[k] = Math.cos((TAU * k) / len); sin[k] = (back ? 1 : -1) * Math.sin((TAU * k) / len) }
    for (let i = 0; i < n; i += len) {
      for (let k = 0; k < half; k++) {
        const p = i + k
        const q = p + half
        const x = re[q] * cos[k] - im[q] * sin[k]
        const y = re[q] * sin[k] + im[q] * cos[k]
        re[q] = re[p] - x; im[q] = im[p] - y; re[p] += x; im[p] += y
      }
    }
  }
  if (back) for (let i = 0; i < n; i++) { re[i] /= n; im[i] /= n }
}
function room(x) {
  const size = 2 ** Math.ceil(Math.log2(N + SR * 2))
  const [ar, ai, br, bi] = Array.from({ length: 4 }, () => new Float64Array(size))
  ar.set(x)
  let low = 0
  let deep = 0
  let sum = 0
  for (let i = 0; i < SR * 2; i++) {
    const t = i / SR
    low += (0.5 * Math.exp(-t * 1.6) + 0.04) * (noise() - low)
    deep += 0.02 * (low - deep)
    br[i + 900] = (low - deep) * Math.exp(-t * 3.2) * Math.min(1, t * 90)
    sum += br[i + 900] ** 2
  }
  for (let i = 0; i < size; i++) br[i] /= Math.sqrt(sum)
  fft(ar, ai)
  fft(br, bi)
  for (let i = 0; i < size; i++) {
    const r = ar[i] * br[i] - ai[i] * bi[i]
    ai[i] = ar[i] * bi[i] + ai[i] * br[i]
    ar[i] = r
  }
  fft(ar, ai, true)
  return ar
}

const mix = [0, 1].map((s) => {
  const wet = room(hall[s])
  return Float32Array.from({ length: N }, (_, i) => dry[s][i] + bed[s][i] * duck[i] + wet[i] * 0.55)
})
let most = 0
for (const side of mix) for (const v of side) most = Math.max(most, Math.abs(v))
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
  const end = Math.min(1, (N - i) / (SR * 1.2))
  for (const s of [0, 1]) pcm.writeInt16LE(Math.round((Math.tanh((mix[s][i] / most) * 1.8) / Math.tanh(1.8)) * end * 29000), 44 + i * 4 + s * 2)
}
const out = join(dirname(fileURLToPath(import.meta.url)), '..', 'out')
mkdirSync(out, { recursive: true })
writeFileSync(join(out, 'sound.wav'), pcm)
console.log(join(out, 'sound.wav'))
