// The film: `draw(ctx, t, assets)` paints the frame at `t` seconds.
// Every output, number and order on screen comes from ../evidence.
import { createCanvas } from '@napi-rs/canvas'
import {
  ascii, BLACK, clamp, coin, decay, DIM, dot, H, hash, inCubic, INK, inOut, lerp, mark, mono, outBack,
  outCubic, outExpo, ramp, GOLD, rise, serif, text, W, width,
} from './kit.mjs'

export const FPS = 60
export const DURATION = 56
const CX = W / 2

/** Where each scene starts, in seconds. The sound reads the same table. */
export const CUTS = {
  hook: 0, fast: 3, mocks: 5.5, pyramid: 8.5, all: 13.5, folder: 18, never: 21, check: 24.5, run: 28.5,
  control: 32.5, race: 35.5, verdict: 39.5, lock: 42.5, held: 46, bust: 49, logo: 52,
}
/** When each course of the pyramid lights, and then its top. */
export const COURSES = [0.2, 1.2, 2.2, 3.2].map((x) => CUTS.pyramid + x)
/** What one folder does, and when each word lands: slow for three, then fast. */
export const WORDS = [
  'Black box', 'End to end', 'TLA+', 'API tests', 'Races', 'Retries', 'Webhooks', 'Queues', 'Crashes', 'Providers', 'Regressions', 'Any language',
].map((word, i) => ({ word, at: CUTS.all + (i < 3 ? i * 0.5 : 1.5 + (i - 3) * 0.25) }))
/** Release times of the eight commands, then of the six with the lock. */
export const RACE = Array.from({ length: 8 }, (_, i) => CUTS.race + i * 0.5)
export const LOCK = Array.from({ length: 6 }, (_, i) => CUTS.lock + 1 + i * 0.375)

/** Motion blur is only worth its price where things fly. */
export function samples(t) {
  const c = CUTS
  const hot = [[0.95, 1.4], [2.75, 3.3], [5.4, 5.8], [c.control - 0.1, c.control + 0.4], [c.verdict - 0.1, c.verdict + 0.4],
    [c.held - 0.1, c.held + 0.4], [c.logo - 0.1, c.logo + 0.7]]
  return hot.some(([a, b]) => t >= a && t < b) ? 6 : 1
}

// ---- one order, charged twice ----

function hook(ctx, t) {
  const hit = 1
  const out = inCubic(ramp(t, 2.7, 0.3))
  const u = outExpo(ramp(t, hit, 0.55))
  const shake = decay(t, hit, 0.35) * 16
  ctx.save()
  ctx.translate(Math.sin(t * 95) * shake, Math.cos(t * 81) * shake)
  const r = 262 * (1 - out * 0.96)
  const y = lerp(392, H / 2, out)
  const gap = lerp(330 * u, 0, out)
  const turn = -0.75 + t * 0.55
  if (t >= hit) coin(ctx, CX + gap, y, r, { turn: turn + (1 - u) * 5, color: GOLD })
  coin(ctx, CX - gap, y, r, { turn, color: INK })
  ctx.globalAlpha = 1 - out
  const f = serif(176, 600)
  const a = 'One order.'
  const b = 'Charged twice.'
  const wa = width(ctx, a, f, -3)
  const wb = width(ctx, b, f, -3)
  const both = wa + 46 + wb
  const x = lerp(CX - wa / 2, CX - both / 2, outExpo(ramp(t, hit - 0.34, 0.4)))
  text(ctx, a, x, 880, { font: f, track: -3 })
  if (t >= hit) {
    const s = 1 + 0.04 * (1 - outExpo(ramp(t, hit, 0.3)))
    ctx.save()
    ctx.translate(x + wa + 46, 880)
    ctx.scale(s, s)
    text(ctx, b, 0, 0, { font: f, color: GOLD, track: -3 })
    ctx.restore()
  }
  if (t >= 1.5) {
    text(ctx, 'HTTP 201', CX - 330, 1000, { font: mono(50), color: DIM, align: 'center' })
    text(ctx, 'HTTP 201', CX + 330, 1000, { font: mono(50), color: DIM, align: 'center' })
  }
  ctx.restore()
}

// ---- AI writes code fast ----

const CODE = [
  "app.post('/charge', async (req, res) => {", 'const order = await orders.find(req.body.id)',
  "if (order.status !== 'open') return res.status(409)", 'await charges.insert({ orderId: order.id })',
  "await orders.update(order.id, { status: 'paid' })", 'return res.status(201).json({ ok: true })',
  "it('charges an open order', async () => {", "orders.find.mockResolvedValue({ status: 'open' })",
  'expect(charges.insert).toHaveBeenCalledOnce()', 'const wallet = await wallets.lock(tx, id)',
]

