// The words of a flow file (experimental), for the editor. Nothing here runs:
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
/** The request that starts a flow, in its first line. */
export function POST(path: string, body?: Record<string, unknown>, options?: RequestOptions): Promise<void>
export function PUT(path: string, body?: Record<string, unknown>, options?: RequestOptions): Promise<void>
export function PATCH(path: string, body?: Record<string, unknown>, options?: RequestOptions): Promise<void>
export function DELETE(path: string, body?: Record<string, unknown>, options?: RequestOptions): Promise<void>
type Source = { readonly source: unique symbol }
type Person = {
  GET(path: string): Source
  POST(path: string, body?: Record<string, unknown>): Promise<void>
  PUT(path: string, body?: Record<string, unknown>): Promise<void>
  PATCH(path: string, body?: Record<string, unknown>): Promise<void>
  DELETE(path: string, body?: Record<string, unknown>): Promise<void>
}
/** Who asks, a persona of `anabasis.yaml`: `const admin = as('admin')`, and then `admin.POST('/orders', { item })`. */
export function as(persona: string, options?: { headers?: Record<string, unknown> }): Person
export function as(options: { headers: Record<string, unknown> }): Person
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
/**
 * In a `scenario`: at this line the value is this, in every order of events that gets here.
 * To wait for it, `await until(() => ...)`.
 */
export function expect<const T>(value: T): { toBe(other: NoInfer<T>): void; toBeOneOf(others: readonly NoInfer<T>[]): void }

// Where it is in the service, for `anabasis run`. `check` only looks at the names.
/** The service that answers, and the others that have to be up. */
export function service(...names: [string, ...string[]]): void
/** A YAML file with the `requires` of a spec: the rows that exist before the test. */
export function setup(file: string): void
/** What stands for a provider in a test: `providers/<name>.ts`, or a program of your own with a mode for each answer. */
export function answers<A extends string>(provider: Provider<A>, name: string, modes?: Record<A, string>): void
/** A route that answers JSON. `{id}` is the id of the row, and a 404 there says that the row does not exist. */
export function GET(path: string, options?: RequestOptions): Source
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
export function sql(statement: string): Trigger
/** A program and its arguments, without a shell: `command('node', 'scripts/release.mjs', '{id}')`. */
export function command(program: string, ...args: string[]): Trigger
/**
 * How `run` makes a flow begin that starts with `webhook`, `someone` or `clock`: a request, a statement or a command, with
 * `{id}` for the row. `clock('10 minutes')` needs none when `anabasis.yaml` has a `clock`.
 */
export function trigger(flow: (...args: never[]) => Promise<void>, how: Promise<void> | Trigger): void

// What goes in `providers/<name>.ts`: only data, which nothing runs. `{id}` comes from the path, `{body.x}` from the request.
type Reply = { readonly reply: unique symbol }
export function reply(status: number, body?: unknown): Reply
/** The variable of the service that has the address of the provider. */
export function standsFor(variable: string): void
/** A route with one answer, or with several: then the call waits until the test chooses. */
export function on(route: string, answer: Reply | Record<string, Reply>): void
