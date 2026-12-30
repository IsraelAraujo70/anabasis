// The words of a flow file and of a file of tests (experimental), for the editor. Nothing here runs:
// `anabasis check flows/pay.ts` and `anabasis run flows/pay.ts` read the file, without Node.

type Start = number | boolean | string | readonly string[]
type Field<V> = V extends readonly (infer S)[] ? S : V extends number ? number : V extends boolean ? boolean : string
type Row<F> = { -readonly [K in keyof F]: Field<F[K]> }
type Many<R> = {
  some(is: (row: R) => boolean): boolean
  every(is: (row: R) => boolean): boolean
  filter(is: (row: R) => boolean): { readonly length: number }
  readonly length: number
  [Symbol.iterator](): Iterator<R>
}
/** One row of a `many`: `(tx: Each<typeof txs>) => ...` */
export type Each<M> = M extends Many<infer R> ? R : never

/** One thing of the system. A list of words is a status, and starts as the first one. */
export function one<const F extends Record<string, Start>>(name: string, fields: F): Row<F>
/** Several of the same thing: how many, or their ids. */
export function many<const F extends Record<string, Start>>(name: string, ids: number | readonly string[], fields: F): Many<Row<F>>

type FlowOptions = {
  /** How many runs may be in the middle at once, for a flow that waits (default 2: the double click). */
  atOnce?: number
  /** How many times it may happen in all (default: any number). */
  times?: number
}
/** What the system does from what starts it to its end. Others get in only where it waits: at an `await`. */
export function flow(name: string, body: () => Promise<unknown>): () => Promise<void>
export function flow(name: string, options: FlowOptions, body: () => Promise<unknown>): () => Promise<void>
export function flow<R>(name: string, each: Many<R>, body: (row: R) => Promise<unknown>): (id: string) => Promise<void>
export function flow<R>(name: string, each: Many<R>, options: FlowOptions, body: (row: R) => Promise<unknown>): (id: string) => Promise<void>

type Topic = { send(): void }
type TopicOf<R> = { send(row: R): void; readonly about?: R }
type ConsumerOptions<R> = {
  /** How many times more a message is tried, before the DLQ. */
  retries: number
  /** How many messages may be in the middle at once (default 2). */
  atOnce?: number
  /** Runs when the last try throws, before the message goes to the DLQ. */
  onDeadLetter?: [R] extends [never] ? () => void : (row: R) => void
}
/** A topic of a queue. With `each`, every message is about one row. */
export function topic(name: string): Topic
export function topic<R>(name: string, each: Many<R>): TopicOf<R>
/**
 * Reads a topic. A `throw` sends the message to its next try, and after the last one to the DLQ.
 * Messages of one try go one at a time, except while a provider is asked.
 */
export function consumer(topic: Topic, options: ConsumerOptions<never>, body: () => Promise<unknown>): void
export function consumer<R>(topic: TopicOf<R>, options: ConsumerOptions<R>, body: (row: R) => Promise<unknown>): void
/** `throw defer('...')`: the message comes back later, from the start, and no try is spent. */
export function defer(why: string): Error
/** Whether this is the last try: a `throw` now goes to the DLQ. */
export function lastTry(): boolean

type RequestOptions = { as?: string; headers?: Record<string, unknown> }
type Given = { readonly [field: string]: Found; readonly [index: number]: Found }
/** In a `test`: something that the service gave. Its fields are known only when the test runs. */
export type Found = Given & {
  [Symbol.iterator](): Iterator<Found>
  /** A piece of a text, by a pattern with one group: `mail.link.match(/token=(.+)$/)[1]`. */
  match(pattern: RegExp): { readonly 1: Found }
}
/** In a `test`: what goes in a request, or is compared with an answer. */
export type Value = string | number | boolean | null | Found | readonly Value[] | { readonly [field: string]: Value }
type Fields = { readonly [field: string]: Value }
/** In a `test`: what the service answered. `size` is how many bytes the body has. */
export type Answer = { readonly status: number; readonly body: Found; readonly headers: Given; readonly size: Size }
type Size = { readonly size: unique symbol }
/** In a `test`: the answers of a `together`. `find` takes the one with this status. */
export type Answers = { find(is: (answer: Answer) => boolean): Answer }
type Form = { readonly form: unique symbol }
type FilePart = { readonly file: unique symbol }
type Body = Record<string, unknown> | readonly Value[] | string | Found | Form
/** The request that starts a flow, in its first line, or a call of a `test`. A flow may say who asks in `options`. */
export function POST(path: string, body?: Body, options?: RequestOptions): Promise<Answer>
export function PUT(path: string, body?: Body, options?: RequestOptions): Promise<Answer>
export function PATCH(path: string, body?: Body, options?: RequestOptions): Promise<Answer>
export function DELETE(path: string, body?: Body, options?: RequestOptions): Promise<Answer>
/** Only in a `test`. */
export function OPTIONS(path: string): Promise<Answer>
type Source = { readonly source: unique symbol }
type Person = {
  GET(path: string): Source & Promise<Answer>
  POST(path: string, body?: Body): Promise<Answer>
  PUT(path: string, body?: Body): Promise<Answer>
  PATCH(path: string, body?: Body): Promise<Answer>
  DELETE(path: string, body?: Body): Promise<Answer>
  OPTIONS(path: string): Promise<Answer>
}
type Calling = {
  headers?: Record<string, unknown>
  /** Only in a `test`: another service of `service(...)`, or a `provider(...)`. */
  to?: string
  /** Only in a `test`: a user and a password, instead of a persona. */
  basic?: readonly [user: string | Found, password: string | Found]
}
/** Who asks, a persona of `anabasis.yaml`: `const admin = as('admin')`, and then `admin.POST('/orders', { item })`. */
export function as(persona: string, options?: Calling): Person
/** The same without a persona: `as({ to: 'bank' }).GET('/calls')`. */
export function as(options: Calling): Person
/** The API says no (4xx) and nothing changes: `return refused()`. */
export function refused(): void

