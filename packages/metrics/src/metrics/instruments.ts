import { DEFAULT_LIMITS, SanitizeValue, type ILimits, type TAttributeValue } from '../attributes.js';
import { ToNanos, type IClock } from '../clock.js';
import type { DropCounters, TDropReason } from '../diagnostics.js';
import { TelemetryError } from '../errors.js';
import { Observe, SeriesMap, type ICell, type IHistogramCell, type IValueCell, type TLabelEntry } from './aggregation.js';
import { CreateDescriptor, SameDescriptor, type IDescriptor, type IInstrumentOptions, type TInstrumentKind } from './descriptor.js';
import type { IHistogramPoint, INumberPoint, TMetricFamily } from './snapshot.js';

/** Label values of one record. */
export type TLabels = Readonly<Record<string, string | number | boolean>>;

/** Passed to an observable callback; each call reports one series. */
export type TObserve = (value: number, labels?: TLabels) => void;

export interface ICounter {
	/** Adds a finite, non-negative amount. */
	Add(value: number, labels?: TLabels): void;
}

export interface IUpDownCounter {
	/** Adds a finite amount of either sign. */
	Add(value: number, labels?: TLabels): void;
}

export interface IGauge {
	/** Sets the last value. */
	Set(value: number, labels?: TLabels): void;
}

export interface IHistogram {
	Record(value: number, labels?: TLabels): void;
}

/** Its callback runs at each collection. */
export interface IObservableGauge {
	readonly Name: string;
}

/** What the instruments of one `Telemetry` share. */
export interface IMeterCore {
	readonly clock: IClock;
	readonly drops: DropCounters;
	readonly limits: Readonly<ILimits>;
	/** True after shutdown: records are ignored. */
	stopped: boolean;
}

class Instrument implements ICounter, IGauge, IHistogram, IObservableGauge {
	public readonly Scope: string;
	public readonly Descriptor: IDescriptor;
	public readonly Series: SeriesMap<IValueCell | IHistogramCell>;
	private readonly _Core: IMeterCore;
	private readonly _Callback: ((observe: TObserve) => void) | undefined;
	private readonly _Declared: ReadonlySet<string>;

	public constructor(
		core: IMeterCore,
		scope: string,
		descriptor: IDescriptor,
		seriesLimit: number,
		callback?: (observe: TObserve) => void,
	) {
		this._Core = core;
		this.Scope = scope;
		this.Descriptor = descriptor;
		this._Callback = callback;
		this._Declared = new Set(descriptor.labelNames);
		const buckets = descriptor.buckets;
		this.Series = new SeriesMap(seriesLimit, (attributes) => {
			const start = ToNanos(core.clock.Now());
			return buckets === undefined
				? { attributes, start, value: 0 }
				: { attributes, start, count: 0, sum: 0, bucketCounts: new Array<number>(buckets.length + 1).fill(0) };
		});
	}

	public get Name(): string {
		return this.Descriptor.name;
	}

	public Add(value: number, labels?: TLabels): void {
		this._Update(value, labels, (cell) => ((cell as IValueCell).value += value), this.Descriptor.kind === 'counter' ? 0 : -Infinity);
	}

	public Set(value: number, labels?: TLabels): void {
		this._Update(value, labels, (cell) => ((cell as IValueCell).value = value), -Infinity);
	}

	public Record(value: number, labels?: TLabels): void {
		if (this._Core.stopped) return;
		if (typeof value !== 'number') return this._Drop('invalid_value');
		try {
			Observe(this._Cell(labels) as IHistogramCell, this.Descriptor.buckets as readonly number[], value);
		} catch {
			this._Drop('invalid_value');
		}
	}

	/** Runs the callback and evicts the series it no longer reports. */
	public Observe(): void {
		if (this._Callback === undefined) return;
		const seen = new globalThis.Set<ICell>();
		let open = true;
		try {
			const result: unknown = this._Callback((value, labels) => {
				if (!open) return;
				if (!Number.isFinite(value)) return this._Drop('invalid_value');
				const cell = this._Cell(labels) as IValueCell;
				cell.value = value;
				seen.add(cell);
			});
			// An async callback reports too late; its rejection must still be handled.
			(result as Partial<Promise<void>> | undefined)?.then?.(undefined, () => this._Drop('callback_error'));
			this.Series.Retain((cell) => seen.has(cell));
		} catch {
			this._Drop('callback_error');
		} finally {
			open = false;
		}
	}

	private _Update(value: number, labels: TLabels | undefined, apply: (cell: ICell) => void, minimum: number): void {
		if (this._Core.stopped) return;
		try {
			if (!Number.isFinite(value) || value < minimum) return this._Drop('invalid_value');
			apply(this._Cell(labels));
		} catch {
			this._Drop('invalid_value');
		}
	}

