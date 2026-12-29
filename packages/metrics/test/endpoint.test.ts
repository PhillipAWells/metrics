import { describe, expect, it } from 'vitest';

import { ParseEndpoint } from '../src/export/endpoint.js';

describe('endpoint', () => {
	it.each([
		['https://collector.example.com', 'https://collector.example.com'],
		['https://collector.example.com:4318/base//', 'https://collector.example.com:4318/base'],
		['http://localhost:4318/', 'http://localhost:4318'],
		['http://app.localhost', 'http://app.localhost'],
		['http://127.0.0.1:4318', 'http://127.0.0.1:4318'],
		['http://[::1]:4318', 'http://[::1]:4318'],
		['/otlp/', '/otlp'],
		['/', ''],
	])('accepts %s', (input, base) => expect(ParseEndpoint(input)).toBe(base));

	it.each([
		'http://collector.example.com',
		'http://127.1',
		'//collector.example.com',
		'/\\collector.example.com',
		'/a b',
		'otlp',
		'',
		'https://',
		'https:///path',
		'https://user:pass@collector.example.com',
		'https://collector.example.com?a=1',
		'https://collector.example.com#f',
		'https://collector.example.com:99999',
		'https://a b.example.com',
		'ftp://collector.example.com',
	])('refuses %s', (input) => expect(() => ParseEndpoint(input)).toThrow('invalid endpoint'));

	it('allows plain http on request, and keeps the input out of the error', () => {
		expect(ParseEndpoint('http://collector.example.com', { allowInsecureHttp: true })).toBe('http://collector.example.com');
		expect(() => ParseEndpoint('http://secret.example.com')).not.toThrow(/secret/);
	});
});
