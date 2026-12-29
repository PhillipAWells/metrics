import { Utf8Length } from '../attributes.js';
import { ExportError, TelemetryError } from '../errors.js';
import type { IHistogramPoint, IMetricExporter, IMetricSnapshot, INumberPoint, TMetricFamily } from '../metrics/snapshot.js';
import { After, GlobalFetch, MonotonicMs, type TFetch } from '../platform.js';
import type { ISpanData, ISpanExporter } from '../trace/span.js';
import { ParseEndpoint } from './endpoint.js';
import { PartialSuccess } from './otlp-common.js';
import { EncodeMetric, EncodeMetrics, EncodeResource, EncodeScope } from './otlp-metrics.js';
import { EncodeSpan, EncodeTraces } from './otlp-traces.js';
import { BackoffDelay, Breaker, ClassifyStatus, MAX_RETRIES } from './retry.js';
import { Send } from './transport.js';
import type { IExportContext, IExportResult } from './types.js';

type THeaders = Record<string, string>;

export interface IOtlpExporterOptions {
	/** Base URL; `/v1/metrics` and `/v1/traces` are appended. */
	endpoint: string;
	/** Sent with every request; a function is called for each one. */
	headers?: THeaders | (() => THeaders | Promise<THeaders>);
	fetch?: TFetch;
	/** Per attempt. Default 10 000. */
	timeoutMs?: number;
	/** Default `cumulative`. */
	temporality?: 'cumulative' | 'delta';
	/** Asked before every attempt; false sends nothing. */
	enabled?: () => boolean;
	allowInsecureHttp?: boolean;
	/** Backoff jitter source, from 0 to 1. Default `Math.random`. */
	jitter?: () => number;
}

/** Most bytes all requests of one keepalive flush may hold. */
export const KEEPALIVE_BUDGET = 60 * 1024;

type TSeriesPoint = INumberPoint | IHistogramPoint;

/** The last values sent, by series. */
type TBaseline = ReadonlyMap<string, TSeriesPoint>;

/** The difference from the baseline; `undefined` when nothing changed. */
function Subtract(point: TSeriesPoint, last: TSeriesPoint | undefined): TSeriesPoint | undefined {
	// A different start time means the series was recreated: everything in it is new.
	const before = last !== undefined && last.startTimeUnixNano === point.startTimeUnixNano ? last : undefined;
	const startTimeUnixNano = before?.timeUnixNano ?? point.startTimeUnixNano;
	if ('value' in point) {
		const value = point.value - ((before as INumberPoint | undefined)?.value ?? 0);
		return value === 0 ? undefined : { ...point, startTimeUnixNano, value };
	}
	const old = before as IHistogramPoint | undefined;
	const count = point.count - (old?.count ?? 0);
	if (count === 0) return undefined;
	return {
		...point,
		startTimeUnixNano,
		count,
		sum: point.sum - (old?.sum ?? 0),
		bucketCounts: point.bucketCounts.map((n, i) => n - (old?.bucketCounts[i] ?? 0)),
	};
}

/**
 * Sends OTLP/HTTP JSON. One object serves as metric and as span exporter. Exports of one signal
 * run one after another; a keepalive export starts at once and is tried once. It reaches `fetch`
 * before returning only when `headers` is not a promise.
 */
export class OtlpExporter implements IMetricExporter, ISpanExporter {
	private readonly _Options: IOtlpExporterOptions;
	private readonly _Base: string;
	private readonly _Fetch: TFetch;
	private readonly _Breakers = { metrics: new Breaker(), traces: new Breaker() };
	private readonly _Acknowledged = new Map<string, TSeriesPoint>();
	private _Pending: TBaseline | undefined;
	private _MetricsTail: Promise<unknown> = Promise.resolve();
	private _TracesTail: Promise<unknown> = Promise.resolve();
	private _Stopped = false;