function fast(ctx, t) {
  const u = t - CUTS.fast
  const speed = 900 + 2600 * outCubic(ramp(u, 0, 1.2))
  for (let j = 0; j < 23; j++) {
    const k = 0.5 + hash(j) * 1.1
    const s = CODE[j % CODE.length] + '   ' + CODE[(j * 3 + 1) % CODE.length] + '   '
    const w = s.length * 21.6
    let x = -((u * speed * k + hash(j + 9) * 2000) % w)
    const mid = Math.abs(j - 11) < 3.2
    for (; x < W; x += w) text(ctx, s, x, 40 + j * 48, { font: mono(36, 400), color: INK, alpha: (mid ? 0 : 0.13 + 0.2 * hash(j + 4)) * ramp(u, 0, 0.15) })
  }
  rise(ctx, 'AI writes code fast', CX - 20, 602, { t, at: CUTS.fast + 0.1, font: serif(212), size: 212, align: 'center', track: -4, d: 0.4 })
  const f = outExpo(ramp(u, 0, 0.6))
  // The coin is the full stop.
  const end = CX - 20 + width(ctx, 'AI writes code fast', serif(212), -4) / 2 + 34
  dot(ctx, lerp(CX, end, f), lerp(H / 2, 586, f), 17, INK, 0.25)
}

// ---- the mocks ----

function mocks(ctx, t) {
  const u = t - CUTS.mocks
  const fall = 1.15
  ctx.save()
  ctx.lineCap = 'round'
  ctx.lineJoin = 'round'
  for (let j = 0; j < 9; j++) {
    for (let i = 0; i < 16; i++) {
      const n = j * 16 + i
      const on = hash(n) * 0.35
      if (u < on) continue
      const f = Math.max(0, u - fall - hash(n + 50) * 0.55 - (8 - j) * 0.02)
      const y = 60 + j * 120 + f * f * 1900
      if (y > H + 80) continue
      const s = outBack(ramp(u, on, 0.25)) * 25
      ctx.save()
      ctx.translate(60 + i * 120 + f * (hash(n + 7) - 0.5) * 260, y)
      ctx.rotate(f * (hash(n + 3) - 0.5) * 7)
      ctx.globalAlpha = lerp(0.75, 0.2, ramp(u, 0.35, 0.3))
      ctx.strokeStyle = INK
      ctx.lineWidth = 8
      ctx.beginPath()
      ctx.moveTo(-s, 0)
      ctx.lineTo(-s * 0.25, s * 0.75)
      ctx.lineTo(s, -s * 0.8)
      ctx.stroke()
      ctx.restore()
    }
  }
  ctx.restore()
  const opt = { t, font: serif(196), size: 196, align: 'center', track: -4, d: 0.45 }
  rise(ctx, 'Mocked unit tests', CX, 500, { ...opt, at: CUTS.mocks + 0.35 })
  rise(ctx, 'only test the mocks.', CX, 706, { ...opt, at: CUTS.mocks + 0.6 })
  // What they did not see is still there.
  const p = outBack(ramp(u, 1.6, 0.35))
  if (u > 1.6) dot(ctx, CX, 860, 24 * p, GOLD, 0.3)
}

// ---- the pyramid: what to keep, and what to leave ----

const APEX = 96
const BASE = 1010
const slope = (y) => ((y - APEX) / (BASE - APEX)) * 830
const TIERS = [[776, BASE], [538, 758], [APEX, 520]]

function tier([y0, y1], ctx) {
  ctx.beginPath()
  ctx.moveTo(CX - slope(y0), y0)
  ctx.lineTo(CX + slope(y0), y0)
  ctx.lineTo(CX + slope(y1), y1)
  ctx.lineTo(CX - slope(y1), y1)
  ctx.closePath()
}

