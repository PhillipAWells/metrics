import { describe, expect, it } from 'vitest';

import { Double, PartialSuccess } from '../src/export/otlp-common.js';
import { EncodeMetrics } from '../src/export/otlp-metrics.js';
import { Snapshot, Vectors, type INeutralSnapshot } from './helpers.js';

const { cases } = Vectors<{ cases: { name: string; temporality: string; input: INeutralSnapshot; expected: unknown }[] }>('otlp-metrics');

describe('otlp metrics', () => {
	it.each(cases)('$name', ({ temporality, input, expected }) => {
		expect(EncodeMetrics(Snapshot(input), temporality === 'delta' ? 1 : 2)).toEqual(expected);
	});

	it('writes non-finite doubles as text', () => {
		expect([Double(NaN), Double(Infinity), Double(-Infinity), Double(1.5)]).toEqual(['NaN', 'Infinity', '-Infinity', 1.5]);
	});

	it('reads partial success and survives a malformed body', () => {
		const read = (body: string) => PartialSuccess(body, 'rejectedDataPoints');
		expect(read('{"partialSuccess":{"rejectedDataPoints":"3","errorMessage":"x"}}')).toBe(3);
		expect(read('{"partialSuccess":{"rejectedDataPoints":2}}')).toBe(2);
		for (const body of ['', 'null', '{', '{}', '{"partialSuccess":{"rejectedDataPoints":-1}}']) expect(read(body)).toBe(0);
	});
});
