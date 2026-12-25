// The words of a flow file (experimental), for the editor. Nothing here runs:
// `anabasis check flows/pay.ts` reads the file, without Node.

type Start = number | boolean | string | readonly string[]
type Field<V> = V extends readonly (infer S)[] ? S : V extends number ? number : V extends boolean ? boolean : string
type Row<F> = { -readonly [K in keyof F]: Field<F[K]> }
type Many<R> = {
  some(is: (row: R) => boolean): boolean
  every(is: (row: R) => boolean): boolean
  filter(is: (row: R) => boolean): { readonly length: number }
  readonly length: number
}
/** One row of a `many`: `(tx: Each<typeof txs>) => ...` */
export type Each<M> = M extends Many<infer R> ? R : never

/** One thing of the system. A list of words is a status, and starts as the first one. */
export function one<const F extends Record<string, Start>>(name: string, fields: F): Row<F>
/** Several of the same thing: how many, or their ids. */
export function many<const F extends Record<string, Start>>(name: string, ids: number | readonly string[], fields: F): Many<Row<F>>

type FlowOptions = {
  /** How many times it may happen in all (default: any number). */
  times?: number
}
/** What the system does from one request to its answer. Nothing else gets in between two lines. */
export function flow(name: string, body: () => Promise<unknown>): () => Promise<void>
export function flow(name: string, options: FlowOptions, body: () => Promise<unknown>): () => Promise<void>
export function flow<R>(name: string, each: Many<R>, body: (row: R) => Promise<unknown>): (id: string) => Promise<void>
export function flow<R>(name: string, each: Many<R>, options: FlowOptions, body: (row: R) => Promise<unknown>): (id: string) => Promise<void>

type RequestOptions = { as?: string; headers?: Record<string, unknown> }
/** The request that starts a flow, in its first line. */
export function POST(path: string, body?: Record<string, unknown>, options?: RequestOptions): Promise<void>
export function PUT(path: string, body?: Record<string, unknown>, options?: RequestOptions): Promise<void>
export function PATCH(path: string, body?: Record<string, unknown>, options?: RequestOptions): Promise<void>
export function DELETE(path: string, body?: Record<string, unknown>, options?: RequestOptions): Promise<void>
/** The API says no (4xx) and nothing changes: `return refused()`. */
export function refused(): void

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

/** One fixed path, for the service. */
export function scenario(name: string, body: () => Promise<void>): void
/** A bug that was found, kept so that it does not come back. */
export function regression(name: string, body: () => Promise<void>): void
export function together(...calls: Promise<void>[]): Promise<void>

// Where it is in the service. `check` only looks at the names.
/** The service that answers, and the others that have to be up. */
export function service(...names: [string, ...string[]]): void
type Source = { readonly source: unique symbol }
export function GET(path: string): Source
export function table(name: string, where: string): Source
/** `fields` says where a field is when it does not have the same name there. */
export function livesIn(thing: unknown, source: Source, fields?: string | Record<string, string>): void
