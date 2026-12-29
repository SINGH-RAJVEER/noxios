// What the server accepts. Anything not named in allowlist.json is refused.

import rules from "../allowlist.json";

export interface Point {
	day: number;
	metric: string;
	resource: string;
	attributes: string;
	count: number;
}

export interface Parsed {
	points: Point[];
	rejected: number;
}

export class Malformed extends Error {}
export class TooLarge extends Error {}

const MAX_POINTS = 256;
const MAX_COUNT = 1000;
const MAX_AGE_DAYS = 31;
const DAY_NANOS = 86_400_000_000_000n;

type Rule = string[] | { pattern: string };
const attributeRules = new Map(Object.entries(rules.attributes as Record<string, Rule>));
const resourceRules = new Map(Object.entries(rules.resource));
const metricRules = new Map(Object.entries(rules.metrics));

type Json = Record<string, unknown>;

function object(value: unknown): Json {
	if (typeof value !== "object" || value === null || Array.isArray(value)) {
		throw new Malformed("expected an object");
	}
	return value as Json;
}

function list(value: unknown): unknown[] {
	if (!Array.isArray(value)) throw new Malformed("expected an array");
	return value;
}

// The attributes as a map, or null when one is not a string or repeats.
function strings(value: unknown): Map<string, string> | null {
	const found = new Map<string, string>();
	for (const entry of list(value ?? [])) {
		const { key, value: any } = object(entry);
		const text = object(any).stringValue;
		if (typeof key !== "string" || typeof text !== "string" || found.has(key)) return null;
		found.set(key, text);
	}
	return found;
}

function permits(rule: Rule, value: string): boolean {
	return Array.isArray(rule) ? rule.includes(value) : new RegExp(rule.pattern).test(value);
}

function canonical(attributes: Map<string, string>): string {
	return JSON.stringify(Object.fromEntries([...attributes].sort(([a], [b]) => (a < b ? -1 : 1))));
}

function resourceOf(value: unknown): string | null {
	const attributes = strings(object(value ?? {}).attributes);
	if (!attributes || attributes.size !== resourceRules.size) return null;
	for (const [key, text] of attributes) {
		if (!resourceRules.get(key)?.includes(text)) return null;
	}
	return canonical(attributes);
}

function dayOf(nanos: unknown, today: number): number | null {
	if (typeof nanos !== "string" || !/^[0-9]{1,20}$/.test(nanos)) return null;
	const day = Number(BigInt(nanos) / DAY_NANOS);
	return day >= today - MAX_AGE_DAYS && day <= today + 1 ? day : null;
}

function countOf(value: unknown): number | null {
	const count = typeof value === "string" && /^[0-9]{1,4}$/.test(value) ? Number(value) : value;
	return typeof count === "number" && Number.isInteger(count) && count >= 1 && count <= MAX_COUNT ? count : null;
}

function pointOf(metric: string, value: unknown, resource: string, today: number): Point | null {
	const rule = metricRules.get(metric);
	if (!rule) return null;
	const point = object(value);
	const attributes = strings(point.attributes);
	const day = dayOf(point.startTimeUnixNano, today);
	const count = countOf(point.asInt);
	if (!attributes || day === null || count === null) return null;
	const allowed = [...rule.required, ...rule.optional];
	if (rule.required.some((key) => !attributes.has(key))) return null;
	for (const [key, text] of attributes) {
		const values = attributeRules.get(key);
		if (!allowed.includes(key) || !values || !permits(values, text)) return null;
	}
	return { day, metric, resource, attributes: canonical(attributes), count };
}

// The acceptable points of an OTLP/JSON metrics request, and how many were not.
export function parse(body: unknown, today: number): Parsed {
	const parsed: Parsed = { points: [], rejected: 0 };
	let seen = 0;
	for (const resourceMetrics of list(object(body).resourceMetrics)) {
		const { resource, scopeMetrics } = object(resourceMetrics);
		const names = resourceOf(resource);
		for (const scopeMetric of list(scopeMetrics)) {
			const { scope, metrics } = object(scopeMetric);
			const scoped = object(scope ?? {}).name === rules.scope;
			for (const value of list(metrics)) {
				const { name, sum } = object(value);
				const data = object(sum ?? {});
				const points = list(data.dataPoints ?? []);
				seen += points.length;
				if (seen > MAX_POINTS) throw new TooLarge("too many data points");
				const delta = data.aggregationTemporality === 1 && data.isMonotonic === true;
				for (const entry of points) {
					const point = names && scoped && delta && typeof name === "string" ? pointOf(name, entry, names, today) : null;
					if (point) parsed.points.push(point);
					else parsed.rejected += 1;
				}
			}
		}
	}
	return parsed;
}
