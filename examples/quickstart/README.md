# Quickstart sample

A small invoicing backend (NestJS + Prisma + Postgres) for the
[README quickstart](../../README.md#quickstart). An invoice goes from DRAFT
to ISSUED, then to PAID or VOID, through four endpoints in
`src/invoices/`. One bug is planted: `pay` refuses only a draft, so a
voided invoice can still be marked paid, which breaks `terminal-is-final`
once PAID and VOID are declared terminal.

It is written from scratch for the quickstart and is not part of the
[corpus](../../corpus/README.md): it has no fixed twin, no expected IR and
no Postgres scenario. CI follows the quickstart on it and checks that it
typechecks (`npm ci && npx prisma generate && npx tsc --noEmit`).

The quickstart edits this directory (`anabasis init`, `anabasis.toml`, the
fix). To start again:

```sh
git checkout examples/quickstart && git clean -fd examples/quickstart
```