function pyramid(ctx, t) {
  const gold = outExpo(ramp(t, COURSES[3], 0.5))
  TIERS.forEach((box, i) => {
    const on = outExpo(ramp(t, COURSES[i], 0.6))
    const top = i === 2
    ctx.save()
    tier(box, ctx)
    ctx.clip()
    if (on > 0) {
      // The stone lights from the middle to its sides.
      ascii(ctx, {
        x: 80, y: Math.floor(box[0] / 18) * 18, w: W - 160, h: box[1] - box[0] + 18, cw: 11, ch: 18, floor: 0.25, back: 0.25,
        light(x, y, a, b) {
          const d = Math.abs(x - CX) / 860
          const front = clamp((on * 1.15 - d) * 5)
          const joint = b % 4 === 0 || (a + (b >> 2) * 7) % 15 === 0
          return front * ((joint ? 0.05 : 0.15 + 0.12 * hash(a * 7 + b * 131)) + 0.5 * decay(t, COURSES[i], 0.7))
        },
      })
    }
    if (top && gold > 0) {
      ctx.fillStyle = GOLD
      ctx.fillRect(0, lerp(box[1], box[0], gold), W, H)
    }
    ctx.restore()
    ctx.save()
    tier(box, ctx)
    ctx.lineWidth = 4
    ctx.strokeStyle = top && gold > 0.5 ? GOLD : INK
    ctx.globalAlpha = lerp(0.22, 1, on)
    ctx.stroke()
    ctx.restore()
  })
  const say = (s, y, size, at, color = INK) => {
    if (t >= at) rise(ctx, s, CX, y, { t, at, font: serif(size, 700), size, align: 'center', track: -2, d: 0.4, color })
  }
  say('Linters + strict types', 930, 128, COURSES[0] + 0.05)
  say('Tests for pure functions', 684, 96, COURSES[1] + 0.05)
  if (gold < 0.4) {
    say('And', 385, 92, COURSES[2] + 0.05)
    say('the rest…', 478, 92, COURSES[2] + 0.12)
  } else {
    say('Leave it', 385, 104, COURSES[3] + 0.06, BLACK)
    say('with us.', 484, 104, COURSES[3] + 0.12, BLACK)
  }
  // The coin goes up with the light, and stays on the top.
  const from = [900, 648, 440, APEX - 34]
  let y = 860
  let x = CX
  COURSES.forEach((at, i) => {
    const u = outExpo(ramp(t, at, 0.45))
    y = lerp(y, from[i], u)
    x = lerp(x, i === 3 ? CX : CX - slope(from[i]) - 52, u)
  })
  dot(ctx, x, y, 22, gold > 0.5 ? GOLD : INK, 0.35)
}

// ---- all that it does, fast ----

function all(ctx, t) {
  const k = WORDS.findLastIndex(({ at }) => t >= at)
  const over = CUTS.folder - 0.75
  const end = outExpo(ramp(t, over, 0.35))
  const place = (i) => [CX + ((i % 3) - 1) * 590, 218 + Math.floor(i / 3) * 215]
  WORDS.forEach(({ word, at }, i) => {
    if (t < at) return
    const [x, y] = place(i)
    const first = i < 3
    // It lands large in the middle, then goes to its place in the wall.
    const last = i === WORDS.length - 1
    const next = last ? over : WORDS[i + 1].at
    const go = outExpo(ramp(t, next, 0.3))
    const hit = 1 + 0.12 * (1 - outExpo(ramp(t, at, 0.2)))
    const size = lerp(first ? 290 : 250, 88, go)
    ctx.save()
    ctx.translate(lerp(CX, x, go), lerp(H / 2 + 70, y + 25, go))
    ctx.scale(hit, hit)
    text(ctx, word, 0, 0, { font: serif(size, 700), align: 'center', track: -2, color: i === k && !end ? GOLD : INK, alpha: lerp(1, lerp(0.1, 1, end), go) })
    ctx.restore()
  })
}

// ---- one folder ----

/** The files of examples/python-wallet/anabasis. */
const FILES = [
  ['anabasis/', 0], ['flows/', 1], ['double-click.ts', 2], ['wallet.ts', 2], ['tests/', 1], ['open.ts', 2],
]

function folder(ctx, t) {
  const c = CUTS.folder
  rise(ctx, 'All from a single folder', CX, 235, { t, at: c + 0.05, font: serif(164), size: 164, align: 'center', track: -4, d: 0.4 })
  rise(ctx, 'of TypeScript files.', CX, 400, { t, at: c + 0.2, font: serif(164), size: 164, align: 'center', track: -4, d: 0.4 })
  const f = mono(66, 600)
  FILES.forEach(([name, deep], i) => {
    const at = c + 0.55 + i * 0.125
    const u = outExpo(ramp(t, at, 0.25))
    const y = 540 + i * 90
    const x = 640 + deep * 100
    if (deep && u > 0) {
      ctx.save()
      ctx.globalAlpha = 0.4 * u
      ctx.fillStyle = INK
      ctx.fillRect(x - 72, y - 24, 48 * u, 4)
      ctx.fillRect(x - 72, y - 24 - (i === 3 ? 90 : i === 4 ? 270 : 56), 4, i === 3 ? 90 : i === 4 ? 270 : 56)
      ctx.restore()
    }
    const ts = name.endsWith('.ts')
    text(ctx, ts ? name.slice(0, -3) : name, x, y, { font: f, color: ts ? INK : DIM, alpha: u })
    if (ts) text(ctx, '.ts', x + width(ctx, name.slice(0, -3), f), y, { font: f, color: GOLD, alpha: u })
  })
}

