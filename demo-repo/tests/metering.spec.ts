import { describe, expect, it } from "vitest";
import { computeOverageCents } from "../src/usage/metering.js";

describe("computeOverageCents", () => {
  it("charges strictly above included quota", () => {
    expect(computeOverageCents(80, 100, 15)).toBe(0);
    expect(computeOverageCents(120, 100, 15)).toBe(300);
  });
});
