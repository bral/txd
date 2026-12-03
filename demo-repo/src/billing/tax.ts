export function calculateTaxCents(netAmountCents: number, countryCode: string): number {
  if (netAmountCents <= 0) {
    return 0;
  }
  const rates: Record<string, number> = {
    US: 8,
    DE: 19,
    GB: 20,
    CA: 13,
  };
  const pct = rates[countryCode] ?? 0;
  return Math.round((netAmountCents * pct) / 100);
}
