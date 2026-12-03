export function computeOverageCents(
  usedUnits: number,
  includedUnits: number,
  unitPriceCents: number,
): number {
  const overage = Math.max(0, usedUnits - includedUnits);
  return overage * Math.max(0, unitPriceCents);
}
