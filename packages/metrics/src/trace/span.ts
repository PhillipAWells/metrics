import {
	IsValidKey,
	MakeAttributes,
	NormalizeAttributes,
	SanitizeText,
	SanitizeValue,
	type ILimits,
	type TAttributes,
	type TAttributeValue,
} from '../attributes.js';
import { ToNanos, type IClock } from '../clock.js';
import { IsValidSpanContext, type ISpanContext } from '../context.js';
import type { IExportContext, IExportResult } from '../export/types.js';
import { RedactText } from '../redaction.js';
import type { IResource } from '../resource.js';
import type { TSpanKind } from '../sampling.js';

export type TStatusCode = 'unset' | 'ok' | 'error';

export interface ISpanStatus {
	readonly code: TStatusCode;
	readonly message?: string;
}

export interface ISpanEvent {
	readonly timeUnixNano: bigint;
	readonly name: string;
	readonly attributes: TAttributes;
	readonly droppedAttributesCount: number;
}

export interface ISpanLink {
	readonly context: ISpanContext;
	readonly attributes: TAttributes;
	readonly droppedAttributesCount: number;
}

/** A finished span as exporters receive it. */
export interface ISpanData {
	readonly scope: string;
	readonly resource: IResource;
	readonly context: ISpanContext;
	readonly parentSpanId?: string;
	readonly name: string;
	readonly kind: TSpanKind;
	readonly startTimeUnixNano: bigint;
	readonly endTimeUnixNano: bigint;
	readonly attributes: TAttributes;
	readonly droppedAttributesCount: number;
	readonly events: readonly ISpanEvent[];
	readonly droppedEventsCount: number;
	readonly links: readonly ISpanLink[];
	readonly droppedLinksCount: number;
	readonly status: ISpanStatus;
}

export interface ISpanExporter {
	Export(spans: readonly ISpanData[], context?: IExportContext): Promise<IExportResult | void> | IExportResult | void;
	Shutdown?(): Promise<void> | void;
}

export interface ISpan {
	SetAttribute(key: string, value: TAttributeValue): void;
	AddEvent(name: string, attributes?: TAttributes): void;
	/** Adds an `exception` event; it does not change the status. */
	RecordError(error: unknown): void;
	/** `ok` is final. */
	SetStatus(code: TStatusCode, message?: string): void;
	Context(): ISpanContext;
	IsRecording(): boolean;
	/** Later calls do nothing. */
	End(): void;
}

/** A span that is not sampled: it only carries its context. */
export class NonRecordingSpan implements ISpan {
	private readonly _Context: ISpanContext;

	public constructor(context: ISpanContext) {
		this._Context = context;
	}

	public SetAttribute(): void {}
	public AddEvent(): void {}
	public RecordError(): void {}
	public SetStatus(): void {}
	public End(): void {}

	public Context(): ISpanContext {
		return this._Context;
	}

	public IsRecording(): boolean {
		return false;
	}
}

export interface ISpanStart {
	scope: string;
	resource: IResource;
	context: ISpanContext;
	parentSpanId: string | undefined;
	name: string;
	kind: TSpanKind;
	attributes: unknown;
	links: readonly { context: ISpanContext; attributes?: TAttributes }[];
	clock: IClock;
	limits: Readonly<ILimits>;
	onEnd: (span: ISpanData, dropped: number) => void;
}

/** The redacted, bounded form of a span or event name. */
export function SpanName(name: unknown, limits: Readonly<ILimits>): string {
	return SanitizeText(RedactText(String(name)), limits.maxValueBytes).text;
}

const ERROR_DEPTH = 5;

/** Message and causes of an error, without stack traces. */
function ErrorText(error: unknown): string {
	const parts: string[] = [];
	let current: unknown = error;
	for (let depth = 0; depth < ERROR_DEPTH && current !== undefined && current !== null; depth++) {
		parts.push(current instanceof Error ? current.message : typeof current === 'object' ? 'non-error object' : String(current));
		current = current instanceof Error ? current.cause : undefined;
	}
	return parts.join(': ');
}

