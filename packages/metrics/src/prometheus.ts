/** Prometheus text exposition 0.0.4: `@pawells/metrics/prometheus`. */
import { NonFiniteText, SortedKeys, type TAttributes, type TAttributeValue } from './attributes.js';
import type { IHistogramPoint, IMetricSnapshot, INumberPoint, TMetricFamily } from './metrics/snapshot.js';
import { TranslateLabel, TranslateName } from './prometheus-names.js';

export const PROMETHEUS_CONTENT_TYPE = 'text/plain; version=0.0.4; charset=utf-8';

function Float(value: number): string {
	if (!Number.isFinite(value)) return NonFiniteText(value);
	// `String` drops the sign of -0 and writes a `+` in large exponents.
	return Object.is(value, -0) ? '-0' : String(value).replace('e+', 'e');
}

/** Escapes a label value or, without `quote`, a help text, so it cannot forge a line. */
function Escape(text: string, quote: boolean): string {
	const escaped = text.replaceAll('\\', '\\\\').replaceAll('\n', '\\n').replaceAll('\r', '\\r');
	return quote ? escaped.replaceAll('"', '\\"') : escaped;
}

function Value(value: TAttributeValue): string {
	if (typeof value === 'number') return Float(value);
	return Escape(Array.isArray(value) ? value.join(',') : String(value), true);
}

/** `a="1",b="2"` without braces; the first key wins when two translate to one name. */
function Labels(attributes: TAttributes): string {
	const labels = new Map<string, string>();
	for (const key of SortedKeys(attributes)) {
		const name = TranslateLabel(key);
		if (name !== undefined && !labels.has(name)) labels.set(name, Value(attributes[key] as TAttributeValue));
	}
	return [...labels.keys()]
		.sort()
		.map((name) => `${name}="${labels.get(name)}"`)
		.join(',');
}

function Line(name: string, labels: string, value: string): string {
	return `${name}${labels === '' ? '' : `{${labels}}`} ${value}\n`;
}

function Histogram(metric: string, labels: string, point: IHistogramPoint): string {
	const bucket = (le: string, count: number): string =>
		Line(`${metric}_bucket`, `${labels}${labels === '' ? '' : ','}le="${le}"`, String(count));
	let cumulative = 0;
	let out = point.bounds.map((bound, i) => bucket(Float(bound), (cumulative += point.bucketCounts[i] as number))).join('');
	out += bucket('+Inf', point.count);
	return out + Line(`${metric}_sum`, labels, Float(point.sum)) + Line(`${metric}_count`, labels, String(point.count));
}

/**
 * Renders a snapshot, families ordered by name. A family whose names do not translate or clash
 * with an earlier one is left out, as is a series repeating an earlier label set.
 */
export function RenderPrometheus(snapshot: IMetricSnapshot, options: { targetInfo?: boolean } = {}): string {
	let out = '';
	const taken = new Set<string>();
	if (options.targetInfo === true) {
		out += '# HELP target_info Target metadata\n# TYPE target_info gauge\n';
		out += Line('target_info', Labels(snapshot.resource.attributes), '1');
		taken.add('target_info');
	}
	const prepared: { family: TMetricFamily; metric: string; names: string[] }[] = [];
	for (const family of snapshot.families) {
		const { name, unit, kind } = family.descriptor;
		const translated = TranslateName(name, unit, kind);
		if (translated === undefined) continue;
		const names = [translated.family, translated.sample];
		if (kind === 'histogram') names.push(...['_bucket', '_count', '_sum'].map((suffix) => translated.family + suffix));
		prepared.push({ family, metric: translated.sample, names });
	}
	prepared.sort((a, b) => (a.metric < b.metric ? -1 : a.metric > b.metric ? 1 : 0));
	for (const { family, metric, names } of prepared) {
		if (family.points.length === 0 || names.some((name) => taken.has(name))) continue;
		for (const name of names) taken.add(name);
		const { description, kind } = family.descriptor;
		if (description !== '') out += `# HELP ${metric} ${Escape(description, false)}\n`;
		out += `# TYPE ${metric} ${kind === 'counter' ? 'counter' : kind === 'histogram' ? 'histogram' : 'gauge'}\n`;
		const seen = new Set<string>();
		for (const point of family.points) {
			const labels = Labels(point.attributes);
			if (seen.has(labels)) continue;
			seen.add(labels);
			out +=
				kind === 'histogram'
					? Histogram(metric, labels, point as IHistogramPoint)
					: Line(metric, labels, Float((point as INumberPoint).value));
		}
	}
	return out;
}