// ---- the rule ----

function never(ctx, t) {
  const c = CUTS.never
  rise(ctx, 'Say what must never happen.', CX, 300, { t, at: c + 0.1, font: serif(134), size: 134, align: 'center', track: -2, d: 0.45 })
  const rows = [
    ["never('negative balance',", INK],
    ['  () => wallet.available < 0)', INK],
  ]
  const f = mono(86, 600)
  const cw = width(ctx, 'm', f)
  const x = 210
  let typed = Math.floor(Math.max(0, t - c - 0.6) * 46)
  rows.forEach(([s, color], i) => {
    const n = clamp(typed, 0, s.length)
    typed -= s.length
    text(ctx, s.slice(0, n), x, 580 + i * 132, { font: f, color })
    if (i === 0) text(ctx, 'never'.slice(0, n), x, 580, { font: f, color: GOLD })
  })
  const lit = ramp(t, c + 1.9, 0.3)
  ctx.save()
  ctx.fillStyle = INK
  ctx.fillRect(x + cw * 8, 740, cw * 20 * outExpo(lit), 7)
  ctx.restore()
  text(ctx, 'flows/wallet.ts', x, 905, { font: mono(48), color: DIM, alpha: ramp(t, c + 0.5, 0.3) })
  text(ctx, 'TypeScript', W - 210, 905, { font: mono(48), color: DIM, align: 'right', alpha: ramp(t, c + 0.5, 0.3) })
  dot(ctx, x - 78, lerp(748, 552, outExpo(ramp(t, c, 0.5))), 24, INK, 0.2)
}

// ---- every order in the model ----

/** The states of examples/python-wallet/anabasis/flows/wallet.ts, searched here again. */
export function graph() {
  const step = (s) => {
    const out = []
    for (const i of [0, 1]) {
      const go = (status, money) => {
        const n = structuredClone(s)
        n.tx[i] = status
        n.money += money
        out.push(n)
      }
      if (s.tx[i] === 'NONE' && s.money >= 4) go('PROCESSING', -4)
      if (s.tx[i] === 'PROCESSING') { go('APPROVED', 0); go('FAILED', 4) }
      if (s.tx[i] === 'APPROVED') go('REFUNDED', 3)
    }
    return out
  }
  const first = { money: 7, tx: ['NONE', 'NONE'] }
  const ids = new Map([[JSON.stringify(first), 0]])
  const nodes = [{ s: first, level: 0 }]
  const edges = []
  for (let a = 0; a < nodes.length; a++) {
    for (const s of step(nodes[a].s)) {
      const key = JSON.stringify(s)
      if (!ids.has(key)) { ids.set(key, nodes.length); nodes.push({ s, level: nodes[a].level + 1 }) }
      edges.push([a, ids.get(key)])
    }
  }
  const levels = []
  nodes.forEach((n, i) => (levels[n.level] ??= []).push(i))
  levels.forEach((l, k) => l.forEach((i, j) => {
    nodes[i].x = 210 + k * 250
    nodes[i].y = 385 + (j - (l.length - 1) / 2) * 134
  }))
  return { nodes, edges }
}
const G = graph()

function check(ctx, t) {
  const c = CUTS.check
  const time = (l) => c + 0.15 + l * 0.27
  ctx.save()
  ctx.lineWidth = 4
  for (const [a, b] of G.edges) {
    const p = G.nodes[a]
    const q = G.nodes[b]
    const u = inOut(ramp(t, time(p.level), 0.27))
    if (u <= 0) continue
    const at = (v) => {
      const m = (p.x + q.x) / 2
      const k = 1 - v
      return [k ** 3 * p.x + 3 * k * k * v * m + 3 * k * v * v * m + v ** 3 * q.x, k ** 3 * p.y + 3 * k * k * v * p.y + 3 * k * v * v * q.y + v ** 3 * q.y]
    }
    ctx.strokeStyle = INK
    ctx.globalAlpha = 0.42
    ctx.beginPath()
    for (let i = 0; i <= 24; i++) ctx.lineTo(...at((i / 24) * u))
    ctx.stroke()
    ctx.globalAlpha = 1
    if (u < 1) dot(ctx, ...at(u), 11, INK, 0.35)
  }
  ctx.restore()
  for (const n of G.nodes) {
    const s = n.level ? outBack(ramp(t, time(n.level), 0.3)) : 1 // the coin is there from the cut
    if (!n.level || t >= time(n.level)) dot(ctx, n.x, n.y, (n.level ? 17 : 26) * s, INK, 0.12)
  }
  rise(ctx, 'Every order in the model.', 150, 905, { t, at: c + 0.2, font: serif(128), size: 128, track: -2, d: 0.45 })
  text(ctx, 'anabasis check', 154, 1005, { font: mono(64, 600), color: DIM, alpha: ramp(t, c + 0.3, 0.25) })
  if (t > c + 1.9) {
    const s = 1 + 0.2 * (1 - outExpo(ramp(t, c + 1.9, 0.3)))
    ctx.save()
    ctx.translate(1770, 1005)
    ctx.scale(s, s)
    text(ctx, '✓ 21 states, 15ms', 0, 0, { font: mono(64, 700), align: 'right' })
    ctx.restore()
  }
}

