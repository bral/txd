import { describe, expect, it } from "vitest";
import { canIssueRefund } from "../src/auth/permissions.js";

describe("canIssueRefund", () => {
  it("enforces 500 dollar cap on billing_admin and unlimited on owner", () => {
    expect(canIssueRefund("billing_admin", 50_000)).toBe(true);
    expect(canIssueRefund("billing_admin", 50_001)).toBe(false);
    expect(canIssueRefund("owner", 999_999)).toBe(true);
    expect(canIssueRefund("member", 100)).toBe(false);
  });
});
