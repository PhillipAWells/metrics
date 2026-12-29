import { describe, expect, it } from 'vitest';

import { DEFAULT_LIMITS, NormalizeAttributes, Truncate, Utf8Length } from '../src/attributes.js';

describe('attributes', () => {
	it('keeps the types and sorts the keys', () => {
		const { attributes, dropped, truncated } = NormalizeAttributes({ b: 2, a: 'x', c: true, d: ['y'], e: 2n, skip: undefined });
		expect({ ...attributes }).toEqual({ a: 'x', b: 2, c: true, d: ['y'], e: '2' });
		expect([dropped, truncated]).toEqual([0, 0]);
	});

	it('turns non-finite numbers into strings and escapes control characters', () => {
		const { attributes } = NormalizeAttributes({ a: NaN, b: Infinity, c: -Infinity, d: 'l1\nl2\u0001' });
		expect({ ...attributes }).toEqual({ a: 'NaN', b: '+Inf', c: '-Inf', d: 'l1\\nl2\\u{1}' });
	});

	it('truncates at a character boundary', () => {
		const { attributes, truncated } = NormalizeAttributes({ long: '€'.repeat(2000), list: Array(70).fill('a') });
		const long = attributes.long as string;
		expect(Utf8Length(long)).toBeLessThanOrEqual(1024);
		expect(long).toMatch(/^€+\.\.\.$/);
		expect(attributes.list).toHaveLength(64);
		expect(truncated).toBe(2);
		expect(Truncate('😀😀', 5)).toBe('...');
		expect(Truncate('abcdef', 2)).toBe('ab');
		expect(Utf8Length('aé€😀')).toBe(10);
	});

	it('drops bad keys, bad types and the excess', () => {
		const input = { '': 1, 'a\nb': 1, ['k'.repeat(257)]: 1, fn: () => 1, object: {} };
		expect(NormalizeAttributes(input).dropped).toBe(5);
		const many = Object.fromEntries(Array.from({ length: 130 }, (_, i) => [`k${String(i).padStart(3, '0')}`, i]));
		const { attributes, dropped } = NormalizeAttributes(many);
		expect(Object.keys(attributes)).toHaveLength(DEFAULT_LIMITS.maxAttributes);
		expect(attributes.k129).toBeUndefined();
		expect(dropped).toBe(2);
	});

	it('is safe against prototype keys and throwing getters', () => {
		const { attributes } = NormalizeAttributes(JSON.parse('{"__proto__":"a","constructor":"b"}'));
		expect(Object.getPrototypeOf(attributes)).toBeNull();
		expect(Object.keys(attributes)).toEqual(['__proto__', 'constructor']);
		expect(Object.prototype).not.toHaveProperty('a');
		const hostile = {
			get a(): string {
				throw new Error('no');
			},
		};
		expect(NormalizeAttributes(hostile).dropped).toBe(1);
		expect(NormalizeAttributes(null).dropped).toBe(0);
	});
});
