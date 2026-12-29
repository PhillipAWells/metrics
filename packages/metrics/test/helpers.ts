import { readFileSync } from 'node:fs';

import { CreateResource, type IResource } from '../src/resource.js';
import { MakeAttributes, type TAttributes, type TAttributeValue } from '../src/attributes.js';
import type { IClock } from '../src/clock.js';
import { DropCounters } from '../src/diagnostics.js';
import type { IMetricSnapshot, TMetricFamily } from '../src/metrics/snapshot.js';
import type { IFetchInit, IFetchResponse, TFetch } from '../src/platform.js';

/** A shared vector file. */
export function Vectors<T>(name: string): T {
	return JSON.parse(readFileSync(new URL(`../../../testdata/vectors/${name}.json`, import.meta.url), 'utf8')) as T;
}

export class ManualClock implements IClock {
	public Ms = 1_700_000_000_000;
	public Now(): number {
		return this.Ms;
	}
	public Monotonic(): number {
		return this.Ms;
	}
}

/** Deterministic, never zero. */
export function CountingRandom(): (bytes: Uint8Array) => void {
	let n = 0;
	return (bytes) => bytes.fill((++n % 255) + 1);
}

export function Response(status: number, body = '', headers: Record<string, string> = {}): IFetchResponse {
	return { status, headers: { get: (name) => headers[name] ?? null }, text: async () => body };
}

export interface ICall {
	url: string;
	init: IFetchInit;
}

/** Records calls and answers from the list, then with 200. */
export function FakeFetch(...replies: (IFetchResponse | Error)[]): TFetch & { calls: ICall[] } {
	const calls: ICall[] = [];
	const fetch = async (url: string, init: IFetchInit): Promise<IFetchResponse> => {
		calls.push({ url, init });
		const reply = replies.shift() ?? Response(200);
		if (reply instanceof Error) throw reply;
		return reply;
	};
	return Object.assign(fetch, { calls });
}

export const CORE = (): { clock: ManualClock; drops: DropCounters } => ({ clock: new ManualClock(), drops: new DropCounters() });

interface INeutralPoint {
	attributes: Record<string, TAttributeValue>;
	startTimeUnixNano: string;
	timeUnixNano: string;
	value?: number | string;
	count?: number;
	sum?: number;
	bounds?: number[];
	bucketCounts?: number[];
}

export interface INeutralSnapshot {
	resource: { attributes: Record<string, TAttributeValue> };
	families: { scope: string; name: string; kind: string; description: string; unit: string; points: INeutralPoint[] }[];
}

export const Attributes = (record: Record<string, TAttributeValue>): TAttributes => MakeAttributes(Object.entries(record));

export function Resource(record: Record<string, TAttributeValue>): IResource {
	return { attributes: Attributes(record) };
}

export const RESOURCE = CreateResource({ serviceName: 'checkout' });

const SPECIAL: Record<string, number> = { NaN: NaN, '+Inf': Infinity, '-Inf': -Infinity };

export function Snapshot(input: INeutralSnapshot): IMetricSnapshot {
	return {
		resource: Resource(input.resource.attributes),
		families: input.families.map(
			({ scope, points, ...descriptor }) =>
				({
					scope,
					descriptor: { ...descriptor, labelNames: [] },
					points: points.map(({ attributes, startTimeUnixNano, timeUnixNano, value, ...rest }) => ({
						...rest,
						...(value === undefined ? {} : { value: typeof value === 'string' ? SPECIAL[value] : value }),
						attributes: Attributes(attributes),
						startTimeUnixNano: BigInt(startTimeUnixNano),
						timeUnixNano: BigInt(timeUnixNano),
					})),
				}) as unknown as TMetricFamily,
		),
	};
}