export class RecordingSpan implements ISpan {
	private readonly _Start: ISpanStart;
	private readonly _Name: string;
	private readonly _StartMs: number;
	private readonly _StartMonotonic: number;
	private readonly _Attributes: Map<string, TAttributeValue>;
	private readonly _Events: ISpanEvent[] = [];
	private readonly _Links: ISpanLink[] = [];
	private _DroppedAttributes: number;
	private _DroppedEvents = 0;
	private _DroppedLinks = 0;
	private _Status: ISpanStatus = { code: 'unset' };
	private _Ended = false;

	public constructor(start: ISpanStart) {
		this._Start = start;
		this._Name = SpanName(start.name, start.limits);
		this._StartMs = start.clock.Now();
		this._StartMonotonic = start.clock.Monotonic();
		const initial = NormalizeAttributes(start.attributes, start.limits);
		this._Attributes = new Map(Object.entries(initial.attributes));
		this._DroppedAttributes = initial.dropped;
		for (const link of start.links) {
			if (this._Links.length >= start.limits.maxLinksPerSpan || !IsValidSpanContext(link?.context)) {
				this._DroppedLinks++;
				continue;
			}
			const { attributes, dropped } = NormalizeAttributes(link.attributes, start.limits, start.limits.maxAttributesPerEvent);
			this._Links.push({ context: link.context, attributes, droppedAttributesCount: dropped });
		}
	}

	public SetAttribute(key: string, value: TAttributeValue): void {
		if (this._Ended) return;
		try {
			const { limits } = this._Start;
			const room = this._Attributes.has(key) || this._Attributes.size < limits.maxAttributes;
			const clean = room && IsValidKey(key, limits) ? SanitizeValue(key, value, limits) : undefined;
			if (clean === undefined) this._DroppedAttributes++;
			else this._Attributes.set(key, clean);
		} catch {
			this._DroppedAttributes++;
		}
	}

	public AddEvent(name: string, attributes?: TAttributes): void {
		if (this._Ended) return;
		const { limits, clock } = this._Start;
		if (this._Events.length >= limits.maxEventsPerSpan) {
			this._DroppedEvents++;
			return;
		}
		try {
			const clean = NormalizeAttributes(attributes, limits, limits.maxAttributesPerEvent);
			this._Events.push({
				timeUnixNano: ToNanos(clock.Now()),
				name: SpanName(name, limits),
				attributes: clean.attributes,
				droppedAttributesCount: clean.dropped,
			});
		} catch {
			this._DroppedEvents++;
		}
	}

	public RecordError(error: unknown): void {
		try {
			this.AddEvent('exception', {
				'exception.type': error instanceof Error ? error.name : typeof error,
				'exception.message': ErrorText(error),
			});
		} catch {
			this._DroppedEvents++;
		}
	}

	public SetStatus(code: TStatusCode, message?: string): void {
		if (this._Ended || this._Status.code === 'ok' || (code !== 'ok' && code !== 'error')) return;
		this._Status = code === 'error' && message !== undefined ? { code, message: SpanName(message, this._Start.limits) } : { code };
	}

	public Context(): ISpanContext {
		return this._Start.context;
	}

	public IsRecording(): boolean {
		return !this._Ended;
	}

	public End(): void {
		if (this._Ended) return;
		this._Ended = true;
		const { clock, scope, resource, context, parentSpanId, kind, onEnd } = this._Start;
		const elapsed = Math.max(0, clock.Monotonic() - this._StartMonotonic);
		const start = ToNanos(this._StartMs);
		onEnd(
			{
				scope,
				resource,
				context,
				...(parentSpanId === undefined ? {} : { parentSpanId }),
				name: this._Name,
				kind,
				startTimeUnixNano: start,
				endTimeUnixNano: start + ToNanos(elapsed),
				attributes: MakeAttributes(this._Attributes),
				droppedAttributesCount: this._DroppedAttributes,
				events: this._Events,
				droppedEventsCount: this._DroppedEvents,
				links: this._Links,
				droppedLinksCount: this._DroppedLinks,
				status: this._Status,
			},
			this._DroppedAttributes + this._DroppedEvents + this._DroppedLinks,
		);
	}
}
