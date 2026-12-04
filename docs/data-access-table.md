# The data-access table

What a data-access library's calls do (which rows a call reads, what it
writes, whether it opens a transaction, what is `havoc`) is data, not code:
one TOML file per library, read when the project loads. The adapter that
reads it (`crates/anabasis/src/adapter/table/`) names no library, so
supporting another ORM is writing its table. Prisma's is
[`adapter/prisma/table.toml`](../crates/anabasis/src/adapter/prisma/table.toml);
a test runs a backend written against a made-up library from
[its table](../crates/anabasis/tests/fixtures/data-access/datastore.toml)
alone and gets the same IR as the same backend in Prisma
(`adapter/tests.rs`, `a_library_is_its_table_and_needs_no_code`).

The table says what calls *do*. The schema (which records, fields, unique
keys and relations exist) is still read from `prisma/schema.prisma`, and
the database adapter still says what a raw statement and an isolation level
mean ([IR: adapters](ir.md#adapters)).

## The shape a library must have

The table describes a library that looks like this, whatever its names:

- a **client**: an instance of a class imported from a package (or a
  subclass of one, or one injected by that type);
- one **model accessor** per model on the client (`client.order`);
- **model methods** on an accessor that take **one options object**
  (`client.order.update({ where, data })`);
- a **transaction method** on the client, `method(callback, options?)`, that
  runs `callback` with a transaction client;
- optionally **raw statements**, as a tagged template or as text.

A call of another shape (a query builder, positional arguments, a
repository per entity) is not described by this format yet: the extractor
does not recognize it, and code that reaches the database through it is
`havoc` where the safety nets see it.

## Format 1

Every name in the table is the library's spelling; every value the adapter
does not find in the table means "not this library's".

### Top level

| Key | Meaning |
|---|---|
| `format` | `1`. Another number is refused. |
| `name` | The library, as messages name it (`"a Prisma method chosen at run time"`). |
| `generated_defaults` | Schema defaults `@default(<f>(...))` that draw a value nobody can know before the row exists (`uuid`, `cuid`). |

### `[client]`

| Key | Meaning |
|---|---|
| `classes` | Class names that are the client. |
| `accessor` | How a model's name becomes its accessor: `"lower_first"` (`OrderItem` is `client.orderItem`) or `"name"` (`client.OrderItem`). |
| `reserved_prefix` | Optional. A client member starting with it is the library's own: never a method of a project subclass, and `havoc` when `methods` does not list it. |
| `methods` | The client's own methods, each with an effect (below). |

| Client effect | What the call does |
|---|---|
| `transaction` | `method(callback, options?)` opens a transaction; `callback` runs with the transaction client. An array instead of a callback, a transaction inside another, or one on a transaction client is `havoc`. |
| `raw_template` | Runs the raw statement of a tagged template (`client.m\`...\``) or of a statement fragment passed as its argument. |
| `raw_text` | Runs a raw statement given as text, then its parameters. |
| `extension` | Returns the client extended with hooks: queries through it are modeled as plain queries, with an `uncovered` entry. |
| `inert` | Touches no data. |

### `[transaction]`

| Key | Meaning |
|---|---|
| `isolation` | The key of the options object that asks for a level. |
| `levels` | `[["LibraryName", "generic_level"], ...]`; the generic levels are the IR's (`read_uncommitted`, `read_committed`, `repeatable_read`, `snapshot`, `serializable`). A name not listed, or a level that is not a literal, is `unknown`; no level is the database's default. |

### `[namespace]` (optional)

The library's namespace object and the statement fragments built from it.

| Key | Meaning |
|---|---|
| `import` | The imported name that is the namespace (`Prisma`). |
| `enums` | An imported name holding the schema's enums (`$Enums`). |
| `decimal` | The namespace member that is the Decimal.js class. |
| `isolation_levels` | The namespace member whose members are the level names. |
| `empty_fragment` | The namespace member that is an empty fragment. |
| `fragment_calls` | Namespace methods that build a fragment. |
| `fragment_tags` | Template tags that build a fragment, bare or as a member. |

### `[args]`

The keys of a model call's options object.

| Key | Holds |
|---|---|
| `where` | The filter: which rows the call reads or writes. |
| `data` | The values a create or an update writes. |
| `create`, `update` | An upsert's values when no row matches, and when one does. |
| `skip_duplicates` | `true` makes a bulk create skip rows whose key is taken. |
| `select`, `omit` | The fields a read returns, or leaves out (`{ field: true }`). |
| `sum` | An aggregate's sum (`{ field: true }`), and the key of its result that holds it. |
| `plain` | The keys a read may have and still return every row its filter matches (paging keys are not among them). |

### `[filter]`, `[write]`, `[results]`

The operators inside a filter and inside `data`, and the result key of a
bulk write.

| Section | Keys |
|---|---|
| `[filter]` | `equals`, `not`, `in`, `not_in`, `lt`, `lte`, `gt`, `gte`; `and`, `or`, `negate` (lists of filters, and a negated filter); `is`, `is_not` (a filter on a related row). |
| `[write]` | `set`, `increment`, `decrement`; `connect`, `disconnect` (a relation input); `connect_by`, the field a `connect` names the row by. |
| `[results]` | `count`: the key of a bulk write's result holding how many rows it changed. |

### `[nested]`

Writes through a relation input (`items: { create: [...] }`).

| Key | Meaning |
|---|---|
| `writes` | Keys of a relation input that write the related rows: each makes the related entity `havoc`. |
| `rekeys` | Keys that may change a column the related rows' foreign keys reference (triggering `ON UPDATE CASCADE`). |
| `rekeys_from_non_fk` | Optional list (defaults to empty). Keys that, on the non-FK side of a relation, update existing related rows' foreign-key column (alongside `write.connect` and `write.disconnect`), triggering `ON UPDATE CASCADE` into children of the related model. |
| `deletes` | Optional list (defaults to empty). Keys that delete related rows, triggering `ON DELETE CASCADE` / `ON DELETE SET NULL` into tracked descendants holding a foreign key to the related model. |
| `excludes_back_relation` | Optional boolean (defaults to `false`, fail-closed). When `true`, a nested write payload entered across a relation omits that relation's own unique inverse field on the related model (`OrderLineCreateWithoutOrderInput` has no `order` field); ambiguous or unparseable `@relation` pairs still fail closed and omit nothing. |
| `payloads` | Where each write carries data for the related model, which may nest further writes: `{ key, data = [...], list, or_whole, create_only }`. Keys that accept only scalar/foreign-key fields (such as Prisma's nested `createMany` and `updateMany`) stay in `writes` (and `rekeys` when they can change referenced columns) and are left out of `payloads`. For each item under `key` (an array is several), the payload is the item itself when `data` is empty, else the value at each `data` key; `list` when that value may be a list of payloads; `or_whole` when a direct payload without the key (or an item that also carries a scalar field sharing the key's name) is inspected alongside the key's value; `create_only` (defaults to `false`, fail-closed) when the payload's nested relation inputs can only create or connect and cannot trigger `ON DELETE` / `ON UPDATE` cascades back along foreign keys. |

### `[model]`

One entry per model method: `name = { effect = "...", throws, unique_where, nested_writes }`.
A method not listed is `unmodeled`.

| Effect | IR |
|---|---|
| `read` | `read` of the first row the filter matches; `on_no_match: "throw"` with `throws = true`. |
| `read_many` | `read_many`, when a loop walks the rows. |
| `count`, `aggregate` | `aggregate`, when the filter is exact (else a number nobody knows); `aggregate` needs a `sum`. |
| `opaque_read` | A read whose result the model does not follow. |
| `create` | `create` from `data`. |
| `create_many` | One `create` per row written out in `data` (else `havoc`); `on_conflict: "skip"` with `skip_duplicates: true`. On a model no promise tracks, one row that gives a unique key with `skip_duplicates: true` is a `claim`. |
| `update` | `write` from `where` and `data`; `on_no_match: "throw"` with `throws = true`, else `noop`. |
| `upsert` | An opaque choice between the `create` of `create` and the `write` of `update`. |
| `delete` | `havoc` ("deleting rows is not modeled"). |
| `unmodeled` | `havoc`. |

`throws` is allowed only on `read` and `update`. `unique_where = true` says
the method's filter must name one row by a unique field, so the library
refuses a missing value there instead of dropping the filter (this decides
which optional unique fields stay `set_later`). `nested_writes` defaults to
`true` (fail-closed) on every write method; `nested_writes = false` marks bulk
write methods (`createMany`, `createManyAndReturn`, `updateMany`,
`updateManyAndReturn`) whose payloads accept only scalar/foreign-key fields and
cannot carry nested relation inputs (`ON UPDATE CASCADE` / `parent_rekeyed` and
own-row foreign-key movement still apply).

Every effect keeps the contract: what the extractor cannot read in a call's
arguments becomes `havoc` or an `uncovered` entry, never nothing.

## What a table may not say

A table that would let the extractor miss a call's effect is refused when
it loads, with the key at fault: a format other than `1`, an unknown key,
an empty name, two operators with one name inside `[args]`, `[filter]` or
`[write]` (the first would always win, so `not_in` named like `in` would
invert a filter), a level named twice, a `rekeys`, `rekeys_from_non_fk`,
`deletes`, or `payloads` key missing from `nested.writes` (it would never make
the related rows `havoc`), duplicate payload slots (`(key, data_key)`), `list`
or `or_whole` without `data`, `throws` on anything but `read` and `update`,
`unique_where` on anything but `read`, `update`, `upsert` and `delete`, and
`nested_writes = false` on any read method.

## Limits of format 1

- Prisma's table is the one in use: `Project::load` takes it for every
  project. Choosing another library's table for a project is for when a
  second library has corpus cases.
- Some semantics stay in the interpreter, shared by every table: a
  `Decimal` field holds a Decimal.js object, a missing value in a create's
  data takes the schema's default (`now()` for a time field, `@updatedAt`
  stamping it on every write), a field set to `undefined` is omitted, an
  update whose data sets nothing takes no lock, and raw statements number
  their parameters `$1`, `$2`, ... A library that differs on one of these
  needs code, not only a table.

## Changing a table

A table is part of what anabasis extracts: a change to Prisma's changes the
IR of every Prisma project, and the corpus test
(`tests/corpus.rs`) compares it with the hand-written IR of every case. A
new library's table enters like any new pattern, with corpus cases on the
real library.
