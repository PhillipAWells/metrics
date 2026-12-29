/** The name translation of the Prometheus renderer. */
import type { TInstrumentKind } from './metrics/descriptor.js';
import { UNITS } from './units.js';

const MAX_NAME_LENGTH = 255;

function Sanitize(input: string): string {
	const out = input.replace(/[^a-zA-Z0-9_:]/gu, '_');
	return /^\d/.test(out) ? `_${out}` : out;
}

function UnitWord(unit: string, plural: boolean): string {
	const trimmed = unit.trim();
	if (trimmed === '1') return '';
	const known = UNITS.get(trimmed);
	return known === undefined ? Sanitize(trimmed).replace(/^_+|(?<!_)_+$/g, '') : plural ? known.plural : known.singular;
}

function UnitSuffix(unit: string, gauge: boolean): string {
	let depth = 0;
	let stripped = '';
	for (const c of unit) {
		if (c === '{') depth++;
		else if (c === '}' && depth > 0) depth--;
		else if (depth === 0) stripped += c;
	}
	const slash = stripped.indexOf('/');
	const numerator = slash < 0 ? stripped : stripped.slice(0, slash);
	const top = slash < 0 && gauge && numerator.trim() === '1' ? 'ratio' : UnitWord(numerator, true);
	const bottom = slash < 0 ? '' : UnitWord(stripped.slice(slash + 1), false);
	return [top, ...(bottom === '' ? [] : ['per', bottom])].filter((part) => part !== '').join('_');
}

/** The names an instrument is exposed under, or `undefined` when the sample name is too long. */
export function TranslateName(
	name: string,
	unit: string,
	kind: TInstrumentKind | 'observable_counter',
): { family: string; sample: string } | undefined {
	const monotonic = kind === 'counter' || kind === 'observable_counter';
	let family = Sanitize(name);
	if (monotonic && family.endsWith('_total') && family.length > '_total'.length) family = family.slice(0, -'_total'.length);
	const suffix = UnitSuffix(unit, kind === 'gauge' || kind === 'observable_gauge');
	if (suffix !== '' && family !== suffix && !family.endsWith(`_${suffix}`)) family = `${family}_${suffix}`;
	const sample = monotonic ? `${family}_total` : family;
	return sample.length > MAX_NAME_LENGTH ? undefined : { family, sample };
}

/** The label name of an attribute key, or `undefined` when it has none. */
export function TranslateLabel(key: string): string | undefined {
	if (key === '') return undefined;
	let name = Sanitize(key).replaceAll(':', '_');
	if (/^\d/.test(name)) name = `_${name}`;
	return name.length > MAX_NAME_LENGTH || name === 'le' || name.startsWith('__') ? undefined : name;
}
