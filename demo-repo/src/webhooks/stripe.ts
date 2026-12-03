import { openLedgerDb } from "../db/client.js";

export function processStripeCreditWebhook(
  eventId: string,
  accountId: string,
  creditCents: number,
): boolean {
  const db = openLedgerDb();
  try {
    const existing = db
      .prepare(`SELECT event_id FROM webhook_events WHERE event_id = ?`)
      .get(eventId);
    if (existing) {
      return false;
    }
    db.prepare(`INSERT INTO webhook_events (event_id, processed_at) VALUES (?, ?)`).run(
      eventId,
      Date.now(),
    );
    db.prepare(`UPDATE accounts SET balance_cents = balance_cents + ? WHERE id = ?`).run(
      creditCents,
      accountId,
    );
    return true;
  } finally {
    db.close();
  }
}