/** Something that a provider tells us. It starts a flow, or a flow waits for it. */
export function webhook(name: string): Promise<void>
/** Time passes. It starts a flow, or a flow waits for it. */
export function clock(what: string): Promise<void>
/** A person changes the data by hand. It starts a flow, or a flow waits for it. */
export function someone(what: string): Promise<void>
/** The write is saved. Others may get in before the next line. */
export function commit(): Promise<void>
/**
 * Waits until it is true. In a `scenario`, `within` (`'90s'`, `'5m'`) is how long a test waits, and time may
 * pass meanwhile: a flow of `clock` may begin during any `until`, and what comes after has to be right with it.
 */
export function until(is: () => boolean, options?: { within: `${number}s` | `${number}m` }): Promise<void>
/**
 * In a `test`: asks again until it is so, for 30 seconds or `within`, and gives what it saw at last. Alone it
 * prepares, and `await expect(until(() => ...)).toBe(...)` is what the test proves.
 */
export function until(ask: () => Promise<Answer>, options?: { within: `${number}s` | `${number}m` }): UntilAnswer
export function until(ask: () => Promise<Found>, options?: { within: `${number}s` | `${number}m` }): UntilFound

type Provider<A> = {
  (): Promise<A>
  /** In a `scenario`: some run is waiting for this provider. */
  called(): Promise<void>
  /** In a `scenario`: waits for the call, and answers this. */
  answers(answer: A): Promise<void>
}
/** Asks a provider, who answers one of these: `const answer = await provider('paid', 'refused')`. */
export function provider<const A extends string>(...answers: [A, ...A[]]): Promise<A>
/** A provider that also does something on its side, such as moving money. */
export function provider<A>(name: string, does: () => A): Provider<A>
/** In a file of tests: a program of yours that stands for a provider. `standsFor` is the variable of the service with its address. */
export function provider(name: string, program: Trigger, options?: { standsFor?: string; env?: Record<string, string> }): void
/** One of these, any of them. */
export function oneOf<const A extends string>(...values: [A, ...A[]]): A
/** Something that may go wrong: it happens or not. In a `scenario` it does not. */
export function maybe(what: string): boolean
/** The process dies while a flow waits, at most this many times in all. */
export function crashes(times: number, options?: { duringProvider?: boolean }): void

/** How far `check` searches this file: the default is 10,000,000 states and 4096 MB. More states take more memory. */
export function limits(limits: { states?: number; memoryMb?: number }): void

/** Some run waits inside this function now. */
export function running(fn: (...args: never[]) => unknown): boolean
/** No run is in the middle, and no message waits. */
export function quiet(): boolean

/** What must never be true, in any order of events. */
export function never(what: string, is: () => boolean): void

type Swap = { readonly swap: unique symbol }
/** With the mutant, `real` (a function or a constant of the file) is `other`. */
export function swap<T>(real: T, other: NoInfer<T>): Swap
/**
 * A defect put there on purpose, which each sentence of `breaks` must catch. The flow stays as it is:
 * `mutant('pays twice', 'charged twice', swap(isFree, () => true))`.
 */
export function mutant(what: string, ...change: [breaks: string, ...more: string[], swap: Swap] | [breaks: string, swap: Swap, ...swaps: Swap[]]): void
/** The same as a value to use inside a flow: false in the design, true in the check of this defect. */
export function mutant(what: string, ...breaks: [string, ...string[]]): boolean

/** Mutants that break something only together. */
export function combined(what: string, mutants: readonly [boolean, boolean, ...boolean[]], ...breaks: [string, ...string[]]): void
/** A bug that is known and still open: false in the design, true in its own check, which has to break `breaks`. */
export function finding(what: string, ...breaks: [string, ...string[]]): boolean

