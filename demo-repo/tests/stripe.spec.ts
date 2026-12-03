import { setTimeout as delay } from "node:timers/promises";
import { describe, expect, it } from "vitest";
import { openLedgerDb } from "../src/db/client.js";
import { processStripeCreditWebhook } from "../src/webhooks/stripe.js";

describe("processStripeCreditWebhook integration (stateful ledger DB)", () => {
  it("credits account exactly once per idempotent event_id", async () => {
    const db = openLedgerDb();
    db.exec(`DELETE FROM webhook_events; DELETE FROM accounts;`);
    db.prepare(`INSERT INTO accounts (id, tier, balance_cents) VALUES (?, ?, ?)`).run(
      "acct_1",
      "enterprise",
      1_000,
    );
    db.close();

    await delay(40);

    expect(processStripeCreditWebhook("evt_abc", "acct_1", 2_500)).toBe(true);
    expect(processStripeCreditWebhook("evt_abc", "acct_1", 2_500)).toBe(false);

    const checkDb = openLedgerDb();
    const row = checkDb
      .prepare(`SELECT balance_cents FROM accounts WHERE id = ?`)
      .get("acct_1") as { balance_cents: number } | undefined;
    checkDb.close();

    expect(row?.balance_cents).toBe(3_500);
  });
});