	/**
	 * @throws {TelemetryError} for a refused endpoint, or without any `fetch`
	 */
	public constructor(options: IOtlpExporterOptions) {
		this._Options = options;
		this._Base = ParseEndpoint(options.endpoint, options);
		const fetch = options.fetch ?? GlobalFetch();
		if (fetch === undefined) throw new TelemetryError('missing_fetch');
		this._Fetch = fetch;
	}

	public Export(snapshot: IMetricSnapshot, context?: IExportContext): Promise<IExportResult>;
	public Export(spans: readonly ISpanData[], context?: IExportContext): Promise<IExportResult>;
	public Export(data: IMetricSnapshot | readonly ISpanData[], context: IExportContext = {}): Promise<IExportResult> {
		const spans = Array.isArray(data);
		const run = (): Promise<IExportResult> =>
			spans ? this._Traces(data as readonly ISpanData[], context) : this._Metrics(data as IMetricSnapshot, context);
		if (context.keepalive === true) return run();
		const tail = spans ? this._TracesTail : this._MetricsTail;
		const next = tail.then(run);
		const settled = next.catch(() => undefined);
		if (spans) this._TracesTail = settled;
		else this._MetricsTail = settled;
		return next;
	}

	/** Stops retrying. */
	public Shutdown(): void {
		this._Stopped = true;
	}

	private async _Traces(spans: readonly ISpanData[], context: IExportContext): Promise<IExportResult> {
		if (spans.length === 0 || !this._Enabled()) return {};
		let kept = spans;
		if (context.budget !== undefined) {
			// The envelope is counted once; each span adds its own size and a comma.
			let size = Utf8Length(JSON.stringify(EncodeTraces(spans.slice(0, 1))));
			let count = size <= context.budget.remaining ? 1 : 0;
			while (count > 0 && count < spans.length) {
				size += Utf8Length(JSON.stringify(EncodeSpan(spans[count] as ISpanData))) + 1;
				if (size > context.budget.remaining) break;
				count++;
			}
			kept = spans.slice(0, count);
		}
		const dropped = spans.length - kept.length;
		if (kept.length === 0) return { dropped };
		const reply = await this._Post('traces', JSON.stringify(EncodeTraces(kept)), context);
		return reply === undefined ? {} : { rejected: PartialSuccess(reply, 'rejectedSpans'), dropped };
	}

	private async _Metrics(snapshot: IMetricSnapshot, context: IExportContext): Promise<IExportResult> {
		if (!this._Enabled()) return {};
		const delta = this._Options.temporality === 'delta';
		// A keepalive export counts what is in flight as delivered, so nothing is sent twice.
		const baseline = (context.keepalive === true ? this._Pending : undefined) ?? this._Acknowledged;
		const next = new Map(baseline);
		const delivered: [string, TSeriesPoint][] = [];
		const families: TMetricFamily[] = [];
		const room = context.budget?.remaining;
		let size = room === undefined ? 0 : Utf8Length(JSON.stringify(EncodeResource(snapshot.resource, [])));
		const scopes = new Set<string>();
		let dropped = 0;
		for (const family of snapshot.families) {
			const { name, kind } = family.descriptor;
			const subtract = delta && (kind === 'counter' || kind === 'histogram');
			const sent: [string, TSeriesPoint][] = [];
			const points: TSeriesPoint[] = [];
			for (const point of family.points as readonly TSeriesPoint[]) {
				const key = JSON.stringify([name, point.attributes]);
				const value = subtract ? Subtract(point, baseline.get(key)) : point;
				if (value === undefined) continue;
				points.push(value);
				if (subtract) sent.push([key, point]);
			}
			if (points.length === 0) continue;
			const output = { ...family, points } as TMetricFamily;
			if (room !== undefined) {
				const encoded = Utf8Length(JSON.stringify(EncodeMetric(output, delta ? 1 : 2)));
				// The first family of a scope also pays for the scope around it. Each adds a comma.
				const scope = scopes.has(family.scope) ? 0 : Utf8Length(JSON.stringify(EncodeScope(family.scope, []))) + 1;
				const cost = encoded + 1 + scope;
				if (size + cost > room) {
					dropped += points.length;
					continue;
				}
				size += cost;
				scopes.add(family.scope);
			}
			families.push(output);
			for (const [key, point] of sent) next.set(key, point);
			delivered.push(...sent);
		}
		if (families.length === 0) return { dropped };
		const body = JSON.stringify(EncodeMetrics({ resource: snapshot.resource, families }, delta ? 1 : 2));
		this._Pending = next;
		try {
			const reply = await this._Post('metrics', body, context);
			if (reply === undefined) return {};
			// Advanced only on success: a failed export is carried into the next one.
			for (const [key, point] of delivered) {
				// A keepalive export may have delivered a newer value in the meantime.
				if ((this._Acknowledged.get(key)?.timeUnixNano ?? 0n) <= point.timeUnixNano) this._Acknowledged.set(key, point);
			}
			return { rejected: PartialSuccess(reply, 'rejectedDataPoints'), dropped };
		} finally {
			if (this._Pending === next) this._Pending = undefined;
		}
	}

