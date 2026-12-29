import type { TAttributes } from '../attributes.js';
import type { IExportContext, IExportResult } from '../export/types.js';
import type { IResource } from '../resource.js';
import type { IDescriptor } from './descriptor.js';

/** A sum or a gauge value. */
export interface INumberPoint {
	readonly attributes: TAttributes;
	readonly startTimeUnixNano: bigint;
	readonly timeUnixNano: bigint;
	readonly value: number;
}

export interface IHistogramPoint {
	readonly attributes: TAttributes;
	readonly startTimeUnixNano: bigint;
	readonly timeUnixNano: bigint;
	readonly count: number;
	readonly sum: number;
	/** Upper bounds, inclusive. */
	readonly bounds: readonly number[];
	/** One more entry than `bounds`. */
	readonly bucketCounts: readonly number[];
}

/** The series of one instrument; `descriptor.kind` says which point type it holds. */
export type TMetricFamily =
	| {
			readonly scope: string;
			readonly descriptor: IDescriptor & { readonly kind: 'histogram' };
			readonly points: readonly IHistogramPoint[];
	  }
	| {
			readonly scope: string;
			readonly descriptor: IDescriptor & { readonly kind: 'counter' | 'up_down_counter' | 'gauge' | 'observable_gauge' };
			readonly points: readonly INumberPoint[];
	  };

/** Cumulative values at one moment. Families are ordered by name, points by attributes. */
export interface IMetricSnapshot {
	readonly resource: IResource;
	readonly families: readonly TMetricFamily[];
}

export interface IMetricExporter {
	Export(snapshot: IMetricSnapshot, context?: IExportContext): Promise<IExportResult | void> | IExportResult | void;
	Shutdown?(): Promise<void> | void;
}
