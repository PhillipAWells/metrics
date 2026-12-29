import { DEFAULT_LIMITS, MakeAttributes, type ILimits, type TAttributes } from './attributes.js';
import { SYSTEM_CLOCK, ToNanos, type IClock } from './clock.js';
import { DropCounters, type IDiagnostic, type TDiagnosticHandler, type TSignal } from './diagnostics.js';
import { ExportError, TelemetryError } from './errors.js';
import { BatchQueue } from './export/queue.js';
import { KEEPALIVE_BUDGET } from './export/otlp-exporter.js';
import type { IExportContext, IExportResult } from './export/types.js';
import { ResolveRandom, type TRandomSource } from './ids.js';
import { Observe, type IHistogramCell } from './metrics/aggregation.js';
import { DEFAULT_BUCKETS, SELF_PREFIX, type IDescriptor, type TInstrumentKind } from './metrics/descriptor.js';
import { Meter, Registry, type IMeterCore } from './metrics/instruments.js';
import type { IMetricExporter, IMetricSnapshot, INumberPoint, TMetricFamily } from './metrics/snapshot.js';
import { After, Every, type ITimer } from './platform.js';
import { CreateResource, type IResource, type IResourceOptions } from './resource.js';
import { AlwaysOff, AlwaysOn, ParentBased, type ISampler } from './sampling.js';
import type { ISpanData, ISpanExporter } from './trace/span.js';
import { Tracer, type ITracerCore } from './trace/tracer.js';

export interface ITelemetryOptions {
	resource: IResourceOptions;
	metricExporters?: readonly IMetricExporter[];
	spanExporters?: readonly ISpanExporter[];
	/** Default: `ParentBased(AlwaysOn)` with a span exporter, `AlwaysOff` without. */
	sampler?: ISampler;
	clock?: IClock;
	/** Default `crypto.getRandomValues`. */
	random?: TRandomSource;
	/** Default 60 000; 0 disables the timer. */
	metricIntervalMs?: number;
	/** Default 5 000; 0 disables the timer. */
	spanIntervalMs?: number;
	limits?: Partial<ILimits>;
	onDiagnostic?: TDiagnosticHandler;
}

export type TExportOutcome = 'ok' | 'failed' | 'timed_out';

export interface IFlushReport {
	/** Every export succeeded in time. */
	readonly ok: boolean;
	readonly exports: readonly { readonly signal: TSignal; readonly exporter: number; readonly outcome: TExportOutcome }[];
}

interface ILane<E> {
	readonly exporter: E;
	readonly index: number;
	running: Promise<TExportOutcome> | undefined;
}

interface ISpanLane extends ILane<ISpanExporter> {
	readonly queue: BatchQueue<ISpanData>;
}

const FLUSH_TIMEOUT_MS = 10_000;
const SHUTDOWN_TIMEOUT_MS = 5_000;
const SELF_SCOPE = 'pawells-metrics';

/** Limits where 0 means "none of these". The others need at least 1. */
const ZERO_ALLOWED: ReadonlySet<keyof ILimits> = new Set([
	'maxAttributes',
	'maxArrayLength',
	'maxEventsPerSpan',
	'maxLinksPerSpan',
	'maxAttributesPerEvent',
	'maxInstruments',
	'queueSize',
]);

/** The defaults with the overrides that are not `undefined`. A bad limit could hang a flush. */
function ResolveLimits(overrides: Partial<ILimits> = {}): Readonly<ILimits> {
	const limits: ILimits = { ...DEFAULT_LIMITS };
	for (const name of Object.keys(DEFAULT_LIMITS) as (keyof ILimits)[]) {
		const value = overrides[name];
		if (value === undefined) continue;
		if (!Number.isInteger(value) || value < (ZERO_ALLOWED.has(name) ? 0 : 1)) throw new TelemetryError('invalid_config');
		limits[name] = value;
	}
	return Object.freeze(limits);
}

/** `work`, or `fallback` after `ms`. */
function Within<T>(ms: number, work: Promise<T>, fallback: T): Promise<T> {
	return new Promise((resolve) => {
		const timer = After(ms, () => resolve(fallback));
		void work.then((value) => {
			timer.Cancel();
			resolve(value);
		});
	});
}

