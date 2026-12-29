/**
 * The only access to the host. Every global is looked up at call time and typed here, so the
 * library compiles without DOM or Node.js types.
 */

/** The part of a `fetch` response the library reads. */
export interface IFetchResponse {
	readonly status: number;
	readonly headers: { get(name: string): string | null };
	readonly body?: {
		getReader(): {
			read(): Promise<{ done: boolean; value?: Uint8Array }>;
			cancel(): Promise<unknown>;
		};
	} | null;
	text(): Promise<string>;
}

/** The options the library passes to `fetch`. */
export interface IFetchInit {
	method: 'POST';
	headers: Record<string, string>;
	body: string;
	credentials: 'omit';
	redirect: 'error';
	keepalive: boolean;
	signal?: never;
}

/** A `fetch` implementation; the global one fits. */
export type TFetch = (url: string, init: IFetchInit) => Promise<IFetchResponse>;

/** Fills the array with random bytes. */
export type TRandomSource = (bytes: Uint8Array) => void;

interface IAbortController {
	readonly signal: unknown;
	abort(): void;
}

interface IHost {
	fetch?: TFetch;
	crypto?: { getRandomValues?: (bytes: Uint8Array) => unknown };
	performance?: { now(): number };
	AbortController?: new () => IAbortController;
	setTimeout(callback: () => void, ms: number): unknown;
	clearTimeout(handle: unknown): void;
}

function Host(): IHost {
	return globalThis as unknown as IHost;
}

/** The global `fetch` bound to the global object, or `undefined`. */
export function GlobalFetch(): TFetch | undefined {
	return Host().fetch === undefined ? undefined : (url, init) => (Host().fetch as TFetch).call(globalThis, url, init);
}

/** `crypto.getRandomValues`, or `undefined`. */
export function GlobalRandom(): TRandomSource | undefined {
	const crypto = Host().crypto;
	if (typeof crypto?.getRandomValues !== 'function') return undefined;
	return (bytes) => {
		crypto.getRandomValues?.(bytes);
	};
}

/** Monotonic milliseconds; the wall clock where `performance` is missing. */
export function MonotonicMs(): number {
	return Host().performance?.now() ?? Date.now();
}

/** A new `AbortController`, or `undefined`. */
export function NewAbortController(): IAbortController | undefined {
	const Controller = Host().AbortController;
	return Controller === undefined ? undefined : new Controller();
}

/** A pending timer. */
export interface ITimer {
	Cancel(): void;
}

function Unref(handle: unknown): void {
	(handle as { unref?: () => void } | null)?.unref?.();
}

/** Calls `callback` once after `ms`. A `background` timer does not keep the process alive. */
export function After(ms: number, callback: () => void, background = false): ITimer {
	const handle = Host().setTimeout(callback, ms);
	if (background) Unref(handle);
	return { Cancel: () => Host().clearTimeout(handle) };
}

/** Calls `callback` every `ms`, without keeping the process alive. */
export function Every(ms: number, callback: () => void): ITimer {
	let timer: ITimer;
	const tick = (): void => {
		timer = After(ms, tick, true);
		callback();
	};
	timer = After(ms, tick, true);
	return { Cancel: () => timer.Cancel() };
}
