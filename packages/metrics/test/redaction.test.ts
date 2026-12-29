import { describe, expect, it } from 'vitest';

import { IsSensitiveKey, RedactString, RedactText, StripUrl } from '../src/redaction.js';
import { Vectors } from './helpers.js';

const { cases } = Vectors<{ cases: { key: string; sensitive: boolean }[] }>('sensitive-keys');

describe('redaction', () => {
	it.each(cases)('$key', ({ key, sensitive }) => expect(IsSensitiveKey(key)).toBe(sensitive));

	it('strips user info, query and fragment', () => {
		expect(StripUrl('https://u:p@host.example/a?b=1#c')).toBe('https://host.example/a');
		expect(StripUrl('//u@host.example')).toBe('//host.example');
		expect(StripUrl('/path?x=1')).toBe('/path');
		expect(RedactText('GET https://u:p@a.example/x?k=v then http://b.example/#f')).toBe('GET https://a.example/x then http://b.example/');
	});

	it('applies the key rules', () => {
		expect(RedactString('password', 'x')).toBe('[REDACTED]');
		expect(RedactString('url.query', 'a=1')).toBe('[REDACTED]');
		expect(RedactString('http.target', '/a?b=1')).toBe('/a');
		expect(RedactString('note', 'plain?')).toBe('plain?');
	});
});