// ---- the service breaks the rule ----

function run(ctx, t) {
  const c = CUTS.run
  const steps = [[c + 0.1, '7'], [c + 1.25, '3'], [c + 2, '-1']]
  const k = steps.findLastIndex(([a]) => t >= a)
  const bad = k === 2
  const shake = bad ? decay(t, steps[2][0], 0.4) * 20 : 0
  ctx.save()
  ctx.translate(Math.sin(t * 90) * shake, Math.cos(t * 77) * shake)
  rise(ctx, 'Then run it against', 130, 268, { t, at: c + 0.05, font: serif(134), size: 134, track: -2, d: 0.4 })
  rise(ctx, 'the real service.', 130, 408, { t, at: c + 0.2, font: serif(134), size: 134, track: -2, d: 0.4 })
  text(ctx, 'anabasis run', 134, 520, { font: mono(64, 600), color: DIM, alpha: ramp(t, c + 0.3, 0.25) })
  if (k >= 0) {
    const u = outExpo(ramp(t, steps[k][0], 0.35))
    ctx.save()
    ctx.beginPath()
    ctx.rect(1100, 60, 820, 660)
    ctx.clip()
    if (k > 0) text(ctx, steps[k - 1][1], 1500, 640 + u * 720, { font: mono(560, 700), align: 'center', track: -30 })
    text(ctx, steps[k][1], 1500, 640 - (1 - u) * 720, { font: mono(560, 700), align: 'center', track: -30, color: bad ? GOLD : INK })
    ctx.restore()
  }
  const post = (i, at) => {
    const u = outExpo(ramp(t, at, 0.3))
    text(ctx, 'POST /tx/open  t1', 134 - (1 - u) * 90, 672 + i * 78, { font: mono(54), alpha: u })
    text(ctx, '200', 800, 672 + i * 78, { font: mono(54, 700), alpha: ramp(t, steps[i + 1][0], 0.1) })
  }
  post(0, c + 0.8)
  post(1, c + 0.9)
  if (bad) {
    const u = outExpo(ramp(t, steps[2][0] + 0.15, 0.35))
    ctx.fillStyle = GOLD
    ctx.fillRect(0, 840, W * u, 240)
    if (u > 0.5) {
      text(ctx, "never 'negative balance' happened", 134, 938, { font: mono(64, 700), color: BLACK })
      text(ctx, 'wallet.available = -1', 134, 1026, { font: mono(64, 700), color: BLACK })
    }
  }
  ctx.restore()
}

// ---- the race, one query at a time ----

const LX = [330, 1130]
const ROW = 96
const TOP = 268

function lanes(ctx, t, at, head) {
  LX.forEach((x, i) => {
    const u = outExpo(ramp(t, at + i * 0.1, 0.5))
    ctx.save()
    ctx.globalAlpha = 0.35
    ctx.fillStyle = INK
    ctx.fillRect(x - 60, 205, 4, 830 * u)
    ctx.restore()
    text(ctx, head, x, 180, { font: mono(58, 700), alpha: u })
  })
}

function control(ctx, t) {
  const c = CUTS.control
  const up = inOut(ramp(t, CUTS.race - 0.55, 0.5))
  ctx.save()
  ctx.globalAlpha = 1 - up
  rise(ctx, 'Now control the race.', CX, 560 - up * 200, { t, at: c + 0.05, font: serif(200), size: 200, align: 'center', track: -4, d: 0.45 })
  text(ctx, 'interleave: { order: [1, 2, 2, 2, 2, 1, 1, 1] }', CX, 720 - up * 200, { font: mono(56, 600), color: DIM, align: 'center', alpha: ramp(t, c + 0.5, 0.3) })
  ctx.restore()
  if (up > 0) lanes(ctx, t, CUTS.race - 0.5, 'POST /charge')
}