/** One fixed path, which the design has to be able to follow. End it with what has to be true: `expect` or `until`. */
export function scenario(name: string, body: () => Promise<void>): void
/** A bug that was found, kept so that it does not come back. */
export function regression(name: string, body: () => Promise<void>): void
/** Flows that begin at the same time, in any order. */
export function together(...calls: Promise<void>[]): Promise<void>
/** In a `test`: requests at the same moment. */
export function together(...calls: Promise<Answer>[]): Promise<Answers>
type Matchers<After> = {
  /** Exactly this text, number, boolean or `null`. */
  toBe(value: string | number | boolean | null | Found): After
  toBeOneOf(values: readonly (string | number | boolean | null | Found)[]): After
  /** Exactly this list or object, whole. */
  toEqual(value: readonly Value[] | Fields): After
  /** A text with this piece, or a list with an item equal to this. Of an object, look at a field, or use `JSON.stringify`. */
  toContain(item: string | number | boolean | Found, options?: { times: number }): After
  toHaveLength(length: number): After
  toBeGreaterThan(value: number): After
  toBeGreaterThanOrEqual(value: number): After
  toBeLessThan(value: number): After
  toBeLessThanOrEqual(value: number): After
  /** Of the whole body, for one that is not JSON: `expect(answer.body).toStartWith('%PDF')`. */
  toStartWith(text: string): After
  /** The field is there, even if it is `null`. */
  toBeDefined(): After
  toBeUndefined(): After
  readonly not: { toContain(item: string | number | boolean | Found): After }
}
type AnswerMatchers<After> = {
  /** The status, and fields that the body has among others: `toAnswer(409, { code: 'IN_USE' })`. It gives the answer back. */
  toAnswer(status: number, having?: Fields): After
}
type AnswersMatchers = {
  /** One of each, in any order: `toAnswer([201, 409])`. */
  toAnswer(statuses: readonly number[]): void
}
type UntilAnswer = AnswerMatchers<Promise<Answer>> & { readonly until: 'answer' }
type UntilFound = Matchers<Promise<Found>> & { readonly until: 'found' }
type Json = string & { readonly json: unique symbol }
type JsonMatchers = {
  toContain(text: string | Found, options?: { times: number }): void
  readonly not: { toContain(text: string | Found): void }
}
declare global {
  interface JSON {
    /** In a `test`, all that an answer gave as one text, only to look for a piece: `expect(JSON.stringify(answer.body)).toContain('...')`. */
    stringify(value: Found): Json
  }
}
/** What a `test` proves. When it is not so, the test fails. */
export function expect(json: Json): JsonMatchers
export function expect(waiting: UntilAnswer): AnswerMatchers<Promise<Answer>>
export function expect(waiting: UntilFound): Matchers<Promise<Found>>
export function expect(answers: Answers): AnswersMatchers
export function expect(answer: Answer): AnswerMatchers<Answer>
export function expect(value: Found): Matchers<void>
export function expect(size: Size): { toBeGreaterThanOrEqual(bytes: number): void }
/**
 * In a `scenario`: at this line the value is this, in every order of events that gets here.
 * To wait for it, `await until(() => ...)`.
 */
export function expect<const T>(value: T): { toBe(other: NoInfer<T>): void; toBeOneOf(others: readonly NoInfer<T>[]): void }

/**
 * The paths of the repository that this flow or this file of tests covers, for the CI to know
 * which files make it worth running. Read, never run: it takes texts, or a constant of the file
 * that is a text or a list of texts (`covers(...PATHS)`). Call it as many times as you want, also
 * in a file that this one imports.
 *
 * Each path is relative to the root of the repository, with no `/` before, no `..`, and not empty.
 * `anabasis validate --covers <FILE|DIR>` says them, without repeats and in order. A constant that
 * only `covers` reads is not part of the flow, and cannot be used by it.
 */
export function covers(...paths: string[]): void

// Where it is in the service, for `anabasis run`. `check` only looks at the names.
/** The service that answers, and the others that have to be up. */
export function service(...names: [string, ...string[]]): void
/** A YAML file with the `requires` of a spec: the rows that exist before the test. */
export function setup(file: string): void
/** In a file of tests: rows, or a key of Redis, that exist before each one. */
export function setup(what: Promise<Found> | Promise<void>): void
/** What stands for a provider in a test: `providers/<name>.ts`, or a program of your own with a mode for each answer. */
export function answers<A extends string>(provider: Provider<A>, name: string, modes?: Record<A, string>): void
/** A route that answers JSON. `{id}` is the id of the row, and a 404 there says that the row does not exist. */
export function GET(path: string, options?: RequestOptions): Source & Promise<Answer>
/** A table, and the condition of its row, where `{id}` is a parameter: `table('orders', 'id = {id}')`. */
export function table(name: string, where: string): Source
/**
 * What a file of `providers/` counted: `calls`, an answer, a route, or a sum of them.
 * `readFrom(money, fake('bank'), { charged: 'paid', asked: 'POST /charges' })`
 */
