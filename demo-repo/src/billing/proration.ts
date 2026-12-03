import type { PlanTier } from "./discount.js";

export function calculateProrationCents(
  oldPriceCents: number,
  newPriceCents: number,
  daysRemaining: number,
  daysInCycle: number,
  tier: PlanTier,
): number {
  if (daysInCycle <= 0 || daysRemaining <= 0) {
    return 0;
  }
  const delta = newPriceCents - oldPriceCents;
  if (delta <= 0 && tier !== "enterprise") {
    return 0;
  }
  return Math.round((delta * daysRemaining) / daysInCycle);
}