/** Order 1 2 2 2 2 1 1 1. BEGIN is not held by the proxy, so it is not counted. */
const STEPS = [
  [0, 'SELECT', 'open'], [1, 'SELECT', 'open'], [1, 'INSERT', ''], [1, 'UPDATE', ''], [1, 'COMMIT', ''],
  [0, 'INSERT', ''], [0, 'UPDATE', ''], [0, 'COMMIT', ''],
]

function race(ctx, t) {
  lanes(ctx, t, CUTS.race - 0.5, 'POST /charge')
  // Request 1 stands still with what it read.
  const held = ramp(t, RACE[1], 0.2)
  if (held > 0) {
    const y0 = TOP + ROW * 0.62
    const y1 = TOP + ROW * 4.6
    const len = (y1 - y0) * ramp(t, RACE[1], RACE[5] - RACE[1])
    ctx.save()
    ctx.setLineDash([10, 14])
    ctx.strokeStyle = t >= RACE[5] ? GOLD : INK
    ctx.lineWidth = 6
    ctx.beginPath()
    ctx.moveTo(LX[0] + 36, y0)
    ctx.lineTo(LX[0] + 36, y0 + len)
    ctx.stroke()
    ctx.restore()
    text(ctx, "still 'open'", LX[0] + 80, TOP + ROW * 2.7, { font: serif(92, 600), color: t >= RACE[5] ? GOLD : INK, alpha: ramp(t, RACE[2], 0.3) })
  }
  STEPS.forEach(([lane, sql, read], i) => {
    const at = RACE[i]
    if (t < at) return
    const u = outExpo(ramp(t, at, 0.3))
    const second = i >= 5
    const y = TOP + i * ROW + 26
    const x = LX[lane]
    const color = second ? GOLD : INK
    ctx.save()
    ctx.globalAlpha = decay(t, at, 0.5) * 0.9
    ctx.fillStyle = color
    ctx.fillRect(x - 24, y - 62, 640, 82)
    ctx.restore()
    text(ctx, sql, x - (1 - u) * 16, y, { font: mono(72, 700), color: decay(t, at, 0.5) > 0.45 ? BLACK : color })
    if (read) text(ctx, `→ ${read}`, x + 300, y, { font: mono(72, 500), color: decay(t, at, 0.5) > 0.45 ? BLACK : DIM })
  })
  const k = STEPS.findLastIndex((_, i) => t >= RACE[i])
  text(ctx, 'Postgres', LX[1], 862, { font: mono(64), color: DIM })
  text(ctx, 'order ' + STEPS.slice(0, k + 1).map(([l]) => l + 1).join(' '), LX[1], 950, { font: mono(58), color: DIM })
  if (k >= 0) {
    const from = k ? STEPS[k - 1][0] : 0
    const u = outExpo(ramp(t, RACE[k], 0.28))
    dot(ctx, lerp(LX[from], LX[STEPS[k][0]], u) - 58, lerp(TOP + Math.max(0, k - 1) * ROW, TOP + k * ROW, u), 21, k >= 5 ? GOLD : INK, 0.35)
  }
}

// ---- the verdict ----

function verdict(ctx, t) {
  const c = CUTS.verdict
  const u = outExpo(ramp(t, c, 0.5))
  const shake = decay(t, c, 0.35) * 14
  ctx.save()
  ctx.translate(Math.sin(t * 95) * shake, Math.cos(t * 83) * shake)
  coin(ctx, CX - 330, 392, 262, { turn: -0.7 + (t - c) * 0.45 - (1 - u) * 4 })
  coin(ctx, CX + 330, 392, 262, { turn: -0.7 + (t - c) * 0.45 + (1 - u) * 4, color: GOLD })
  text(ctx, 'charges', CX, 800, { font: mono(58, 600), color: DIM, align: 'center', alpha: ramp(t, c + 0.25, 0.2) })
  if (t > c + 0.4) {
    const s = 1 + 0.3 * (1 - outExpo(ramp(t, c + 0.4, 0.3)))
    ctx.save()
    ctx.translate(CX, 938)
    ctx.scale(s, s)
    text(ctx, 'expected 1, got 2', 0, 0, { font: mono(124, 700), color: GOLD, align: 'center' })
    ctx.restore()
  }
  ctx.restore()
}

// ---- the lock. Order 2 2 1 2 2 1, one wait. ----

const FIXED = [
  [1, 'SELECT', 'open'], [1, 'INSERT', ''], [0, 'SELECT', ''], [1, 'UPDATE', ''], [1, 'COMMIT', ''], [0, 'COMMIT', ''],
]

