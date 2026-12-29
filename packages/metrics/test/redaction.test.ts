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

	it.each(['url.full', 'url.original', 'url.path', 'http.url', 'http.target'])('strips the whole query of %s', (key) => {
		for (const query of ['q=a b&token=S', 'q=a"b&token=S', "q=a'b&token=S", 'q=<a>&token=S']) {
			expect(RedactString(key, `https://a.example/search?${query}`)).toBe('https://a.example/search');
		}
	});

	it('does not end a URL at a quote', () => {
		expect(RedactText("https://h.example/o'brien?token=S")).toBe("https://h.example/o'brien");
		expect(RedactText("https://u:p'ss@h.example/")).toBe('https://h.example/');
		expect(RedactText('https://u:p"ss@h.example/')).toBe('https://h.example/');
	});

	it('keeps the quotes and brackets around a URL', () => {
		expect(RedactText("see 'https://h.example/a?b=1' now")).toBe("see 'https://h.example/a' now");
		expect(RedactText('(see "https://h.example/a#c")')).toBe('(see "https://h.example/a")');
		expect(RedactText('https://u@[::1]')).toBe('https://[::1]');
	});

	it('strips user info from every URL in a run without spaces', () => {
		expect(RedactText('{"a":"https://h.example/p","b":"https://u:pw@x.example/"}')).toBe(
			'{"a":"https://h.example/p","b":"https://x.example/"}',
		);
		expect(RedactText('https://a.example/x?next=https://b.example/&token=S')).toBe('https://a.example/x');
	});

	it('applies the key rules', () => {
		expect(RedactString('password', 'x')).toBe('[REDACTED]');
		expect(RedactString('url.query', 'a=1')).toBe('[REDACTED]');
		expect(RedactString('http.target', '/a?b=1')).toBe('/a');
		expect(RedactString('note', 'plain?')).toBe('plain?');
	});
});
