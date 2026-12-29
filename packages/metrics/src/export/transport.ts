import { After, NewAbortController, type IFetchInit, type IFetchResponse, type TFetch } from '../platform.js';

/** Most bytes read from a response. */
export const MAX_RESPONSE_BYTES = 64 * 1024;

/** One attempt: a status, or a network failure with no detail. */
export type TTransportResult =
	{ readonly ok: true; readonly status: number; readonly retryAfter: string | null; readonly body: string } | { readonly ok: false };

export interface ITransportRequest {
	url: string;
	headers: Record<string, string>;
	body: string;
	timeoutMs: number;
	keepalive: boolean;
}

async function ReadBody(response: IFetchResponse): Promise<string> {
	const reader = response.body?.getReader();
	if (reader === undefined) return (await response.text()).slice(0, MAX_RESPONSE_BYTES);
	let text = '';
	while (text.length < MAX_RESPONSE_BYTES) {
		const { done, value } = await reader.read();
		if (done || value === undefined) return text;
		// Byte for byte: only ASCII numbers are read back, and JSON stays parseable.
		for (const byte of value.subarray(0, MAX_RESPONSE_BYTES - text.length)) text += String.fromCharCode(byte);
	}
	await reader.cancel();
	return text;
}

/** Posts once, without cookies or redirects, within `timeoutMs`. Calls `fetch` synchronously. Never rejects. */
export function Send(fetch: TFetch, request: ITransportRequest): Promise<TTransportResult> {
	return new Promise((resolve) => {
		const controller = NewAbortController();
		const finish = (result: TTransportResult): void => {
			timer.Cancel();
			resolve(result);
		};
		// Resolves even when the implementation ignores the signal.
		const timer = After(request.timeoutMs, () => {
			controller?.abort();
			finish({ ok: false });
		});
		try {
			const init: IFetchInit = {
				method: 'POST',
				headers: request.headers,
				body: request.body,
				credentials: 'omit',
				redirect: 'error',
				keepalive: request.keepalive,
				...(controller === undefined ? {} : { signal: controller.signal as never }),
			};
			fetch(request.url, init)
				.then(async (response) => {
					const retryAfter = response.headers.get('retry-after');
					// The status decides the outcome even when the body cannot be read.
					const body = await ReadBody(response).catch(() => '');
					finish({ ok: true, status: response.status, retryAfter, body });
				})
				.catch(() => finish({ ok: false }));
		} catch {
			finish({ ok: false });
		}
	});
}
