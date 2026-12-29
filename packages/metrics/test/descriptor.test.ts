import { describe, expect, it } from 'vitest';

import { CreateDescriptor, DEFAULT_BUCKETS, SameDescriptor } from '../src/metrics/descriptor.js';
import { Vectors } from './helpers.js';

interface INames {
	instrumentNames: { valid: string[]; invalid: string[] };
	labelNames: { valid: string[]; invalid: string[] };
}

const { instrumentNames, labelNames } = Vectors<INames>('names');

describe('descriptor', () => {
	it('accepts and refuses instrument names', () => {
		for (const name of instrumentNames.valid) expect(CreateDescriptor('counter', name).name).toBe(name);
		for (const name of instrumentNames.invalid) expect(() => CreateDescriptor('counter', name)).toThrow('invalid name');
		expect(() => CreateDescriptor('counter', 'pawells.telemetry.x')).toThrow('invalid name');
	});

	it('accepts and refuses label names', () => {
		for (const label of labelNames.valid) expect(() => CreateDescriptor('gauge', 'g', { labelNames: [label] })).not.toThrow();
		for (const label of labelNames.invalid) {
			expect(() => CreateDescriptor('gauge', 'g', { labelNames: [label] })).toThrow('invalid label');
		}
		expect(() => CreateDescriptor('gauge', 'g', { labelNames: ['a', 'a'] })).toThrow('invalid label');
	});

	it('checks unit, description, label count and buckets', () => {
		expect(() => CreateDescriptor('gauge', 'g', { unit: 'a b' })).toThrow('invalid name');
		expect(() => CreateDescriptor('gauge', 'g', { description: 'x'.repeat(1025) })).toThrow('limit exceeded');
		expect(() => CreateDescriptor('gauge', 'g', { labelNames: Array.from({ length: 33 }, (_, i) => `l${i}`) })).toThrow('limit exceeded');
		for (const buckets of [[], [1, 1], [2, 1], [NaN], Array.from({ length: 513 }, (_, i) => i)]) {
			expect(() => CreateDescriptor('histogram', 'h', { buckets })).toThrow('invalid buckets');
		}
		expect(() => CreateDescriptor('gauge', 'g', { buckets: [1] })).toThrow('invalid buckets');
	});

	it('copies the options and compares definitions', () => {
		const options = { labelNames: ['b', 'a'] };
		const descriptor = CreateDescriptor('histogram', 'h', options);
		expect(options.labelNames).toEqual(['b', 'a']);
		expect(Object.isFrozen(options)).toBe(false);
		expect(descriptor).toMatchObject({ labelNames: ['a', 'b'], buckets: DEFAULT_BUCKETS });
		expect(SameDescriptor(descriptor, CreateDescriptor('histogram', 'h', options))).toBe(true);
		expect(SameDescriptor(descriptor, CreateDescriptor('histogram', 'h'))).toBe(false);
	});
});