	private _Drop(reason: TDropReason, count = 1): void {
		this._Core.drops.Record('metrics', reason, count);
	}

	/** The series of the declared labels present; other labels are dropped and counted. */
	private _Cell(labels: TLabels | undefined): IValueCell | IHistogramCell {
		const entries: TLabelEntry[] = [];
		let used = 0;
		for (const name of this.Descriptor.labelNames) {
			if (labels === undefined || !Object.prototype.hasOwnProperty.call(labels, name)) continue;
			used++;
			const value: TAttributeValue | undefined = SanitizeValue(name, labels[name], this._Core.limits, () => this._Drop('limits'));
			if (value === undefined) this._Drop('invalid_value');
			else entries.push([name, value]);
		}
		if (labels !== undefined) {
			const keys = Object.keys(labels);
			if (keys.length > used) this._Drop('unknown_label', keys.filter((key) => !this._Declared.has(key)).length);
		}
		const { cell, folded } = this.Series.Resolve(entries);
		if (folded) this._Drop('cardinality');
		return cell;
	}
}

/** The instruments of one `Telemetry`, keyed by name. */
export class Registry {
	private readonly _Instruments = new Map<string, Instrument>();
	public readonly Core: IMeterCore;

	public constructor(core: IMeterCore) {
		this.Core = core;
	}

	public Register(
		scope: string,
		kind: TInstrumentKind,
		name: string,
		options: IInstrumentOptions = {},
		callback?: (observe: TObserve) => void,
	): Instrument {
		const descriptor = CreateDescriptor(kind, name, options);
		const existing = this._Instruments.get(descriptor.name);
		if (existing !== undefined) {
			if (!SameDescriptor(existing.Descriptor, descriptor)) throw new TelemetryError('conflicting_descriptor');
			return existing;
		}
		const limit = options.seriesLimit ?? this.Core.limits.maxSeriesPerInstrument;
		if (!Number.isInteger(limit) || limit < 1) throw new TelemetryError('invalid_config');
		if (this._Instruments.size >= this.Core.limits.maxInstruments) {
			this.Core.drops.Record('metrics', 'limits');
			throw new TelemetryError('limit_exceeded');
		}
		const instrument = new Instrument(this.Core, scope, descriptor, limit, callback);
		this._Instruments.set(descriptor.name, instrument);
		return instrument;
	}

	/** The names of the instruments that have folded series. */
	public Overflowed(): string[] {
		return [...this._Instruments.keys()].sort().filter((name) => this._Instruments.get(name)?.Series.Overflowed);
	}

	/** Runs the observable callbacks and copies every series, families in name order. */
	public Collect(): TMetricFamily[] {
		const time = ToNanos(this.Core.clock.Now());
		const families: TMetricFamily[] = [];
		for (const name of [...this._Instruments.keys()].sort()) {
			const instrument = this._Instruments.get(name) as Instrument;
			instrument.Observe();
			const { Scope: scope, Descriptor: descriptor } = instrument;
			const points = instrument.Series.Cells().map((cell): INumberPoint | IHistogramPoint => {
				const base = { attributes: cell.attributes, startTimeUnixNano: cell.start, timeUnixNano: time };
				return 'value' in cell
					? { ...base, value: cell.value }
					: {
							...base,
							count: cell.count,
							sum: cell.sum,
							bounds: descriptor.buckets as readonly number[],
							bucketCounts: [...cell.bucketCounts],
						};
			});
			if (points.length > 0) families.push({ scope, descriptor, points } as TMetricFamily);
		}
		return families;
	}
}

/**
 * Creates instruments of one scope. Asking again with the same definition returns the same
 * instrument. Creation throws `TelemetryError`; recording never does.
 */
export class Meter {
	private readonly _Registry: Registry;
	private readonly _Scope: string;

	public constructor(registry: Registry, scope: string) {
		this._Registry = registry;
		this._Scope = SanitizeValue('scope', String(scope), DEFAULT_LIMITS) as string;
	}

	public Counter(name: string, options?: IInstrumentOptions): ICounter {
		return this._Registry.Register(this._Scope, 'counter', name, options);
	}

	public UpDownCounter(name: string, options?: IInstrumentOptions): IUpDownCounter {
		return this._Registry.Register(this._Scope, 'up_down_counter', name, options);
	}

	public Gauge(name: string, options?: IInstrumentOptions): IGauge {
		return this._Registry.Register(this._Scope, 'gauge', name, options);
	}

	public Histogram(name: string, options?: IInstrumentOptions): IHistogram {
		return this._Registry.Register(this._Scope, 'histogram', name, options);
	}

	public ObservableGauge(name: string, callback: (observe: TObserve) => void, options?: IInstrumentOptions): IObservableGauge {
		return this._Registry.Register(this._Scope, 'observable_gauge', name, options, callback);
	}
}
