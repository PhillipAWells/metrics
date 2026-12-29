import { describe, expect, it } from 'vitest';

import { AlwaysOff, AlwaysOn, ParentBased, TraceIdRatio, type ISampler } from '../src/sampling.js';
import { Vectors } from './helpers.js';

const { ratios, cases } = Vectors<{ ratios: number[]; cases: { traceId: string; decisions: boolean[] }[] }>('sampling');
const sample = (sampler: ISampler, traceId = 'f'.repeat(32), sampled?: boolean, remote = false): boolean => {
	const parent = sampled === undefined ? undefined : { traceId, spanId: '1'.repeat(16), sampled, remote };
	return sampler.ShouldSample(parent, traceId, 'n', 'internal', {});
};

describe('sampling', () => {
	it.each(cases)('$traceId', ({ traceId, decisions }) => {
		expect(ratios.map((ratio) => sample(TraceIdRatio(ratio), traceId))).toEqual(decisions);
	});

	it('rejects ratios outside 0..1', () => {
		for (const ratio of [-0.1, 1.1, NaN, Infinity]) expect(() => TraceIdRatio(ratio)).toThrow('invalid config');
	});

	it('follows a parent', () => {
		expect([sample(AlwaysOn), sample(AlwaysOff)]).toEqual([true, false]);
		expect(sample(ParentBased(AlwaysOff), undefined, true)).toBe(true);
		expect(sample(ParentBased(AlwaysOn), undefined, false)).toBe(false);
		expect(sample(ParentBased(AlwaysOff), undefined, true, true)).toBe(false);
		expect(sample(ParentBased(AlwaysOff, { trustRemote: true }), undefined, true, true)).toBe(true);
		expect(sample(ParentBased(AlwaysOn))).toBe(true);
	});
});
