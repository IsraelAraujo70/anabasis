/** Unrelated dynamic property write helper (triggers `writes.dynamic`). */
export function setHeader(headers: Record<string, string>, key: string, value: string): void {
  headers[key] = value;
}
