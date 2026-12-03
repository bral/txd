import { describe, expect, it } from "vitest";
import { computeDiscountCents } from "../src/billing/discount.js";

describe("computeDiscountCents", () => {
  it("clamps negative percentOff and negative subtotal to 0", () => {
    expect(
      computeDiscountCents({ subtotalCents: 1000, percentOff: -25, tier: "pro" }),
    ).toBe(0);
    expect(
      computeDiscountCents({ subtotalCents: -500, percentOff: 20, tier: "pro" }),
    ).toBe(0);
  });

  it("caps non-enterprise discounts at 50 percent", () => {
    expect(
      computeDiscountCents({ subtotalCents: 10_000, percentOff: 80, tier: "pro" }),
    ).toBe(5_000);
  });

  it("allows 100 percent negotiated discount for enterprise tier", () => {
    expect(
      computeDiscountCents({
        subtotalCents: 10_000,
        percentOff: 100,
        tier: "enterprise",
      }),
    ).toBe(10_000);
  });
});
