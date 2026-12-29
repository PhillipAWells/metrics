import { describe, expect, it } from 'vitest';

import { Extract, Inject } from '../src/propagation.js';
import { Vectors } from './helpers.js';

interface IVectors {
	valid: { name: string; traceparent: string; tracestate?: string; expected: Record<string, unknown> }[];
	rejected: { name: string; traceparent: string }[];
}

const { valid, rejected } = Vectors<IVectors>('traceparent');

describe('propagation', () => {
	it.each(valid)('$name', ({ traceparent, tracestate, expected }) => {
		const { tracestate: state, ...rest } = expected;
		const context = Extract({ traceparent, ...(tracestate === undefined ? {} : { tracestate }) });
		expect(context).toEqual({ ...rest, remote: true, ...(state === null ? {} : { traceState: state }) });
	});

	it.each(rejected)('rejects $name', ({ traceparent }) => expect(Extract({ traceparent })).toBeUndefined());

	it('round-trips through Headers and records', () => {
		const context = { traceId: 'a'.repeat(32), spanId: 'b'.repeat(16), sampled: true, remote: false, traceState: 'k=v' };
		const headers = new Headers();
		Inject(context, headers);
		expect(Extract(headers)).toEqual({ ...context, remote: true });
		const record: Record<string, string> = {};
		Inject({ ...context, sampled: false, traceState: 'broken' }, record);
		expect(record).toEqual({ traceparent: `00-${context.traceId}-${context.spanId}-00` });
	});

	it('never throws', () => {
		const hostile = {
			get: () => {
				throw new Error('no');
			},
			set: () => {
				throw new Error('no');
			},
		};
		expect(Extract(hostile)).toBeUndefined();
		expect(() => Inject({ traceId: 'a'.repeat(32), spanId: 'b'.repeat(16), sampled: true, remote: false }, hostile)).not.toThrow();
		expect(Extract(null as unknown as object)).toBeUndefined();
		expect(Extract({ traceparent: ['x'] })).toBeUndefined();
		const record = {};
		Inject({ traceId: '0'.repeat(32), spanId: 'b'.repeat(16), sampled: true, remote: false }, record);
		expect(record).toEqual({});
	});
});