/** Records metrics and spans in process and hands them to the exporters. */
export class Telemetry {
	private readonly _Resource: IResource;
	private readonly _Clock: IClock;
	private readonly _Limits: Readonly<ILimits>;
	private readonly _Drops: DropCounters;
	private readonly _Registry: Registry;
	private readonly _Meters: IMeterCore;
	private readonly _Tracers: ITracerCore;
	private readonly _MetricLanes: ILane<IMetricExporter>[];
	private readonly _SpanLanes: ISpanLane[];
	private readonly _Timers: ITimer[] = [];
	private readonly _Started: bigint;
	private readonly _ExportCounts = new Map<string, number>();
	private readonly _Durations = new Map<TSignal, IHistogramCell>();
	private _Draining: ITimer | undefined;
	private _Shutdown: Promise<IFlushReport> | undefined;

	/**
	 * @throws {TelemetryError} without a service name, with a bad limit, or with span exporters and no
	 * random source
	 */
	public constructor(options: ITelemetryOptions) {
		const limits = ResolveLimits(options.limits);
		const spanExporters = options.spanExporters ?? [];
		this._Limits = limits;
		this._Clock = options.clock ?? SYSTEM_CLOCK;
		this._Started = ToNanos(this._Clock.Now());
		this._Resource = CreateResource(options.resource, limits);
		this._Drops = new DropCounters(options.onDiagnostic);
		this._Meters = { clock: this._Clock, drops: this._Drops, limits, stopped: false };
		this._Registry = new Registry(this._Meters);
		this._MetricLanes = (options.metricExporters ?? []).map((exporter, index) => ({ exporter, index, running: undefined }));
		this._SpanLanes = spanExporters.map((exporter, index) => ({
			exporter,
			index,
			running: undefined,
			queue: new BatchQueue<ISpanData>(limits.queueSize, limits.batchSize),
		}));
		let random = options.random;
		if (random === undefined) {
			if (spanExporters.length > 0) {
				random = ResolveRandom();
			} else {
				// Nothing is recorded without an exporter; ids need only be distinct.
				let counter = 0;
				try {
					random = ResolveRandom();
				} catch {
					random = (bytes) => {
						let rest = ++counter;
						for (let i = bytes.length - 1; i >= 0; i--, rest = Math.floor(rest / 256)) bytes[i] = rest % 256;
					};
				}
			}
		}
		this._Tracers = {
			resource: this._Resource,
			sampler: options.sampler ?? (spanExporters.length > 0 ? ParentBased(AlwaysOn) : AlwaysOff),
			clock: this._Clock,
			random,
			limits,
			drops: this._Drops,
			onEnd: (span) => this._Enqueue(span),
		};
		const { metricIntervalMs = 60_000, spanIntervalMs = 5_000 } = options;
		if (this._MetricLanes.length > 0 && metricIntervalMs > 0) {
			this._Timers.push(Every(metricIntervalMs, () => this._PushMetrics()));
		}
		if (this._SpanLanes.length > 0 && spanIntervalMs > 0) {
			this._Timers.push(Every(spanIntervalMs, () => this._PushSpans()));
		}
	}

	public Meter(scope: string): Meter {
		return new Meter(this._Registry, scope);
	}

	public Tracer(scope: string): Tracer {
		return new Tracer(this._Tracers, scope);
	}

	/** The current cumulative values, the library's own `pawells.telemetry.*` metrics included. */
	public Collect(): IMetricSnapshot {
		const families = [...this._Registry.Collect(), ...this._SelfMetrics()];
		families.sort((a, b) => (a.descriptor.name < b.descriptor.name ? -1 : a.descriptor.name > b.descriptor.name ? 1 : 0));
		return { resource: this._Resource, families };
	}

	public Diagnostics(): IDiagnostic[] {
		return this._Drops.Snapshot();
	}

	/**
	 * Exports the current metrics and every queued span. Never rejects. With `keepalive` every
	 * request is started before this returns, metrics first, within 60 KiB in total. That holds only
	 * for exporters that send synchronously: `OtlpExporter` needs `headers` that are not a promise.
	 */
	public ForceFlush(options: { timeoutMs?: number; keepalive?: boolean } = {}): Promise<IFlushReport> {
		if (this._Shutdown !== undefined) return this._Shutdown;
		return this._Flush(options.timeoutMs ?? FLUSH_TIMEOUT_MS, options.keepalive === true);
	}