function lock(ctx, t) {
  const c = CUTS.lock
  const up = inOut(ramp(t, c + 0.6, 0.4))
  const y = lerp(600, 200, up)
  const f = mono(lerp(96, 76, up), 700)
  const a = 'SELECT … '
  const b = 'FOR UPDATE'
  const wa = width(ctx, a, f)
  const wb = width(ctx, b, f)
  const x = CX - (wa + wb) / 2
  text(ctx, a, x, y, { font: f, color: DIM })
  const n = Math.floor(clamp((t - c - 0.1) * 30, 0, b.length))
  text(ctx, b.slice(0, n), x + wa, y, { font: f })
  if (up <= 0) return
  const top = 372
  const row = 112
  LX.forEach((lx) => {
    ctx.save()
    ctx.globalAlpha = 0.35 * up
    ctx.fillStyle = INK
    ctx.fillRect(lx - 60, 290, 4, 740 * outExpo(ramp(t, c + 0.95, 0.4)))
    ctx.restore()
  })
  FIXED.forEach(([lane, sql, read], i) => {
    if (t < LOCK[i]) return
    const u = outExpo(ramp(t, LOCK[i], 0.25))
    const yy = top + i * row
    text(ctx, sql, LX[lane] - (1 - u) * 16, yy, { font: mono(72, 700), alpha: u })
    if (read) text(ctx, `→ ${read}`, LX[lane] + 300, yy, { font: mono(72), color: DIM, alpha: u })
  })
  // The second request waits on the row until the first one commits.
  const w = ramp(t, LOCK[2], LOCK[4] - LOCK[2])
  if (t >= LOCK[2]) {
    const y0 = top + 2 * row + 34
    ctx.fillStyle = INK
    ctx.fillRect(LX[0], y0, 14, (row * 2 - 60) * w)
    text(ctx, 'waits', LX[0] + 54, top + row * 3.05, { font: serif(104) })
    text(ctx, '→ paid', LX[0] + 54, top + row * 4, { font: mono(72, 700), alpha: ramp(t, LOCK[4] + 0.1, 0.12) })
  }
  const k = FIXED.findLastIndex((_, i) => t >= LOCK[i])
  if (k >= 0) {
    const from = k ? FIXED[k - 1][0] : 1
    const u = outExpo(ramp(t, LOCK[k], 0.22))
    dot(ctx, lerp(LX[from], LX[FIXED[k][0]], u) - 58, top - 24 + lerp(Math.max(0, k - 1), k, u) * row, 21, INK, 0.35)
  }
}

// ---- held ----

function held(ctx, t) {
  const c = CUTS.held
  const u = outExpo(ramp(t, c, 0.5))
  const gone = inCubic(ramp(t, c + 2.7, 0.3))
  coin(ctx, 500, H / 2, 370 * (0.4 + 0.6 * u) * (1 + gone * 0.3), { turn: -0.7 + (t - c) * 0.45 - (1 - u) * 3, cw: 11, ch: 18, alpha: 1 - gone })
  ctx.save()
  ctx.globalAlpha = 1 - gone
  rise(ctx, 'One charge.', 960, 430, { t, at: c + 0.1, font: serif(188), size: 188, track: -4, d: 0.45 })
  text(ctx, '409 · 201', 968, 580, { font: mono(100, 700), alpha: ramp(t, c + 0.4, 0.2) })
  rise(ctx, 'Held in seven', 960, 760, { t, at: c + 0.75, font: serif(124), size: 124, track: -2, d: 0.45 })
  rise(ctx, 'different orders.', 960, 884, { t, at: c + 0.9, font: serif(124), size: 124, track: -2, d: 0.45 })
  ctx.restore()
}

// ---- the bust, then the name ----

const CW = 8
const CH = 13
const COLS = Math.ceil(W / CW)
const ROWS = Math.ceil(H / CH)
const small = createCanvas(COLS, ROWS)
const sctx = small.getContext('2d', { willReadFrequently: true })
const soft = createCanvas(COLS >> 3, ROWS >> 3)
const fctx = soft.getContext('2d')
const layer = createCanvas(W, H)
const lctx = layer.getContext('2d')

/** The frame of the plate that shows at `t`. The bust comes to rest soon after the logo. */
export const plateFrame = (t) => clamp(Math.floor(((t - CUTS.bust) / 4.3) * 359), 0, 359)

