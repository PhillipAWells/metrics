import { afterEach, describe, expect, it, vi } from 'vitest';

import { TelemetryError } from '../src/errors.js';
import { GenerateSpanId, GenerateTraceId, ResolveRandom } from '../src/ids.js';

afterEach(() => vi.unstubAllGlobals());

describe('ids', () => {
	it('uses the platform source', () => {
		const random = ResolveRandom();
		expect(GenerateTraceId(random)).toMatch(/^[0-9a-f]{32}$/);
		expect(GenerateSpanId(random)).toMatch(/^[0-9a-f]{16}$/);
	});

	it('never yields an all-zero id', () => {
		let calls = 0;
		expect(GenerateTraceId(() => calls++)).toBe(`${'0'.repeat(31)}1`);
		expect(calls).toBeGreaterThan(1);
		expect(GenerateSpanId(() => undefined)).toBe(`${'0'.repeat(15)}1`);
	});

	it('throws a clear error without a source', () => {
		vi.stubGlobal('crypto', undefined);
		expect(() => ResolveRandom()).toThrow(TelemetryError);
		expect(() => ResolveRandom()).toThrow('missing random');
	});
});
