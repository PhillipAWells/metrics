import { describe, expect, it } from 'vitest';

import { TranslateLabel, TranslateName } from '../src/prometheus-names.js';
import { PROMETHEUS_CONTENT_TYPE, RenderPrometheus } from '../src/prometheus.js';
import { Snapshot, Vectors, type INeutralSnapshot } from './helpers.js';

interface INames {
	prometheusNames: { name: string; unit: string; kind: Parameters<typeof TranslateName>[2]; family: string; sample: string }[];
	prometheusLabels: { input: string; expected: string | null }[];
}

const { prometheusNames, prometheusLabels } = Vectors<INames>('names');
const { cases } = Vectors<{ cases: { name: string; targetInfo: boolean; input: INeutralSnapshot; expected: string }[] }>('prometheus');
const point = { attributes: {}, startTimeUnixNano: '1', timeUnixNano: '2', value: 1 };
const family = (name: string, kind = 'gauge', description = '', points: object[] = [point]) =>
	({ scope: 's', name, kind, description, unit: '', points }) as INeutralSnapshot['families'][number];
const render = (...families: INeutralSnapshot['families']) => RenderPrometheus(Snapshot({ resource: { attributes: {} }, families }));

describe('prometheus', () => {
	it.each(cases)('$name', ({ input, targetInfo, expected }) => {
		expect(RenderPrometheus(Snapshot(input), { targetInfo })).toBe(expected);
	});

	it.each(prometheusNames)('$name $unit $kind', ({ name, unit, kind, family: expected, sample }) => {
		expect(TranslateName(name, unit, kind)).toEqual({ family: expected, sample });
	});

	it.each(prometheusLabels)('label $input', ({ input, expected }) => expect(TranslateLabel(input) ?? null).toBe(expected));

	it('cannot be made to forge a line', () => {
		const attributes = { k: 'a"}\nforged 1\r\n\\' };
		const text = render(family('m', 'gauge', 'help\nforged 2', [{ ...point, attributes }]));
		expect(text).toBe('# HELP m help\\nforged 2\n# TYPE m gauge\nm{k="a\\"}\\nforged 1\\r\\n\\\\"} 1\n');
	});

	it('leaves out what does not translate or collides', () => {
		expect(render(family('a.b'), family('a_b'), family('x'.repeat(256)), family('empty', 'gauge', '', []))).toBe(
			'# TYPE a_b gauge\na_b 1\n',
		);
		const twice = family('m', 'gauge', '', [
			{ ...point, attributes: { 'a.b': 'x', a_b: 'y', le: 'z', list: ['p', 'q'], n: -0, big: 1e21, yes: true } },
			{ ...point, attributes: { a_b: 'x', big: 1e21, list: ['p', 'q'], n: -0, yes: true } },
		]);
		expect(render(twice)).toBe('# TYPE m gauge\nm{a_b="x",big="1e21",list="p,q",n="-0",yes="true"} 1\n');
		expect(PROMETHEUS_CONTENT_TYPE).toContain('version=0.0.4');
	});
});
