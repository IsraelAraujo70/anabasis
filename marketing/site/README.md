# The site of anabasis

The landing page at `/` and the documentation at `/docs/`, in one static site: [Astro](https://astro.build) and
[Starlight](https://starlight.astro.build). Node 22.23.4 or later.

```sh
npm ci
npm run dev        # http://localhost:4321
npm run build      # dist/, plain files
npm run preview    # serves dist/
```

## Deploy

`dist/` works on any static host. The root of the project is `marketing/site`, the build command `npm run build` and the
output `dist`. The host needs the whole repository, because the pages import code from `examples/` (on Vercel, keep
"Include files outside the root directory" on). Set `SITE_URL=https://...` in the build: without it there is no canonical
link, no sitemap, and the picture of a shared link has no full address.

The pages say `6.2.0`. Deploy them once that version is on npm and has its tag.

To package `dist/` as a static container image (Astro build + Caddy on port `8080`), build from the repository root:

```sh
docker build -f marketing/site/Dockerfile --build-arg SITE_URL=https://example.com -t anabasis-site .
```

## What is where

| Path | What it is |
| --- | --- |
| `src/pages/index.astro`, `src/components/landing/` | The landing page |
| `src/content/docs/docs/` | The documentation. The contract in `docs/contract.md` is the source of truth |
| `src/data/` | What the commands printed. The race on the landing page is eight recorded runs of `examples/pg-race` |
| `src/scripts/bust.ts` | Draws the bust in letters, with a light that follows the pointer |
| `public/film/` | The launch film and its poster, made in `marketing/video` |
| `sculpture/` | Makes the picture that `bust.ts` lights, in Blender |
| `public/replay/` | A `replay.html` that `anabasis explore` wrote for `examples/python-wallet` |

The bust is Heracles, of the Farnese type: scan KAS701 of Statens Museum for Kunst, in the
[public domain](https://commons.wikimedia.org/wiki/File:Ubekendt,_Herakles_fra_statue_af_Herakles_Farnese_typen,_,_KAS701,_Statens_Museum_for_Kunst,_3D_model.stl).
