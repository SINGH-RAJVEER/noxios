// Daily totals, and nothing else: no requests and no addresses.

import { Database } from "bun:sqlite";
import { chmodSync } from "node:fs";

import type { Point } from "./allowlist";

export const KEEP_DAYS = 90;
const NEW_GROUPS_A_DAY = 20_000;

export function today(now = Date.now()): number {
	return Math.floor(now / 86_400_000);
}

export class Store {
	readonly #db: Database;
	#created = { day: 0, groups: 0 };

	constructor(path: string) {
		this.#db = new Database(path, { create: true, strict: true });
		if (path !== ":memory:") chmodSync(path, 0o600);
		this.#db.run("PRAGMA secure_delete = ON");
		this.#db.run(
			"CREATE TABLE IF NOT EXISTS daily_counts (day INTEGER NOT NULL, metric TEXT NOT NULL, resource TEXT NOT NULL, attributes TEXT NOT NULL, total INTEGER NOT NULL, PRIMARY KEY (day, metric, resource, attributes))",
		);
		this.expire(today());
	}

	// Adds the points and returns how many the daily cap on new groups refused.
	add(points: Point[], day: number): number {
		if (this.#created.day !== day) this.#created = { day, groups: 0 };
		const exists = this.#db.query(
			"SELECT 1 FROM daily_counts WHERE day = $day AND metric = $metric AND resource = $resource AND attributes = $attributes",
		);
		const insert = this.#db.query(
			"INSERT INTO daily_counts VALUES ($day, $metric, $resource, $attributes, $count) ON CONFLICT DO UPDATE SET total = total + excluded.total",
		);
		let refused = 0;
		this.#db.transaction(() => {
			for (const { count, ...key } of points) {
				if (!exists.get(key)) {
					if (this.#created.groups >= NEW_GROUPS_A_DAY) {
						refused += 1;
						continue;
					}
					this.#created.groups += 1;
				}
				insert.run({ ...key, count });
			}
			this.expire(day);
		})();
		return refused;
	}

	expire(day: number): void {
		this.#db.query("DELETE FROM daily_counts WHERE day <= $oldest").run({ oldest: day - KEEP_DAYS });
	}

	totals(since: number): { metric: string; attributes: string; resource: string; total: number }[] {
		return this.#db
			.query(
				"SELECT metric, attributes, resource, SUM(total) AS total FROM daily_counts WHERE day >= $since GROUP BY metric, attributes, resource ORDER BY metric, total DESC",
			)
			.all({ since }) as { metric: string; attributes: string; resource: string; total: number }[];
	}

	close(): void {
		this.#db.close();
	}
}
