// The real Worker with a clock and random numbers that tests can set.

import worker, { Directory as Real } from "../src/index.js";

const JSON_TYPE = { headers: { "Content-Type": "application/json" } };
let clock;
let draws = [];

export class Directory extends Real {
  #cursors = [];

  constructor(ctx, env) {
    super(ctx, env);
    // Counts rows like the billing does.
    this.ctx = {
      storage: {
        sql: {
          exec: (...args) => {
            const cursor = ctx.storage.sql.exec(...args);
            this.#cursors.push(cursor);
            return cursor;
          },
        },
        transactionSync: (body) => ctx.storage.transactionSync(body),
        setAlarm: (time) => ctx.storage.setAlarm(time),
        getAlarm: () => ctx.storage.getAlarm(),
      },
      abort: () => ctx.abort(),
    };
  }

  now() {
    return clock ?? Date.now();
  }

  draw() {
    return draws.shift() ?? super.draw();
  }

  async control(request) {
    if ("now" in request) clock = request.now;
    if (request.draws) draws = request.draws;
    if (request.restart) this.ctx.abort();
    if (request.alarm) await this.alarm();
    const rows = request.sql ? this.ctx.storage.sql.exec(request.sql).toArray() : [];
    const read = this.#cursors.reduce((sum, cursor) => sum + cursor.rowsRead, 0);
    const written = this.#cursors.reduce((sum, cursor) => sum + cursor.rowsWritten, 0);
    this.#cursors = [];
    return { rows, read, written, alarm: await this.ctx.storage.getAlarm(), left: draws.length };
  }
}

export default {
  async fetch(request, env, ctx) {
    if (new URL(request.url).pathname !== "/control") return worker.fetch(request, env, ctx);
    const answer = await ctx.exports.Directory.getByName("all").control(await request.json());
    return new Response(JSON.stringify(answer, (_, v) => (v instanceof ArrayBuffer ? "blob" : v)), JSON_TYPE);
  },
};
