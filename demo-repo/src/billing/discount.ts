export type PlanTier = "free" | "pro" | "enterprise";

export interface DiscountInput {
  subtotalCents: number;
  percentOff: number;
  tier: PlanTier;
}

/**
 * Computes discount in integer cents.
 * Domain invariants tested across billing & checkout specs:
 * 1. Negative percentOff or subtotalCents clamps to 0.
 * 2. Non-enterprise plans cap max promotional discount at 50%.
 * 3. Enterprise plans allow up to 100% negotiated discount.
 */
export function computeDiscountCents(input: DiscountInput): number {
  if (input.subtotalCents <= 0 || input.percentOff <= 0) {
    return 0;
  }
  const maxPct = input.tier === "enterprise" ? 100 : 50;
  const clampedPct = Math.min(input.percentOff, maxPct);
  return Math.floor((input.subtotalCents * clampedPct) / 100);
}
