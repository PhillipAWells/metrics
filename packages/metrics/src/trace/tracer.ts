import { NormalizeAttributes, type ILimits, type TAttributes } from '../attributes.js';
import type { IClock } from '../clock.js';
import { IsValidSpanContext, type ISpanContext } from '../context.js';
import type { DropCounters } from '../diagnostics.js';
import { GenerateSpanId, GenerateTraceId, type TRandomSource } from '../ids.js';
import type { IResource } from '../resource.js';
import type { ISampler, TSpanKind } from '../sampling.js';
import { NonRecordingSpan, RecordingSpan, type ISpan, type ISpanData } from './span.js';

export interface ISpanOptions {
	kind?: TSpanKind;
	/** There is no ambient context: without this the span starts a new trace. */
	parent?: ISpanContext;
	attributes?: TAttributes;
	links?: readonly { context: ISpanContext; attributes?: TAttributes }[];
}

/** What the tracers of one `Telemetry` share. */
export interface ITracerCore {
	readonly resource: IResource;
	readonly sampler: ISampler;
	readonly clock: IClock;
	readonly random: TRandomSource;
	readonly limits: Readonly<ILimits>;
	readonly drops: DropCounters;
	readonly onEnd: (span: ISpanData) => void;
}

export class Tracer {
	private readonly _Core: ITracerCore;
	private readonly _Scope: string;

	public constructor(core: ITracerCore, scope: string) {
		this._Core = core;
		this._Scope = String(scope);
	}

	/** Never throws. */
	public StartSpan(name: string, options: ISpanOptions = {}): ISpan {
		const core = this._Core;
		try {
			const parent = IsValidSpanContext(options.parent) ? options.parent : undefined;
			const traceId = parent?.traceId ?? GenerateTraceId(core.random);
			const kind = options.kind ?? 'internal';
			const attributes = NormalizeAttributes(options.attributes, core.limits).attributes;
			const sampled = core.sampler.ShouldSample(parent, traceId, name, kind, attributes) === true;
			const context: ISpanContext = Object.freeze({
				traceId,
				spanId: GenerateSpanId(core.random),
				sampled,
				remote: false,
				...(parent?.traceState === undefined ? {} : { traceState: parent.traceState }),
			});
			if (!sampled) return new NonRecordingSpan(context);
			return new RecordingSpan({
				scope: this._Scope,
				resource: core.resource,
				context,
				parentSpanId: parent?.spanId,
				name,
				kind,
				attributes: options.attributes,
				links: options.links ?? [],
				clock: core.clock,
				limits: core.limits,
				onEnd: (span, dropped) => {
					core.drops.Record('traces', 'limits', dropped);
					core.onEnd(span);
				},
			});
		} catch {
			// A throwing sampler or random source costs this span, not the caller.
			core.drops.Record('traces', 'rejected');
			return new NonRecordingSpan({ traceId: '0'.repeat(32), spanId: '0'.repeat(16), sampled: false, remote: false });
		}
	}
}
