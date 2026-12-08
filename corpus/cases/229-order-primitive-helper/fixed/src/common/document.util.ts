export function normalizeDocument(value: string | null | undefined): string {
  return (value ?? '').toUpperCase().replace(/[^0-9A-Z]/g, '');
}

export function isValidDocument(doc: string): boolean {
  if (!/^\d{11}$/.test(doc) || /^(\d)\1{10}$/.test(doc)) return false;
  let sum = 0;
  for (let i = 0; i < 9; i++) {
    sum += Number(doc[i]) * (10 - i);
  }
  return sum > 0;
}

export function isValidDocumentInput(value: string | null | undefined): boolean {
  return isValidDocument(normalizeDocument(value));
}
