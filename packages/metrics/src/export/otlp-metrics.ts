import type { IHistogramPoint, IMetricSnapshot, INumberPoint, TMetricFamily } from '../metrics/snapshot.js';
import { Double, GroupBy, KeyValues } from './otlp-common.js';

/** `AggregationTemporality`: 1 delta, 2 cumulative. */
export type TTemporality = 1 | 2;

function Point(point: INumberPoint | IHistogramPoint): object {
	const head = {
		attributes: KeyValues(point.attributes),
		startTimeUnixNano: String(point.startTimeUnixNano),
		timeUnixNano: String(point.timeUnixNano),
	};
	if ('value' in point) {
		return Number.isSafeInteger(point.value) ? { ...head, asInt: String(point.value) } : { ...head, asDouble: Double(point.value) };
	}
	return {
		...head,
		count: String(point.count),
		sum: Double(point.sum),
		bucketCounts: point.bucketCounts.map(String),
		explicitBounds: point.bounds.map(Double),
	};
}

/**
 * One OTLP `Metric`. The temporality applies to counters and histograms; up-down counters are
 * always cumulative.
 */
export function EncodeMetric(family: TMetricFamily, temporality: TTemporality): object {
	const { name, description, unit, kind } = family.descriptor;
	const dataPoints = family.points.map(Point);
	const data =
		kind === 'histogram'
			? { histogram: { dataPoints, aggregationTemporality: temporality } }
			: kind === 'counter'
				? { sum: { dataPoints, aggregationTemporality: temporality, isMonotonic: true } }
				: kind === 'up_down_counter'
					? { sum: { dataPoints, aggregationTemporality: 2, isMonotonic: false } }
					: { gauge: { dataPoints } };
	return { name, ...(description === '' ? {} : { description }), ...(unit === '' ? {} : { unit }), ...data };
}

/** One OTLP `ScopeMetrics`. */
export function EncodeScope(name: string, metrics: object[]): object {
	return { scope: { name }, metrics };
}

/** The request around the scopes of one resource. */
export function EncodeResource(resource: IMetricSnapshot['resource'], scopeMetrics: object[]): object {
	return { resourceMetrics: [{ resource: { attributes: KeyValues(resource.attributes) }, scopeMetrics }] };
}

/** An `ExportMetricsServiceRequest`, scopes in sorted order. */
export function EncodeMetrics(snapshot: IMetricSnapshot, temporality: TTemporality = 2): object {
	const families = snapshot.families.filter((family) => family.points.length > 0);
	if (families.length === 0) return { resourceMetrics: [] };
	const scopes = GroupBy(families, (family) => family.scope);
	return EncodeResource(
		snapshot.resource,
		[...scopes.keys()].sort().map((name) =>
			EncodeScope(
				name,
				(scopes.get(name) as TMetricFamily[]).map((family) => EncodeMetric(family, temporality)),
			),
		),
	);
}
