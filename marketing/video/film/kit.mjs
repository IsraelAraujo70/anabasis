// Drawing kit: easing, type and pictures made of characters. Every function is
// pure in time, so any frame can be drawn alone and in any order.
import { createCanvas, GlobalFonts } from '@napi-rs/canvas'

export const W = 1920
export const H = 1080
export const INK = '#f3efe6'
export const DIM = '#8d8980'
export const GOLD = '#f0b03f'
export const BLACK = '#08080a'

export function loadFonts(dir) {
  GlobalFonts.registerFromPath(`${dir}/Cormorant.ttf`, 'Serif')
  GlobalFonts.registerFromPath(`${dir}/JetBrainsMono.ttf`, 'Mono')
}

export const clamp = (x, a = 0, b = 1) => Math.min(b, Math.max(a, x))
export const lerp = (a, b, u) => a + (b - a) * u
/** Progress of `t` through [a, a + d]. */
export const ramp = (t, a, d) => clamp((t - a) / d)
export const outExpo = (u) => (u >= 1 ? 1 : 1 - 2 ** (-10 * u))
export const outCubic = (u) => 1 - (1 - u) ** 3
export const inCubic = (u) => u ** 3
export const inOut = (u) => (u < 0.5 ? 4 * u ** 3 : 1 - (-2 * u + 2) ** 3 / 2)
export const outBack = (u) => 1 + 2.2 * (u - 1) ** 3 + 1.2 * (u - 1) ** 2
export const hash = (n) => {
  const x = Math.sin(n * 127.1 + 311.7) * 43758.5453
  return x - Math.floor(x)
}
/** A hit at `at` that dies out: used for shake and flashes. */
export const decay = (t, at, d) => (t < at ? 0 : Math.exp((-4 * (t - at)) / d))

export const serif = (size, weight = 600) => `${weight} ${size}px Serif`
export const mono = (size, weight = 500) => `${weight} ${size}px Mono`

export function text(ctx, s, x, y, { font, color = INK, align = 'left', alpha = 1, track = 0 } = {}) {
  if (alpha <= 0) return
  ctx.save()
  ctx.globalAlpha *= alpha
  ctx.font = font
  ctx.fillStyle = color
  ctx.textAlign = align
  ctx.textBaseline = 'alphabetic'
  ctx.letterSpacing = `${track}px`
  ctx.fillText(s, x, y)
  ctx.restore()
}

export function width(ctx, s, font, track = 0) {
  ctx.save()
  ctx.font = font
  ctx.letterSpacing = `${track}px`
  const w = ctx.measureText(s).width
  ctx.restore()
  return w
}

/** A line that rises out of its own baseline, word by word. */
export function rise(ctx, s, x, y, { t, at, font, size, color = INK, align = 'left', gap = 0.07, d = 0.5, track = 0 }) {
  if (t < at) return
  const words = s.split(' ')
  const space = width(ctx, ' ', font, track)
  const ws = words.map((w) => width(ctx, w, font, track))
  const total = ws.reduce((a, b) => a + b, 0) + space * (words.length - 1)
  let cx = align === 'center' ? x - total / 2 : align === 'right' ? x - total : x
  ctx.save()
  ctx.beginPath()
  ctx.rect(0, y - size * 0.95, W, size * 1.28)
  ctx.clip()
  words.forEach((w, i) => {
    const u = outExpo(ramp(t, at + i * gap, d))
    text(ctx, w, cx, y + (1 - u) * size * 1.25, { font, color, track })
    cx += ws[i] + space
  })
  ctx.restore()
}

export function dot(ctx, x, y, r, color = INK, glow = 0) {
  if (r <= 0) return
  ctx.save()
  if (glow > 0) {
    const g = ctx.createRadialGradient(x, y, r * 0.4, x, y, r * 5)
    g.addColorStop(0, color)
    g.addColorStop(1, 'rgba(0,0,0,0)')
    ctx.globalAlpha = glow
    ctx.fillStyle = g
    ctx.fillRect(x - r * 5, y - r * 5, r * 10, r * 10)
    ctx.globalAlpha = 1
  }
  ctx.fillStyle = color
  ctx.beginPath()
  ctx.arc(x, y, r, 0, Math.PI * 2)
  ctx.fill()
  ctx.restore()
}

// ---- Pictures made of characters ----

const RAMP = " .'`,:;~-+=*caoxe%#&8B@"
const atlases = new Map()

function atlas(cw, ch, color) {
  const key = `${cw}/${ch}/${color}`
  let a = atlases.get(key)
  if (!a) {
    a = createCanvas(cw * RAMP.length, ch)
    const c = a.getContext('2d')
    c.font = `700 ${ch * 0.98}px Mono`
    c.fillStyle = color
    c.textAlign = 'center'
    c.textBaseline = 'middle'
    for (let i = 0; i < RAMP.length; i++) c.fillText(RAMP[i], (i + 0.5) * cw, ch * 0.52)
    atlases.set(key, a)
  }
  return a
}