	/** Stops the timers, flushes and shuts the exporters down, within the timeout. Later records are ignored. */
	public Shutdown(options: { timeoutMs?: number } = {}): Promise<IFlushReport> {
		if (this._Shutdown === undefined) {
			const timeoutMs = options.timeoutMs ?? SHUTDOWN_TIMEOUT_MS;
			for (const timer of this._Timers) timer.Cancel();
			this._Draining?.Cancel();
			this._Meters.stopped = true;
			const exporters = new Set([...this._MetricLanes, ...this._SpanLanes].map((lane) => lane.exporter));
			let closing: Promise<unknown> | undefined;
			// Both paths below end here, so each exporter is shut down once.
			const close = (): Promise<unknown> =>
				(closing ??= Promise.all(
					[...exporters].map(async (exporter) => {
						try {
							await exporter.Shutdown?.();
						} catch {
							// The other exporters still shut down.
						}
					}),
				));
			const flush = this._Flush(timeoutMs, false);
			this._Shutdown = Within(
				timeoutMs,
				flush.then(async (report) => {
					await close();
					return report;
				}),
				undefined,
			).then((report) => {
				if (report !== undefined) return report;
				// Retrying exporters must stop even when the flush did not finish.
				void close();
				return flush;
			});
		}
		return this._Shutdown;
	}

	private async _Flush(timeoutMs: number, keepalive: boolean): Promise<IFlushReport> {
		const context: IExportContext = keepalive ? { keepalive, timeoutMs, budget: { remaining: KEEPALIVE_BUDGET } } : { timeoutMs };
		const exports: { signal: TSignal; exporter: number; outcome: TExportOutcome }[] = [];
		const track = (signal: TSignal, exporter: number, work: Promise<TExportOutcome>): Promise<void> =>
			Within<TExportOutcome>(timeoutMs, work, 'timed_out').then((outcome) => {
				exports.push({ signal, exporter, outcome });
			});
		const pending: Promise<void>[] = [];
		const snapshot = this._MetricLanes.length > 0 ? this.Collect() : undefined;
		for (const lane of this._MetricLanes) {
			const send = (): Promise<TExportOutcome> =>
				this._Export('metrics', 1, () => lane.exporter.Export(snapshot as IMetricSnapshot, context), timeoutMs);
			const work = keepalive || lane.running === undefined ? send() : lane.running.then(send);
			lane.running = work;
			void work.then(() => this._Release(lane, work));
			pending.push(track('metrics', lane.index, work));
		}
		for (const lane of this._SpanLanes) {
			if (keepalive) {
				for (const batch of lane.queue.Drain()) {
					const work = this._Export('traces', batch.length, () => lane.exporter.Export(batch, context), timeoutMs);
					pending.push(track('traces', lane.index, work));
				}
			} else {
				pending.push(track('traces', lane.index, this._DrainLane(lane, context)));
			}
		}
		await Promise.all(pending);
		exports.sort((a, b) => a.signal.localeCompare(b.signal) || a.exporter - b.exporter);
		return { ok: exports.every((entry) => entry.outcome === 'ok'), exports };
	}

	private _Release(lane: ILane<unknown>, work: Promise<TExportOutcome>): void {
		if (lane.running === work) lane.running = undefined;
	}

	/** One export, bounded and accounted. Calls `run` synchronously and never rejects. */
	private _Export(
		signal: TSignal,
		items: number,
		run: () => Promise<IExportResult | void> | IExportResult | void,
		timeoutMs: number,
	): Promise<TExportOutcome> {
		const limit = Math.min(timeoutMs, this._Limits.exportTimeoutMs);
		const start = this._Clock.Monotonic();
		let result: Promise<IExportResult | void>;
		try {
			result = Promise.resolve(run());
		} catch (error) {
			result = Promise.reject(error);
		}
		const work = result.then(
			(value): TExportOutcome => {
				this._Drops.Record(signal, 'rejected', value?.rejected ?? 0);
				this._Drops.Record(signal, 'limits', value?.dropped ?? 0);
				return 'ok';
			},
			(error: unknown): TExportOutcome => {
				this._Drops.Record(signal, error instanceof ExportError ? error.Reason : 'export_failed', items);
				return 'failed';
			},
		);
		return Within<TExportOutcome>(limit, work, 'timed_out').then((outcome) => {
			if (outcome === 'timed_out') this._Drops.Record(signal, 'export_failed', items);
			const key = `${signal} ${outcome}`;
			this._ExportCounts.set(key, (this._ExportCounts.get(key) ?? 0) + 1);
			this._Time(signal, (this._Clock.Monotonic() - start) / 1000);
			return outcome;
		});
	}

	private _PushMetrics(): void {
		let snapshot: IMetricSnapshot | undefined;
		for (const lane of this._MetricLanes) {
			if (lane.running !== undefined) continue;
			snapshot ??= this.Collect();
			const current = snapshot;
			const limit = this._Limits.exportTimeoutMs;
			const work = this._Export('metrics', 1, () => lane.exporter.Export(current, { timeoutMs: limit }), limit);
			lane.running = work;
			void work.then(() => this._Release(lane, work));
		}
	}

	private _PushSpans(): void {
		for (const lane of this._SpanLanes) {
			if (lane.running === undefined) void this._DrainLane(lane, { timeoutMs: this._Limits.exportTimeoutMs });
		}
	}

