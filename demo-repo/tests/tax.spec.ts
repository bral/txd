import { describe, expect, it } from "vitest";
import { calculateTaxCents } from "../src/billing/tax.js";

describe("calculateTaxCents", () => {
  it("applies regional VAT/sales tax rates and defaults unknown regions to 0", () => {
    expect(calculateTaxCents(10_000, "DE")).toBe(1_900);
    expect(calculateTaxCents(10_000, "JP")).toBe(0);
  });
});