function bust(ctx, t, plate) {
  const c = CUTS.bust
  const side = inOut(ramp(t, CUTS.logo - 0.15, 0.8)) * 455
  if (plate) {
    sctx.fillStyle = '#000'
    sctx.fillRect(0, 0, COLS, ROWS)
    sctx.imageSmoothingQuality = 'high'
    sctx.drawImage(plate, 0, 0, COLS, ROWS)
    const px = sctx.getImageData(0, 0, COLS, ROWS).data
    // The light around each cell: what differs from it is drawn stronger, as in an engraving.
    fctx.imageSmoothingQuality = 'high'
    fctx.drawImage(small, 0, 0, COLS >> 3, ROWS >> 3)
    sctx.drawImage(soft, 0, 0, COLS, ROWS)
    const around = sctx.getImageData(0, 0, COLS, ROWS).data
    // The marble comes in behind a slanted front, and stops: half stays characters.
    const front = lerp(-500, 1010, inOut(ramp(t, c + 1.3, 1.5)))
    const slant = (x, y) => x + (y - H / 2) * 0.32
    ctx.save()
    ctx.translate(side, 0)
    ascii(ctx, {
      x: 0, y: 0, w: W, h: H, cw: CW, ch: CH, floor: 0.3, back: 0.5,
      light(x, y, i, j) {
        if (slant(x, y) < front - 30) return 0
        const l = px[(j * COLS + i) * 4] / 255
        return l < 0.025 ? 0 : clamp(0.05 + l * 0.72 + (l - around[(j * COLS + i) * 4] / 255) * 2.1, 0.05, 1)
      },
      move(i, j) {
        const n = j * COLS + i
        const u = outExpo(ramp(t, c + hash(n) * 0.45, 0.75))
        if (u >= 1) return [0, 0, 1]
        const lane = hash(n + 5) < 0.5 ? LX[0] : LX[1]
        return [(lane - i * CW) * (1 - u), (hash(n + 11) - 0.5) * 1500 * (1 - u), clamp(u * 1.6)]
      },
    })
    if (front > -400) {
      lctx.globalCompositeOperation = 'source-over'
      lctx.clearRect(0, 0, W, H)
      lctx.drawImage(plate, 0, 0)
      lctx.globalCompositeOperation = 'destination-in'
      const g = lctx.createLinearGradient(front - 40, H / 2, front + 14, H / 2 + 54 * 0.32)
      g.addColorStop(0, '#fff')
      g.addColorStop(1, 'rgba(255,255,255,0)')
      lctx.fillStyle = g
      lctx.fillRect(0, 0, W, H)
      ctx.globalCompositeOperation = 'lighten'
      ctx.drawImage(layer, 0, 0)
    }
    ctx.restore()
  }
  if (t < CUTS.logo) return
  const l = CUTS.logo
  // The mark: its dot is the coin, and lands last.
  const s = 0.86
  const mx = 130
  const my = 282
  const m = outExpo(ramp(t, l + 0.25, 0.6))
  ctx.save()
  ctx.beginPath()
  ctx.rect(0, my, 900, 256 * s)
  ctx.clip()
  mark(ctx, mx - 20 * s, my + (1 - m) * 240, s, INK, false)
  ctx.restore()
  const v = outCubic(ramp(t, l, 0.5))
  dot(ctx, lerp(CX - 60, mx + 238.3 * s, v), lerp(430, my + 70.4 * s, v) - Math.sin(v * Math.PI) * 190, 13 * s + (1 - v) * 10, INK, 0.3 * (1 - v) + 0.15)
  rise(ctx, 'anabasis', mx - 6, 690, { t, at: l + 0.35, font: serif(230, 600), size: 230, track: -6, d: 0.5 })
  const p = outExpo(ramp(t, l + 0.75, 0.4))
  if (p > 0) {
    ctx.save()
    ctx.globalAlpha = p
    ctx.fillStyle = INK
    ctx.fillRect(mx, 772, 748 * p, 112)
    text(ctx, 'npm i -D anabasis', mx + 40, 848, { font: mono(62, 700), color: BLACK, alpha: ramp(p, 0.7, 0.3) })
    ctx.restore()
    text(ctx, 'v6.2.0  open source', mx, 962, { font: mono(46), color: DIM, alpha: ramp(t, l + 1, 0.3) })
  }
}

const SCENES = [
  ['hook', hook], ['fast', fast], ['mocks', mocks], ['pyramid', pyramid], ['all', all], ['folder', folder], ['never', never], ['check', check],
  ['run', run], ['control', control], ['race', race], ['verdict', verdict], ['lock', lock], ['held', held],
  ['bust', bust],
]

export function draw(ctx, t, plate) {
  ctx.setTransform(1, 0, 0, 1, 0, 0)
  ctx.globalAlpha = 1
  ctx.globalCompositeOperation = 'source-over'
  ctx.fillStyle = BLACK
  ctx.fillRect(0, 0, W, H)
  const [, scene] = SCENES.findLast(([name]) => t >= CUTS[name])
  scene(ctx, t, plate)
}