	/** Sends the queued batches one after another, after whatever the lane is already sending. */
	private _DrainLane(lane: ISpanLane, context: IExportContext): Promise<TExportOutcome> {
		const before = lane.running;
		const work = (async (): Promise<TExportOutcome> => {
			let outcome: TExportOutcome = (await before) ?? 'ok';
			for (let batch = lane.queue.Take(); batch !== undefined; batch = lane.queue.Take()) {
				const items = batch;
				const sent = await this._Export(
					'traces',
					items.length,
					() => lane.exporter.Export(items, context),
					context.timeoutMs ?? this._Limits.exportTimeoutMs,
				);
				lane.queue.Done();
				if (sent !== 'ok') outcome = sent;
			}
			return outcome;
		})();
		lane.running = work;
		void work.then(() => this._Release(lane, work));
		return work;
	}

	private _Enqueue(span: ISpanData): void {
		if (this._Shutdown !== undefined) {
			this._Drops.Record('traces', 'rejected');
			return;
		}
		let full = false;
		for (const lane of this._SpanLanes) {
			if (!lane.queue.Push(span)) this._Drops.Record('traces', 'queue_full');
			full ||= lane.queue.Size >= this._Limits.batchSize;
		}
		// A full batch does not wait for the timer.
		if (full && this._Draining === undefined) {
			this._Draining = After(
				0,
				() => {
					this._Draining = undefined;
					this._PushSpans();
				},
				true,
			);
		}
	}

	private _Time(signal: TSignal, seconds: number): void {
		let cell = this._Durations.get(signal);
		if (cell === undefined) {
			const bucketCounts = new Array<number>(DEFAULT_BUCKETS.length + 1).fill(0);
			cell = { attributes: MakeAttributes([['signal', signal]]), start: this._Started, count: 0, sum: 0, bucketCounts };
			this._Durations.set(signal, cell);
		}
		Observe(cell, DEFAULT_BUCKETS, seconds);
	}

	private _SelfMetrics(): TMetricFamily[] {
		const time = ToNanos(this._Clock.Now());
		const point = (attributes: TAttributes, value: number): INumberPoint => ({
			attributes,
			startTimeUnixNano: this._Started,
			timeUnixNano: time,
			value,
		});
		const descriptor = <K extends TInstrumentKind>(
			name: string,
			kind: K,
			unit: string,
			labelNames: string[],
		): IDescriptor & { kind: K } => ({ name: SELF_PREFIX + name, kind, description: '', unit, labelNames });
		const families: TMetricFamily[] = [];
		const add = (family: TMetricFamily): void => {
			if (family.points.length > 0) families.push(family);
		};
		add({
			scope: SELF_SCOPE,
			descriptor: descriptor('records.dropped', 'counter', '', ['reason', 'signal']),
			points: this._Drops.Snapshot().map(({ signal, reason, count }) =>
				point(
					MakeAttributes([
						['reason', reason],
						['signal', signal],
					]),
					count,
				),
			),
		});
		add({
			scope: SELF_SCOPE,
			descriptor: descriptor('series.overflow', 'gauge', '', ['instrument']),
			points: this._Registry.Overflowed().map((name) => point(MakeAttributes([['instrument', name]]), 1)),
		});
		add({
			scope: SELF_SCOPE,
			descriptor: descriptor('exports', 'counter', '', ['outcome', 'signal']),
			points: [...this._ExportCounts.keys()].sort().map((key) => {
				const [signal, outcome] = key.split(' ') as [string, string];
				return point(
					MakeAttributes([
						['outcome', outcome],
						['signal', signal],
					]),
					this._ExportCounts.get(key) as number,
				);
			}),
		});
		add({
			scope: SELF_SCOPE,
			descriptor: { ...descriptor('export.duration', 'histogram', 's', ['signal']), buckets: DEFAULT_BUCKETS },
			points: [...this._Durations.values()].map((cell) => ({
				attributes: cell.attributes,
				startTimeUnixNano: cell.start,
				timeUnixNano: time,
				count: cell.count,
				sum: cell.sum,
				bounds: DEFAULT_BUCKETS,
				bucketCounts: [...cell.bucketCounts],
			})),
		});
		add({
			scope: SELF_SCOPE,
			descriptor: descriptor('queue.size', 'gauge', '', ['signal']),
			points:
				this._SpanLanes.length === 0
					? []
					: [point(MakeAttributes([['signal', 'traces']]), Math.max(...this._SpanLanes.map((lane) => lane.queue.Size)))],
		});
		return families;
	}
}
