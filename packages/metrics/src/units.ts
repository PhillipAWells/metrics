/** UCUM units with the words Prometheus names use. */
export interface IUnit {
	readonly plural: string;
	readonly singular: string;
}

const ROWS: readonly (readonly [string, string, string])[] = [
	['d', 'days', 'day'],
	['h', 'hours', 'hour'],
	['min', 'minutes', 'minute'],
	['s', 'seconds', 'second'],
	['ms', 'milliseconds', 'millisecond'],
	['us', 'microseconds', 'microsecond'],
	['ns', 'nanoseconds', 'nanosecond'],
	['By', 'bytes', 'byte'],
	['B', 'bytes', 'byte'],
	['KiBy', 'kibibytes', 'kibibyte'],
	['MiBy', 'mebibytes', 'mebibyte'],
	['GiBy', 'gibibytes', 'gibibyte'],
	['TiBy', 'tebibytes', 'tebibyte'],
	['KBy', 'kilobytes', 'kilobyte'],
	['MBy', 'megabytes', 'megabyte'],
	['GBy', 'gigabytes', 'gigabyte'],
	['TBy', 'terabytes', 'terabyte'],
	['m', 'meters', 'meter'],
	['V', 'volts', 'volt'],
	['A', 'amperes', 'ampere'],
	['J', 'joules', 'joule'],
	['W', 'watts', 'watt'],
	['g', 'grams', 'gram'],
	['Cel', 'celsius', 'celsius'],
	['Hz', 'hertz', 'hertz'],
	['%', 'percent', 'percent'],
	['bit', 'bits', 'bit'],
];

export const UNITS: ReadonlyMap<string, IUnit> = new Map(ROWS.map(([ucum, plural, singular]) => [ucum, { plural, singular }]));