export function fake(name: string): Source
/**
 * Where `run` reads it. `fields` says where a field is when it does not have the same name there: a pattern for all,
 * `'data.{field}'`, or a place for some. In a table a place may be any SQL, `{ paid: 'paid_at IS NOT NULL' }`, and only
 * the fields that have one are read.
 */
export function readFrom(thing: unknown, source: Source, fields?: string | Record<string, string>): void

type Trigger = { readonly trigger: unique symbol }
/** One statement in the Postgres or MySQL of the service, where `{id}` is a parameter: `sql('UPDATE sales SET lost = true WHERE id = {id}')`. */
export function sql(statement: string): Trigger & Promise<Found>
/** In a `test`: a `SELECT` gives its rows. One that writes is preparation, and may say how many rows it has to change. */
export function sql(statement: string, options: { rows: number }): Promise<void>
/** A program and its arguments, without a shell: `command('node', 'scripts/release.mjs', '{id}')`. */
export function command(program: string, ...args: string[]): Trigger
/**
 * How `run` makes a flow begin that starts with `webhook`, `someone` or `clock`: a request, a statement or a command, with
 * `{id}` for the row. `clock('10 minutes')` needs none when `anabasis.yaml` has a `clock`.
 */
export function trigger(flow: (...args: never[]) => Promise<void>, how: Promise<unknown> | Trigger): void

// What is only in a file of tests, `anabasis/tests/<name>.ts`.
/** A list of calls and what is expected of them, from a clean state. */
export function test(name: string, body: () => Promise<void>): void
export function test(name: string, options: { tags?: readonly string[]; fresh?: boolean }, body: () => Promise<void>): void
/** What has to be so before the test proves anything. When it is not, the test says nothing (inconclusive) and does not fail. */
export function given(json: Json): JsonMatchers
export function given(answers: Answers): AnswersMatchers
export function given(answer: Answer): AnswerMatchers<Answer>
export function given(status: number): { toBe(status: number): void; toBeOneOf(statuses: readonly number[]): void }
export function given(value: Found): Matchers<void>
export function given(size: Size): { toBeGreaterThanOrEqual(bytes: number): void }
/** The jobs of a BullMQ queue that have these fields, the newest first. */
export function queue(name: string, having?: Fields): Promise<Found>
/** The Redis of the service. What writes is preparation. */
export const redis: {
  /** `exists`, `value`, `kind`, `ttl_ms` and `length` of a key. */
  get(key: string): Promise<Found>
  /** The names of the keys, in order: `redis.keys('cart:*')`. */
  keys(pattern: string): Promise<Found>
  set(key: string, value: Value, options?: { ttlMs: number }): Promise<void>
  hset(key: string, field: string, value: Value): Promise<void>
  /** A key, some keys, or a pattern with `*`. `keys` is how many it has to delete. */
  delete(key: string | readonly string[], options?: { keys: number }): Promise<void>
}
/** What a service wrote in its log: `expect(await log('api')).not.toContain('secret')`. */
export function log(service: string): Promise<Found>
/** The body of a request with files: `form({ kind: 'photo', file: file('photo.png') })`. */
export function form(fields: { readonly [field: string]: string | number | boolean | Found | FilePart }): Form
/** A file of the repository, or one written here. */
export function file(path: string, options?: { name?: string; type?: string }): FilePart
export function file(made: { name: string; type?: string; text: string } | { name: string; type?: string; base64: string }): FilePart
/** A signature, in hexadecimal when nothing else is said. */
export function hmac(algorithm: 'sha1' | 'sha256' | 'sha512', secret: string | Found, message: string | Found, format?: 'hex' | 'base64' | 'base64url'): string
/** The code of an authenticator now, from the secret that the service gave. */
export function totp(secret: Found): string
/** Variables of the services in these tests. */
export function env(variables: Record<string, string>): void
/** The test stands still: `sleep('12s')`. To wait for something, use `until`. */
export function sleep(time: `${number}s` | `${number}m`): Promise<void>

// What goes in `providers/<name>.ts`: only data, which nothing runs. `{id}` comes from the path, `{body.x}` from the request.
type Reply = { readonly reply: unique symbol }
export function reply(status: number, body?: unknown): Reply
/** The variable of the service that has the address of the provider. */
export function standsFor(variable: string): void
/** A route with one answer, or with several: then the call waits until the test chooses. */
export function on(route: string, answer: Reply | Record<string, Reply>): void
