import fs from "node:fs";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";

export function openLedgerDb(customPath?: string): DatabaseSync {
  const dbPath =
    customPath ??
    process.env.DATABASE_PATH ??
    path.resolve(process.cwd(), "data/test.sqlite");
  fs.mkdirSync(path.dirname(dbPath), { recursive: true });
  const db = new DatabaseSync(dbPath);
  db.exec(`
    CREATE TABLE IF NOT EXISTS accounts (
      id TEXT PRIMARY KEY,
      tier TEXT NOT NULL,
      balance_cents INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS invoices (
      id TEXT PRIMARY KEY,
      account_id TEXT NOT NULL,
      subtotal_cents INTEGER NOT NULL,
      discount_cents INTEGER NOT NULL,
      total_cents INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS webhook_events (
      event_id TEXT PRIMARY KEY,
      processed_at INTEGER NOT NULL
    );
  `);
  return db;
}
