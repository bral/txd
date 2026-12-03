export type Role = "viewer" | "member" | "billing_admin" | "owner";

export function canIssueRefund(role: Role, amountCents: number): boolean {
  if (amountCents <= 0) {
    return false;
  }
  if (role === "owner") {
    return true;
  }
  if (role === "billing_admin") {
    return amountCents <= 50_000;
  }
  return false;
}
