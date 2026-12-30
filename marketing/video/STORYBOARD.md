# Launch film, anabasis v6.2.0

1920x1080, 60 fps, 56 s, with music. `./make.sh` builds the picture; the code is in `film/`.

> AI writes code fast. Mocked unit tests only test the mocks. Keep strict types,
> linters and pure-function tests. Use `anabasis` to verify the design and hold
> the running backend to it.

## Direction

- Marble white on black. Bronze gold for what must not happen, and for the part that anabasis takes.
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
| 0-3 s | One coin, struck into two; the second is gold | One order. Charged twice. `HTTP 201` twice | `evidence/interleave-race*` |
| 3-5.5 s | Code runs past; the coin is the full stop | AI writes code fast. | illustration |
| 5.5-8.5 s | A wall of checks falls; the gold coin stays | Mocked unit tests only test the mocks. | illustration, no count shown |
| 8.5-13.5 s | A pyramid lights course by course, and its top turns to gold | Linters + strict types. Tests for pure functions. And the rest… Leave it with us. | |
| 13.5-18 s | Twelve words land one after the other, then stand together | Black box, End to end, TLA+, API tests, Races, Retries, Webhooks, Queues, Crashes, Providers, Regressions, Any language | `README.md`, `docs/contract.md` 6.4.1 and 6.4.2 |
| 18-21 s | The files are listed | All from a single folder of TypeScript files. | `examples/python-wallet/anabasis` |
| 21-24.5 s | One rule is typed | Say what must never happen. | `flows/wallet.ts:50` |
| 24.5-28.5 s | The 21 states of that model, searched again by `film.mjs` | Every order in the model. `anabasis check` | `evidence/check-wallet.txt` |
| 28.5-32.5 s | The balance: 7, 3, -1 | Then run it against the real service. `anabasis run` | `evidence/run-wallet-buggy.txt` |
| 32.5-38 s | Two requests talk; the first one waits with what it read | Paid yet? No. Charge. Done. Charge. Again. | the order of `evidence/interleave-race.json.txt`, in words |
| 38-40 s | The two coins again | expected 1, got 2 | same |
| 40-43.5 s | The replay of the wallet, a real screen; the camera goes to line 81 | See where it broke. | `evidence/run-wallet-replay.png` |
| 43.5-45 s | Two threads, one for each request; one turns to gold | This order broke it. | order 1 2 2 2 2 1 1 1, same evidence |
| 45-49 s | Seven pairs of threads, and the coin that is left | Fixed. Seven orders, one charge. | `evidence/interleave-fixed-orders.txt` |
| 49-52 s | The characters become a bust; light turns half of it to marble | | `bust/` |
| 52-56 s | The coin lands as the dot of the logo | anabasis, `npm i -D anabasis` | |

No SQL is on screen: a first cut had it, and made anabasis look like a tool for
databases. The proxy does not hold `BEGIN` and does hold `COMMIT`
(`crates/anabasis-interleave/src/wire.rs`), so 1 2 2 2 2 1 1 1 is: SELECT; SELECT,
INSERT, UPDATE, COMMIT; INSERT, UPDATE, COMMIT.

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
- That everything anabasis does is in `.ts` files. `explore`, `pair` and `compare` use
  YAML, so they are not among the twelve words.

## Tools

The music is not in this repository. `make.sh` takes it as `FILM_SOUND`.

The bust is path-traced with bloodshot (`bust/`). The type and the
characters are plain JavaScript in `film/`: each frame is a pure function of time.
A frame of characters needs more marks than the 4,096 that bloodshot draws.
