import { describe, expect, test } from "bun:test";

import { handler } from "../src/server";
import { Store } from "../src/store";
import fixture from "../../crates/noxi-telemetry/fixtures/usage.json";

// The fixture is what `noxi-telemetry` sends; its points are for day 100.
const NOW = 101 * 86_400_000;

function setup() {
	const store = new Store(":memory:");
	const serve = handler({ store, now: () => NOW });
	const send = (body: string | Uint8Array, headers: Record<string, string> = {}, path = "/v1/metrics") =>
		serve(
			new Request(`http://localhost${path}`, {
				method: "POST",
				headers: { "content-type": "application/json", ...headers },
				body,
			}),
		);
	return { store, send };
}

const body = JSON.stringify(fixture);

describe("ingest", () => {
	test("stores totals of what the client sends, plain or gzipped", async () => {
		const { store, send } = setup();
		const plain = await send(body);
		expect(plain.status).toBe(200);
		expect(await plain.json()).toEqual({});
		expect((await send(Bun.gzipSync(body), { "content-encoding": "gzip" })).status).toBe(200);
		const starts = store.totals(0).find((row) => row.metric === "noxi.starts");
		expect(starts?.total).toBe(4);
		expect(store.totals(0)).toHaveLength(4);
	});

	test("rejects only the points that are not allowed", async () => {
		const { store, send } = setup();
		const response = await send(body.replace('"tui"', '"/home/someone"'));
		expect(response.status).toBe(200);
		expect((await response.json()).partialSuccess.rejectedDataPoints).toBe("1");
		expect(JSON.stringify(store.totals(0))).not.toContain("someone");
	});

	test("accepts nothing from unknown resource keys, old days or cumulative sums", async () => {
		const { store, send } = setup();
		for (const changed of [
			body.replace("os.type", "host.name"),
			body.replaceAll("8640000000000000", "0"),
			body.replaceAll('"aggregationTemporality":1', '"aggregationTemporality":2'),
			"{}",
			"not json",
		]) {
			expect((await send(changed)).status).toBe(400);
		}
		expect(store.totals(0)).toHaveLength(0);
	});

	test("bounds size, type and path", async () => {
		const { send } = setup();
		expect((await send("x".repeat(33 * 1024))).status).toBe(413);
		const bomb = Bun.gzipSync("x".repeat(1024 * 1024));
		expect((await send(bomb, { "content-encoding": "gzip" })).status).toBe(413);
		expect((await send(body, { "content-type": "application/x-protobuf" })).status).toBe(415);
		expect((await send(body, {}, "/v1/traces")).status).toBe(404);
	});

	test("limits one address without affecting another", async () => {
		const { send } = setup();
		const from = (address: string) => send(body, { "x-forwarded-for": address });
		for (let request = 0; request < 20; request += 1) expect((await from("a")).status).toBe(200);
		for (let request = 0; request < 600; request += 1) expect((await from("a")).status).toBe(429);
		expect((await from("b")).status).toBe(200);
	});

	test("forgets totals after 90 days", async () => {
		const { store, send } = setup();
		await send(body);
		store.expire(189);
		expect(store.totals(0)).toHaveLength(4);
		store.expire(190);
		expect(store.totals(0)).toHaveLength(0);
	});
});