	private _Enabled(): boolean {
		try {
			return this._Options.enabled?.() !== false;
		} catch {
			return false;
		}
	}

	/**
	 * The response body of a successful request, or `undefined` when disabled. Rejects with
	 * `ExportError`.
	 */
	private async _Post(signal: 'metrics' | 'traces', body: string, context: IExportContext): Promise<string | undefined> {
		const breaker = this._Breakers[signal];
		if (!breaker.Allows(MonotonicMs())) throw new ExportError('circuit_open');
		if (context.budget !== undefined) context.budget.remaining -= Utf8Length(body);
		const deadline = context.timeoutMs === undefined ? Infinity : MonotonicMs() + context.timeoutMs;
		for (let attempt = 0; ; attempt++) {
			if (!this._Enabled()) return undefined;
			let headers = this._Headers();
			// Not awaited when already a value: a keepalive send must reach `fetch` synchronously.
			if (headers instanceof Promise) headers = await this._InTime(headers);
			const result = await Send(this._Fetch, {
				url: `${this._Base}/v1/${signal}`,
				headers: { ...headers, 'Content-Type': 'application/json' },
				body,
				timeoutMs: this._Options.timeoutMs ?? 10_000,
				keepalive: context.keepalive === true,
			});
			const { verdict, retryAfterSeconds } = result.ok
				? ClassifyStatus(result.status, result.retryAfter)
				: { verdict: 'retry' as const, retryAfterSeconds: null };
			if (result.ok && verdict === 'success') {
				breaker.Succeeded();
				return result.body;
			}
			const delay = retryAfterSeconds === null ? BackoffDelay(attempt, (this._Options.jitter ?? Math.random)()) : retryAfterSeconds * 1000;
			const again = verdict === 'retry' && attempt < MAX_RETRIES && context.keepalive !== true && !this._Stopped;
			if (!again || MonotonicMs() + delay >= deadline) break;
			await new Promise<void>((resolve) => After(delay, resolve, true));
			if (this._Stopped) break;
		}
		breaker.Failed(MonotonicMs());
		throw new ExportError();
	}

	/** A header callback that never settles must not hold back every later export. */
	private _InTime(headers: Promise<THeaders>): Promise<THeaders> {
		return new Promise((resolve, reject) => {
			const timer = After(this._Options.timeoutMs ?? 10_000, () => reject(new ExportError()));
			headers.then(resolve, reject).finally(() => timer.Cancel());
		});
	}

	private _Headers(): THeaders | Promise<THeaders> {
		const { headers } = this._Options;
		try {
			const value = typeof headers === 'function' ? headers() : (headers ?? {});
			return value instanceof Promise
				? value.catch(() => {
						throw new ExportError();
					})
				: value;
		} catch {
			throw new ExportError();
		}
	}
}
