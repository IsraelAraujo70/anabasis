# Launch film, anabasis v6.2.0

Draft 1. 1920x1080, 60 fps, 40 to 50 s, with sound.

> AI writes code fast. Mocked unit tests only test the mocks. Keep strict types,
> linters and pure-function tests. Use `anabasis` to verify the design and hold
> the running backend to it.

## Direction

- One ink on black: marble white, plus one accent. Red only when a rule breaks.
- A large classical serif for the words, a monospace for everything the tool says.
- One object goes through every cut: a coin. It is the debit, then the dot of the
  logo, then the light on the bust.
- Every picture is made of characters, so the bust at the end is where the film
  was going from the first frame.
- 120 BPM. Cuts, impacts and sound share one beat grid. Hard cuts, motion blur,
  and at least two seconds of rest on each thing that has to be read.
- At most two flashes in any second.

## Beats

| Time | Picture | Words | Source |
| --- | --- | --- | --- |
| 0-3 s | A wall of green checks fills the screen, one per beat, then all | AI wrote the code. And the tests. All green. | illustration, no count shown |
| 3-7 s | Two coins leave one click. The balance drops 7, 3, -1 and the word bends under the hit | One double click. Charged twice. | `evidence/run-wallet-buggy.txt` |
| 7-10 s | The checks fall like dust | Mocks only test the mocks. | |
| 10-18 s | `flows/wallet.ts`, a few lines at a time, the active line lit | Say what it does. Say what must never happen. | `examples/python-wallet/anabasis/flows/wallet.ts` |
| 18-25 s | Every order of events grows as a tree of states; the mutant's branch turns red | `anabasis check` tries every order. | `evidence/check-wallet.txt` |
| 25-37 s | Two lanes of queries through one gate, in the order 1 2 2 2 2 1 1 1, then the verdict | Then it holds the real service to it. Any language. Postgres and MySQL. | `evidence/interleave-race*` |
| 37-41 s | The same race with `FOR UPDATE`: one 201, one 409 | Fixed. Held in 7 different orders. | `evidence/interleave-fixed.json.txt` |
| 41-48 s | The characters gather into a turning marble bust, then the logo | Keep your types. Keep your pure tests. Drop the mocks. `npm i -D anabasis` | |

## What the film may not say

- A number that is not in `evidence/`. The 200 tests of the first brief are gone.
- That `double-click.ts` leaves a negative balance. It goes 10, 6, 2. The -1 is
  from `wallet.ts`, which starts at 7.
- That `check` found a bug in the design of `wallet.ts`. The design holds; what
  breaks is the mutant, on purpose. The design that breaks is
  `WalletLedgerNoGuard` (`evidence/check-no-guard.txt`).
- That `interleave` controls races outside Postgres and MySQL, or that the
  Python wallet was run with it. That race happens by chance. The controlled one
  is `examples/pg-race`.
- "Proven" for more than the orders that ran: 8 schedules, 7 different orders.
  Prefer "held in 7 different orders".
- That `double-click.ts` or `wallet.ts` use `covers(...)`. Neither does.

Still to check: which SQL commands the eight positions of the order stand for.
The report counts four per request before the answer, and `server.mjs` sends five.

## Tool

First choice: [bloodshot](https://github.com/anomalyco/bloodshot), on a Mac with
Metal. It gives a path-traced bust, a shutter, and picture and sound on one clock.
Known limits: 4,096 quads, strokes and triangles in a frame, so the bust of
characters has to be a stamp or a texture and not one quad per character; and
version 0.1.0 promises no compatibility, so pin the commit (`653a15f` was read).

If a first still of the bust and one second of type do not look right within the
first session: plain Canvas 2D, a pure function of time, the same storyboard.

## Bust

It has to be original or in the public domain, with no watermark. Candidates in
The Met Open Access collection, marked `isPublicDomain`:
[257882](https://www.metmuseum.org/art/collection/search/257882) (Demosthenes),
[254640](https://www.metmuseum.org/art/collection/search/254640) (Greek, bearded man),
[250678](https://www.metmuseum.org/art/collection/search/250678) (Herakles).
A CC0 3D scan is better, since the bust turns. Wikimedia Commons and SMK Open did
not answer when this was written.
