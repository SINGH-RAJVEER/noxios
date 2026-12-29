// Totals of the last days, read on the server: `bun run report --days 30 [--csv]`.

import { parseArgs } from "node:util";

import { Store, today } from "./store";

const { values } = parseArgs({
	options: { days: { type: "string", default: "30" }, csv: { type: "boolean", default: false } },
});
const store = new Store(process.env.NOXI_TELEMETRY_DB ?? "telemetry.sqlite");
const rows = store.totals(today() - Number(values.days) + 1);
if (values.csv) {
	const quote = (text: string) => `"${text.replaceAll('"', '""')}"`;
	console.log("metric,total,attributes,resource");
	for (const row of rows) console.log([row.metric, row.total, quote(row.attributes), quote(row.resource)].join(","));
} else {
	console.table(rows);
}
store.close();