/**
 * Draws a field of characters. `light(x, y, i, j)` gives the light of a cell, from
 * 0 to 1; `move(i, j, l)` may push a cell away as [dx, dy, alpha].
 */
export function ascii(ctx, { x, y, w, h, cw = 10, ch = 17, color = INK, light, move, floor = 0.5, back = 0 }) {
  const a = atlas(cw, ch, color)
  const last = RAMP.length - 1
  ctx.save()
  const base = ctx.globalAlpha
  for (let j = 0; j * ch < h; j++) {
    for (let i = 0; i * cw < w; i++) {
      const px = x + i * cw
      const py = y + j * ch
      const l = light(px + cw / 2, py + ch / 2, i, j)
      if (l <= 0.02) continue
      const g = Math.max(1, Math.round(clamp(l) * last))
      let dx = 0
      let dy = 0
      let al = 1
      if (move) [dx, dy, al] = move(i, j, l)
      if (al <= 0) continue
      if (back) {
        ctx.globalAlpha = base * back * clamp(l) ** 1.5
        ctx.fillStyle = color
        ctx.fillRect(px + dx, py + dy, cw, ch)
      }
      ctx.globalAlpha = base * al * (floor + (1 - floor) * clamp(l))
      ctx.drawImage(a, g * cw, 0, cw, ch, px + dx, py + dy, cw, ch)
    }
  }
  ctx.restore()
}

/** Is the point inside the mark of anabasis, in the 256 x 256 box of assets/icon.svg? */
const POLY = [
  [[20, 236], [147, 20], [185.5, 85.4], [169.8, 96.8], [147, 58], [63.3, 200.4], [227.5, 80.7], [239, 96.5], [47.5, 236]],
  [[217.3, 139.5], [274, 236], [246.5, 236], [163.5, 177], [180.1, 164.9], [231.2, 201.2], [201.6, 150.9]],
]
function inMark(x, y) {
  if (Math.hypot(x - 258.3, y - 70.4) < 13) return true
  return POLY.some((p) => {
    let c = false
    for (let i = 0, j = p.length - 1; i < p.length; j = i++) {
      if (p[i][1] > y !== p[j][1] > y && x < ((p[j][0] - p[i][0]) * (y - p[i][1])) / (p[j][1] - p[i][1]) + p[i][0]) c = !c
    }
    return c
  })
}

/** The mark itself, drawn from the same outline. */
export function mark(ctx, x, y, s, color = INK, withDot = true) {
  ctx.save()
  ctx.translate(x, y)
  ctx.scale(s, s)
  ctx.fillStyle = color
  for (const p of POLY) {
    ctx.beginPath()
    p.forEach(([a, b], i) => (i ? ctx.lineTo(a, b) : ctx.moveTo(a, b)))
    ctx.closePath()
    ctx.fill()
  }
  if (withDot) {
    ctx.beginPath()
    ctx.arc(258.3, 70.4, 13, 0, Math.PI * 2)
    ctx.fill()
  }
  ctx.restore()
}

/** A struck coin that turns about its upright axis, in characters. */
export function coin(ctx, cx, cy, r, { turn = 0, color = INK, cw = 9, ch = 15, alpha = 1, move } = {}) {
  const c = Math.cos(turn)
  const s = Math.sin(turn)
  const half = Math.max(Math.abs(c), 0.02)
  const thick = r * 0.13
  const edge = Math.abs(s) * thick
  // The light goes over the face as it turns.
  const sweep = Math.sin(turn * 2 + 0.6)
  const x0 = Math.floor((cx - r - thick) / cw) * cw
  const y0 = Math.floor((cy - r) / ch) * ch
  ctx.save()
  ctx.globalAlpha *= alpha
  ascii(ctx, {
    x: x0, y: y0, w: 2 * (r + thick) + cw, h: 2 * r + ch, cw, ch, color, move, back: 0.42, floor: 0.7,
    light(px, py) {
      const dx = px - cx
      const dy = py - cy
      const u = dx / half
      const d = Math.hypot(u, dy)
      if (d <= r) {
        const n = d / r
        const band = Math.exp(-(((dx - dy * 0.5) / r - sweep) ** 2) * 5)
        if (n > 0.9) return 0.72 + 0.28 * band
        if (n > 0.82) return 0.16
        const face = c >= 0 ? u : -u
        const k = 236 / (r * 1.28)
        const on = inMark(147 + face * k, 135 + dy * k)
        return on ? 0.9 + 0.1 * band : 0.27 + 0.1 * (1 - n) + 0.2 * band
      }
      const reach = Math.sqrt(Math.max(0, r * r - dy * dy)) * half
      if (Math.abs(dy) <= r && Math.abs(dx) <= reach + edge) return 0.5 + 0.2 * Math.sin(dy * 0.5)
      return 0
    },
  })
  ctx.restore()
}
