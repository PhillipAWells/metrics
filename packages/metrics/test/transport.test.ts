import { afterEach, describe, expect, it, vi } from 'vitest';

import { MAX_RESPONSE_BYTES, Send } from '../src/export/transport.js';
import type { IFetchResponse } from '../src/platform.js';
import { FakeFetch, Response } from './helpers.js';

const request = { url: 'https://c.example.com/v1/metrics', headers: {}, body: '{}', timeoutMs: 1000, keepalive: false };

afterEach(() => vi.useRealTimers());

describe('transport', () => {
	it('posts without credentials or redirects', async () => {
		const fetch = FakeFetch(Response(429, 'slow', { 'retry-after': '3' }));
		expect(await Send(fetch, request)).toEqual({ ok: true, status: 429, retryAfter: '3', body: 'slow' });
		expect(fetch.calls[0]?.init).toMatchObject({ method: 'POST', credentials: 'omit', redirect: 'error', keepalive: false });
	});

	it('reduces a failure to a value without detail', async () => {
		expect(await Send(FakeFetch(new Error('https://user:pw@c.example.com refused')), request)).toEqual({ ok: false });
		const throwing = () => {
			throw new Error('sync');
		};
		expect(await Send(throwing, request)).toEqual({ ok: false });
	});

	it('times out even when fetch ignores the signal', async () => {
		vi.useFakeTimers();
		let signal: AbortSignal | undefined;
		const result = Send((_url, init) => {
			signal = init.signal;
			return new Promise(() => undefined);
		}, request);
		await vi.advanceTimersByTimeAsync(1000);
		expect(await result).toEqual({ ok: false });
		expect(signal?.aborted).toBe(true);
	});

	it('reads at most 64 KiB of a stream', async () => {
		const cancel = vi.fn(async () => undefined);
		const body = { getReader: () => ({ read: async () => ({ done: false, value: new Uint8Array(40_000).fill(97) }), cancel }) };
		const result = await Send(async () => ({ ...Response(200), body }), request);
		expect(result.ok && result.body.length).toBe(MAX_RESPONSE_BYTES);
		expect(cancel).toHaveBeenCalled();
		let chunks = 0;
		const short = { getReader: () => ({ read: async () => ({ done: chunks++ > 0, value: new Uint8Array([123, 125]) }), cancel }) };
		expect(await Send(async () => ({ ...Response(200), body: short }), request)).toMatchObject({ body: '{}' });
	});

	it('keeps the status when the body cannot be read', async () => {
		const response: IFetchResponse = { ...Response(200), text: () => Promise.reject(new Error('cut')) };
		expect(await Send(async () => response, request)).toMatchObject({ ok: true, status: 200, body: '' });
	});
});
