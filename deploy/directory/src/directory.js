// All numbers live in one object, so a number is unique without coordination.

import { DurableObject } from "cloudflare:workers";
import { network } from "./address.js";
import { randomNumber } from "./number.js";
import { CHANGE, REMOVE } from "./record.js";

const SECOND = 1000;
const MINUTE = 60 * SECOND;
const DAY = 24 * 60 * MINUTE;

const CLOCK_WINDOW = 10 * MINUTE;
const RESOLVABLE = 180 * DAY;
const RESERVED = 365 * DAY;
const BLOCKED_DAYS = 365;

const REPORT_INTERVAL = MINUTE;
const CHANGES_PER_DAY = 3;
const LOOKUPS_PER_MINUTE = 30;
const NEW_NUMBERS_PER_ADDRESS = 10;
const DRAWS = 32;

// Only ever add to this, and only columns that may be null or have a default.
// The previous version must keep working after a rollback, so every INSERT names
// its columns.
const SCHEMA = `
  -- time_ms is the signed time and stops replays. reported_ms is our own clock
  -- and decides about expiry. changes counts on the UTC day change_day.
  CREATE TABLE IF NOT EXISTS host (
    key BLOB PRIMARY KEY, number INTEGER NOT NULL UNIQUE,
    record BLOB NOT NULL, time_ms INTEGER NOT NULL, reported_ms INTEGER NOT NULL,
    change_day INTEGER NOT NULL, changes INTEGER NOT NULL
  ) WITHOUT ROWID;
  -- Numbers that were changed or removed. until_day is the last blocked day.
  CREATE TABLE IF NOT EXISTS retired (number INTEGER PRIMARY KEY, until_day INTEGER NOT NULL);
  -- Without this, anyone who looked up a Host just before it was removed could
  -- send its old record again and bring it back.
  CREATE TABLE IF NOT EXISTS removed (
    key BLOB PRIMARY KEY, time_ms INTEGER NOT NULL,
    change_day INTEGER NOT NULL, changes INTEGER NOT NULL
  ) WITHOUT ROWID;
  CREATE TABLE IF NOT EXISTS daily (day INTEGER PRIMARY KEY, new_numbers INTEGER NOT NULL);
`;

const dayOf = (time) => Math.floor(time / DAY);
const untilTomorrow = (now) => Math.ceil(((dayOf(now) + 1) * DAY - now) / SECOND);

export class Directory extends DurableObject {
  // Counters per address stay in memory. A restart of the object resets them.
  #secret;
  #lookups = { window: -1, counts: new Map() };
  #assigned = { window: -1, counts: new Map() };

