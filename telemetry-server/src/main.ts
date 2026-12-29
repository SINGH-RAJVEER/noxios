import { handler } from "./server";
import { Store, today } from "./store";

const store = new Store(process.env.NOXI_TELEMETRY_DB ?? "telemetry.sqlite");
const server = Bun.serve({
	// Loopback only: TLS and the client address come from the proxy in front.
	hostname: "127.0.0.1",
	port: Number(process.env.NOXI_TELEMETRY_PORT ?? 4318),
	idleTimeout: 5,
	maxRequestBodySize: 32 * 1024,
	fetch: handler({ store }),
});
setInterval(() => store.expire(today()), 3_600_000);
for (const signal of ["SIGINT", "SIGTERM"] as const) {
	process.on(signal, () => {
		void server.stop().then(() => {
			store.close();
			process.exit(0);
		});
	});
}
console.log(`listening on ${server.url}`);
