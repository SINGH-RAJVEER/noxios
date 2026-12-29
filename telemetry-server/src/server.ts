// The only endpoint usage counts can reach: OTLP/HTTP JSON metrics on loopback,
// behind a TLS proxy that keeps no access log.

import { createHash, randomBytes } from "node:crypto";
import { createGunzip } from "node:zlib";

import { Malformed, parse, TooLarge } from "./allowlist";
import { Store, today } from "./store";

const MAX_COMPRESSED = 32 * 1024;
const MAX_BODY = 128 * 1024;
const MAX_CONCURRENT = 32;
const PER_MINUTE = 600;
const PER_ADDRESS = 20;

export interface Options {
	store: Store;
	now?: () => number;
}

// Requests in the current minute, in total and per salted address hash. The
// salt changes daily and nothing here is written anywhere.
class Rate {
	#minute = 0;
	#day = 0;
	#salt = randomBytes(16);
	#total = 0;
	#addresses = new Map<string, number>();

	admit(address: string, now: number): boolean {
		const minute = Math.floor(now / 60_000);
		if (minute !== this.#minute) {
			this.#minute = minute;
			this.#total = 0;
			this.#addresses.clear();
		}
		if (today(now) !== this.#day) {
			this.#day = today(now);
			this.#salt = randomBytes(16);
		}
		const key = createHash("sha256").update(this.#salt).update(address).digest("base64");
		const count = this.#addresses.get(key) ?? 0;
		// Only admitted requests count, so one address cannot use up the total.
		if (count >= PER_ADDRESS || this.#total >= PER_MINUTE) return false;
		this.#total += 1;
		this.#addresses.set(key, count + 1);
		return true;
	}
}

async function read(request: Request): Promise<Buffer> {
	const chunks: Uint8Array[] = [];
	let size = 0;
	for await (const chunk of request.body ?? []) {
		size += chunk.byteLength;
		if (size > MAX_COMPRESSED) throw new TooLarge("request too large");
		chunks.push(chunk);
	}
	return Buffer.concat(chunks);
}

// Decompresses, stopping as soon as the output passes the limit.
function gunzip(data: Buffer): Promise<Buffer> {
	return new Promise((resolve, reject) => {
		const stream = createGunzip();
		const chunks: Buffer[] = [];
		let size = 0;
		stream.on("data", (chunk: Buffer) => {
			size += chunk.length;
			if (size > MAX_BODY) stream.destroy(new TooLarge("request too large"));
			else chunks.push(chunk);
		});
		stream.on("end", () => resolve(Buffer.concat(chunks)));
		stream.on("error", (error) => reject(error instanceof TooLarge ? error : new Malformed("bad gzip")));
		stream.end(data);
	});
}

function status(code: number, headers?: Record<string, string>): Response {
	return new Response(null, { status: code, headers });
}

export function handler({ store, now = Date.now }: Options): (request: Request) => Promise<Response> {
	const rate = new Rate();
	let active = 0;

	async function ingest(request: Request): Promise<Response> {
		if (!request.headers.get("content-type")?.startsWith("application/json")) return status(415);
		const encoding = request.headers.get("content-encoding") ?? "identity";
		if (encoding !== "identity" && encoding !== "gzip") return status(415);
		let body = await read(request);
		if (encoding === "gzip") body = await gunzip(body);
		let value: unknown;
		try {
			value = JSON.parse(body.toString("utf8"));
		} catch {
			throw new Malformed("bad JSON");
		}
		const day = today(now());
		const { points, rejected } = parse(value, day);
		if (points.length === 0) return status(400);
		const refused = rejected + store.add(points, day);
		if (refused === 0) return Response.json({});
		return Response.json({
			partialSuccess: { rejectedDataPoints: String(refused), errorMessage: "not on the allow list, or over the daily limit" },
		});
	}

	return async (request) => {
		const { pathname } = new URL(request.url);
		if (pathname === "/health" && request.method === "GET") return status(204);
		if (pathname !== "/v1/metrics") return status(404);
		if (request.method !== "POST") return status(405, { allow: "POST" });
		// Set by the local proxy, which replaces whatever a client sent.
		const address = request.headers.get("x-forwarded-for") ?? "local";
		if (!rate.admit(address, now())) return status(429, { "retry-after": "60" });
		if (active >= MAX_CONCURRENT) return status(503, { "retry-after": "60" });
		active += 1;
		try {
			return await ingest(request);
		} catch (error) {
			if (error instanceof TooLarge) return status(413);
			if (error instanceof Malformed) return status(400);
			// Never the request or an address.
			console.error("request failed:", error instanceof Error ? error.name : "unknown");
			return status(503, { "retry-after": "60" });
		} finally {
			active -= 1;
		}
	};
}
