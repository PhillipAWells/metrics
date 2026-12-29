import { describe, expect, it } from 'vitest';

import { DEFAULT_LIMITS } from '../src/attributes.js';
import { DropCounters } from '../src/diagnostics.js';
import { AlwaysOff, AlwaysOn, ParentBased, type ISampler } from '../src/sampling.js';
import type { ISpanData } from '../src/trace/span.js';
import { Tracer } from '../src/trace/tracer.js';
import { CountingRandom, ManualClock, RESOURCE } from './helpers.js';

function Setup(sampler: ISampler): { tracer: Tracer; ended: ISpanData[]; drops: DropCounters } {
	const ended: ISpanData[] = [];
	const drops = new DropCounters();
	const tracer = new Tracer(
		{
			resource: RESOURCE,
			sampler,
			clock: new ManualClock(),
			random: CountingRandom(),
			limits: DEFAULT_LIMITS,
			drops,
			onEnd: (span) => ended.push(span),
		},
		'scope',
	);
	return { tracer, ended, drops };
}

describe('tracer', () => {
	it('passes the trace on to children', () => {
		const { tracer, ended } = Setup(ParentBased(AlwaysOn));
		const parent = tracer.StartSpan('parent');
		const child = tracer.StartSpan('child', { parent: { ...parent.Context(), traceState: 'k=v' }, kind: 'server' });
		child.End();
		expect(child.Context().traceId).toBe(parent.Context().traceId);
		expect(child.Context().spanId).not.toBe(parent.Context().spanId);
		expect(ended[0]).toMatchObject({ parentSpanId: parent.Context().spanId, kind: 'server', context: { traceState: 'k=v' } });
	});

	it('does not record unsampled spans but still propagates', () => {
		const { tracer, ended } = Setup(AlwaysOff);
		const span = tracer.StartSpan('n');
		span.End();
		expect(span.IsRecording()).toBe(false);
		expect(span.Context()).toMatchObject({ sampled: false, traceId: expect.stringMatching(/^[0-9a-f]{32}$/) });
		expect(ended).toEqual([]);
	});

	it('contains a throwing sampler', () => {
		const { tracer, drops } = Setup({
			ShouldSample: () => {
				throw new Error('sampler');
			},
		});
		expect(tracer.StartSpan('n').IsRecording()).toBe(false);
		expect(drops.Snapshot()).toEqual([{ signal: 'traces', reason: 'rejected', count: 1 }]);
	});
});
