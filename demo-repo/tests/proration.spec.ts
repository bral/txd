import { describe, expect, it } from "vitest";
import { calculateProrationCents } from "../src/billing/proration.js";

describe("calculateProrationCents", () => {
  it("waives negative downgrade credits for non-enterprise plans", () => {
    expect(calculateProrationCents(10_000, 4_000, 15, 30, "pro")).toBe(0);
  });

  it("issues proportional downgrade credit for enterprise plans", () => {
    expect(calculateProrationCents(10_000, 4_000, 15, 30, "enterprise")).toBe(-3_000);
  });
});
