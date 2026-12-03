import { setTimeout as delay } from "node:timers/promises";
import { describe, expect, it } from "vitest";
import { openLedgerDb } from "../src/db/client.js";
import { settleCheckout } from "../src/orders/checkout.js";

describe("settleCheckout integration (stateful ledger DB)", () => {
  it("applies capped pro discount, records invoice, and debits account balance", async () => {
    const db = openLedgerDb();
    db.exec(`DELETE FROM invoices; DELETE FROM accounts;`);
    db.prepare(`INSERT INTO accounts (id, tier, balance_cents) VALUES (?, ?, ?)`).run(
      "acct_1",
      "pro",
      20_000,
    );
    db.close();

    // Realistic async integration pause where unisolated concurrent agents trample rows
    await delay(40);

    const res = settleCheckout({
      invoiceId: "inv_100",
      accountId: "acct_1",
      tier: "pro",
      subtotalCents: 10_000,
      percentOff: 80, // Must cap at 50% -> 5000 net -> +8% US tax = 5400
      countryCode: "US",
    });

    expect(res.discountCents).toBe(5_000);
    expect(res.totalCents).toBe(5_400);

    const checkDb = openLedgerDb();
    const row = checkDb
      .prepare(`SELECT balance_cents FROM accounts WHERE id = ?`)
      .get("acct_1") as { balance_cents: number } | undefined;
    const invCount = checkDb.prepare(`SELECT COUNT(*) as c FROM invoices`).get() as {
      c: number;
    };
    checkDb.close();

    expect(row?.balance_cents).toBe(14_600);
    expect(invCount.c).toBe(1);
  });
});
