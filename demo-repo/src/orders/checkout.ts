import { computeDiscountCents, type PlanTier } from "../billing/discount.js";
import { calculateTaxCents } from "../billing/tax.js";
import { openLedgerDb } from "../db/client.js";

export interface CheckoutRequest {
  invoiceId: string;
  accountId: string;
  tier: PlanTier;
  subtotalCents: number;
  percentOff: number;
  countryCode: string;
}

export function settleCheckout(req: CheckoutRequest): {
  discountCents: number;
  taxCents: number;
  totalCents: number;
} {
  const discountCents = computeDiscountCents({
    subtotalCents: req.subtotalCents,
    percentOff: req.percentOff,
    tier: req.tier,
  });
  const netCents = Math.max(0, req.subtotalCents - discountCents);
  const taxCents = calculateTaxCents(netCents, req.countryCode);
  const totalCents = netCents + taxCents;

  const db = openLedgerDb();
  try {
    db.prepare(
      `INSERT INTO invoices (id, account_id, subtotal_cents, discount_cents, total_cents)
       VALUES (?, ?, ?, ?, ?)`,
    ).run(req.invoiceId, req.accountId, req.subtotalCents, discountCents, totalCents);

    db.prepare(`UPDATE accounts SET balance_cents = balance_cents - ? WHERE id = ?`).run(
      totalCents,
      req.accountId,
    );
  } finally {
    db.close();
  }

  return { discountCents, taxCents, totalCents };
}
