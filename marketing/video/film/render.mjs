// node film/render.mjs --stills 1.2,4,7        a contact sheet in out/sheet.png
// node film/render.mjs                         the whole film in out/picture.mp4
// node film/render.mjs --only 0-19             some of its 24 parts of two seconds
// Flags: --work DIR (fonts/ and plate/, default $FILM_WORK), --jobs N
import { spawn, spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'
import { createCanvas, loadImage } from '@napi-rs/canvas'
import { CUTS, draw, DURATION, FPS, plateFrame, samples } from './film.mjs'
import { H, loadFonts, W } from './kit.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const out = join(here, '..', 'out')
const { values: v } = parseArgs({
  options: {
    stills: { type: 'string' }, work: { type: 'string', default: process.env.FILM_WORK ?? '' },
    jobs: { type: 'string', default: '6' }, from: { type: 'string' }, to: { type: 'string' }, part: { type: 'string' },
    only: { type: 'string' },
  },
})
if (!v.work) throw new Error('set FILM_WORK to the folder with fonts/ and plate/')
mkdirSync(out, { recursive: true })
loadFonts(join(v.work, 'fonts'))

const canvas = createCanvas(W, H)
const ctx = canvas.getContext('2d', { willReadFrequently: true })
let last = [-1, null]

async function plate(t) {
  if (t < CUTS.bust) return null
  const n = plateFrame(t)
  const file = join(v.work, 'plate', 'frames', `${String(n + 1).padStart(4, '0')}.png`)
  if (!existsSync(file)) return null
  if (last[0] !== n) last = [n, await loadImage(file)]
  return last[1]
}

/** One frame as RGBA. Fast moments are the mean of several instants of an open shutter. */
async function frame(t) {
  const n = samples(t)
  if (n === 1) {
    draw(ctx, t, await plate(t))
    return Buffer.from(ctx.getImageData(0, 0, W, H).data.buffer)
  }
  const sum = new Uint16Array(W * H * 4)
  for (let i = 0; i < n; i++) {
    const at = t + (i / n) * (0.6 / FPS)
    draw(ctx, at, await plate(at))
    const d = ctx.getImageData(0, 0, W, H).data
    for (let k = 0; k < d.length; k++) sum[k] += d[k]
  }
  const mean = Buffer.allocUnsafe(sum.length)
  for (let k = 0; k < sum.length; k++) mean[k] = sum[k] / n
  return mean
}

if (v.stills) {
  const times = v.stills.split(',').map(Number)
  const cols = Math.min(3, times.length)
  const w = 960
  const h = 540
  const sheet = createCanvas(w * cols, h * Math.ceil(times.length / cols))
  const s = sheet.getContext('2d')
  for (const [i, t] of times.entries()) {
    const img = ctx.createImageData(W, H)
    img.data.set(await frame(t))
    ctx.setTransform(1, 0, 0, 1, 0, 0)
    ctx.putImageData(img, 0, 0)
    s.drawImage(canvas, (i % cols) * w, Math.floor(i / cols) * h, w - 4, h - 4)
  }
  writeFileSync(join(out, 'sheet.png'), sheet.toBuffer('image/png'))
  console.log(join(out, 'sheet.png'))
} else if (v.part) {
  const enc = spawn('ffmpeg', ['-v', 'error', '-y', '-f', 'rawvideo', '-pix_fmt', 'rgba', '-s', `${W}x${H}`, '-r', String(FPS), '-i', '-',
    '-vf', 'scale=out_color_matrix=bt709:out_range=tv,format=yuv420p', '-c:v', 'libx264', '-preset', 'fast', '-crf', '13', '-g', '60',
    '-colorspace', 'bt709', '-color_primaries', 'bt709', '-color_trc', 'bt709', v.part], { stdio: ['pipe', 'inherit', 'inherit'] })
  const done = new Promise((ok, no) => enc.on('close', (c) => (c ? no(new Error(`ffmpeg ${c}`)) : ok())))
  for (let f = Number(v.from); f < Number(v.to); f++) {
    if (!enc.stdin.write(await frame(f / FPS))) await new Promise((r) => enc.stdin.once('drain', r))
  }
  enc.stdin.end()
  await done
} else {
  const total = DURATION * FPS
  const size = 120
  const parts = Array.from({ length: Math.ceil(total / size) }, (_, i) => i)
  const name = (i) => join(out, `part-${String(i).padStart(3, '0')}.mp4`)
  const [first, end] = v.only ? v.only.split('-').map(Number) : [0, parts.length - 1]
  const queue = parts.slice(first, end + 1)
  const worker = async () => {
    for (let i = queue.shift(); i !== undefined; i = queue.shift()) {
      const args = [fileURLToPath(import.meta.url), '--work', v.work, '--part', name(i), '--from', i * size, '--to', Math.min(total, (i + 1) * size)]
      await new Promise((ok, no) => spawn(process.execPath, args.map(String), { stdio: 'inherit' }).on('close', (c) => (c ? no(new Error(`part ${i}`)) : ok())))
    }
  }
  await Promise.all(Array.from({ length: Number(v.jobs) }, worker))
  if (parts.some((i) => !existsSync(name(i)))) process.exit(0)
  writeFileSync(join(out, 'parts.txt'), parts.map((i) => `file '${name(i)}'`).join('\n'))
  const r = spawnSync('ffmpeg', ['-v', 'error', '-y', '-f', 'concat', '-safe', '0', '-i', join(out, 'parts.txt'), '-c', 'copy', join(out, 'picture.mp4')], { stdio: 'inherit' })
  if (r.status) process.exit(1)
  console.log(join(out, 'picture.mp4'))
}