  constructor(ctx, env) {
    super(ctx, env);
    ctx.blockConcurrencyWhile(async () => {
      ctx.storage.sql.exec(SCHEMA);
      this.#secret = await crypto.subtle.importKey(
        "raw",
        crypto.getRandomValues(new Uint8Array(32)),
        { name: "HMAC", hash: "SHA-256" },
        false,
        ["sign"],
      );
      if ((await ctx.storage.getAlarm()) === null) await this.#scheduleCleanup();
    });
  }

  // Tests replace these two.
  now() {
    return Date.now();
  }
  draw() {
    return randomNumber();
  }

  async byNumber(number, address) {
    return this.#lookup("number", Number(number), await this.#tag(address));
  }

  async byKey(key, address) {
    return this.#lookup("key", key, await this.#tag(address));
  }

  #lookup(column, value, tag) {
    const now = this.now();
    const used = count(this.#lookups, Math.floor(now / MINUTE), tag);
    if (used >= LOOKUPS_PER_MINUTE) {
      return { error: "limited", retryAfter: Math.ceil((MINUTE - (now % MINUTE)) / SECOND) };
    }
    this.#lookups.counts.set(tag, used + 1);
    const row = this.#first(
      `SELECT record FROM host WHERE ${column} = ? AND reported_ms > ?`,
      value,
      now - RESOLVABLE,
    );
    return row ? { record: new Uint8Array(row.record) } : { error: "not_found" };
  }

  /** Handles a record whose format and signature the Worker has checked. */
  async report(record, address) {
    const tag = await this.#tag(address);
    // No await from here on, so reports cannot interleave.
    return this.ctx.storage.transactionSync(() => this.#report(record, tag, this.now()));
  }

  #report({ operation, key, time, bytes, wanted }, tag, now) {
    const host = this.#first(
      "SELECT * FROM host WHERE key = ? AND reported_ms > ?",
      key,
      now - RESERVED,
    );
    const known = host ?? this.#first("SELECT * FROM removed WHERE key = ?", key);

    // `time` in the answer is always one that the next record may use.
    const next = Math.max(now, (known?.time_ms ?? 0) + 1);
    if (Math.abs(time - now) > CLOCK_WINDOW) return { error: "clock", time: next };
    // The number stays out of this answer: records are public, and whoever
    // repeats one must not learn the number of a known key.
    if (known && time <= known.time_ms) return { error: "conflict", time: next };

    const today = dayOf(now);
    // By the recorded day, because the cleanup may run late.
    const knownToday = known?.change_day === today;
    const changes = knownToday ? known.changes : 0;

    if (operation === REMOVE) {
      if (host) {
        this.#retire(host.number, today);
        this.#run("DELETE FROM host WHERE key = ?", key);
        this.#run(
          `INSERT OR REPLACE INTO removed (key, time_ms, change_day, changes)
             VALUES (?, ?, ?, ?)`,
          key,
          time,
          today,
          changes,
        );
      }
      return {};
    }

    if (host && operation !== CHANGE) {
      const wait = host.reported_ms + REPORT_INTERVAL - now;
      if (wait > 0) return { error: "limited", retryAfter: Math.ceil(wait / SECOND) };
      this.#run(
        "UPDATE host SET record = ?, time_ms = ?, reported_ms = ? WHERE key = ?",
        bytes,
        time,
        now,
        key,
      );
      return { number: String(host.number) };
    }

    // Everything below hands out a number. That is a change if the key has one
    // or had one until it was removed earlier today.
    const assigned = count(this.#assigned, today, tag);
    const registered = this.#first("SELECT new_numbers FROM daily WHERE day = ?", today);
    if (
      changes >= CHANGES_PER_DAY ||
      assigned >= NEW_NUMBERS_PER_ADDRESS ||
      (!host && (registered?.new_numbers ?? 0) >= Number(this.env.NEW_NUMBERS_PER_DAY))
    ) {
      return { error: "limited", retryAfter: untilTomorrow(now) };
    }
    const restored = operation === CHANGE ? undefined : wanted;
    const number =
      restored && this.#free(Number(restored), now) ? Number(restored) : this.#drawFree(now);
    if (number === undefined) return { error: "unavailable" };

    if (host) {
      this.#retire(host.number, today);
      this.#run(
        `UPDATE host SET number = ?, record = ?, time_ms = ?, reported_ms = ?,
           change_day = ?, changes = ? WHERE key = ?`,
        number,
        bytes,
        time,
        now,
        today,
        changes + 1,
        key,
      );
    } else {
      // Rows that are past their year but not cleaned up yet.
      this.#run("DELETE FROM host WHERE key = ? OR number = ?", key, number);
      this.#run(
        `INSERT INTO host (key, number, record, time_ms, reported_ms, change_day, changes)
           VALUES (?, ?, ?, ?, ?, ?, ?)`,
        key,
        number,
        bytes,
        time,
        now,
        today,
        knownToday ? changes + 1 : 0,
      );
      if (known) this.#run("DELETE FROM removed WHERE key = ?", key);
      this.#run(
        `INSERT INTO daily (day, new_numbers) VALUES (?, 1)
           ON CONFLICT (day) DO UPDATE SET new_numbers = new_numbers + 1`,
        today,
      );
    }
    this.#assigned.counts.set(tag, assigned + 1);
    return { number: String(number) };
  }

  #drawFree(now) {
    for (let i = 0; i < DRAWS; i++) {
      const number = Number(this.draw());
      if (this.#free(number, now)) return number;
    }
    return undefined;
  }

  #free(number, now) {
    return (
      !this.#first(
        "SELECT 1 FROM host WHERE number = ? AND reported_ms > ?",
        number,
        now - RESERVED,
      ) &&
      !this.#first(
        "SELECT 1 FROM retired WHERE number = ? AND until_day >= ?",
        number,
        dayOf(now),
      )
    );
  }

  #retire(number, today) {
    this.#run(
      "INSERT OR REPLACE INTO retired (number, until_day) VALUES (?, ?)",
      number,
      today + BLOCKED_DAYS,
    );
  }

  async alarm() {
    // In read-only mode the data stays as it is, so it can be examined.
    if (this.env.MODE !== "readonly") {
      const now = this.now();
      const today = dayOf(now);
      this.ctx.storage.transactionSync(() => {
        this.#run("DELETE FROM host WHERE reported_ms <= ?", now - RESERVED);
        this.#run("DELETE FROM retired WHERE until_day < ?", today);
        // Kept for the day because of the count, and until the clock check
        // alone refuses every record from before the removal.
        this.#run(
          "DELETE FROM removed WHERE change_day < ? AND time_ms < ?",
          today,
          now - CLOCK_WINDOW,
        );
        this.#run("DELETE FROM daily WHERE day < ?", today);
      });
    }
    await this.#scheduleCleanup();
  }

  /** Shortly after 00:00 UTC, when the free daily limits start again. */
  #scheduleCleanup() {
    return this.ctx.storage.setAlarm((dayOf(this.now()) + 1) * DAY + 10 * MINUTE);
  }

  async #tag(address) {
    const text = new TextEncoder().encode(network(address));
    const mac = await crypto.subtle.sign("HMAC", this.#secret, text);
    return String.fromCharCode(...new Uint8Array(mac, 0, 16));
  }

  #first(query, ...values) {
    return this.#run(query, ...values).toArray()[0];
  }

  #run(query, ...values) {
    return this.ctx.storage.sql.exec(query, ...values);
  }
}

/** What `tag` has used in this window. A new window starts with an empty map. */
function count(counter, window, tag) {
  if (counter.window !== window) {
    counter.window = window;
    counter.counts = new Map();
  }
  return counter.counts.get(tag) ?? 0;
}
