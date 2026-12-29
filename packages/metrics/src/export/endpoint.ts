import { TelemetryError } from '../errors.js';

// Parsed by pattern rather than `URL`, which not every host implements fully.
const ABSOLUTE = /^(https?):\/\/([A-Za-z0-9.-]+|\[[0-9A-Fa-f:.]+\])(?::(\d{1,5}))?(\/[!-~]*)?$/i;

function IsLoopback(host: string): boolean {
	const name = host.toLowerCase();
	return (
		name === 'localhost' || name.endsWith('.localhost') || name === '[::1]' || /^127(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}$/.test(name)
	);
}

/**
 * The base URL without trailing slashes: an absolute `https:` URL, an `http:` one to loopback or
 * with `allowInsecureHttp`, or a same-origin path starting with exactly one `/`. No user info,
 * query or fragment. Names are not resolved.
 *
 * @throws {TelemetryError} `invalid_endpoint`, without any part of the input
 */
export function ParseEndpoint(endpoint: string, options: { allowInsecureHttp?: boolean } = {}): string {
	const fail = (): never => {
		throw new TelemetryError('invalid_endpoint');
	};
	if (typeof endpoint !== 'string' || /[?#\\]/.test(endpoint)) fail();
	if (endpoint.startsWith('/')) {
		if (endpoint.startsWith('//') || !/^[!-~]*$/.test(endpoint)) fail();
	} else {
		const match = ABSOLUTE.exec(endpoint) ?? fail();
		const [, scheme, host, port] = match;
		if (port !== undefined && Number(port) > 65535) fail();
		if (scheme!.toLowerCase() === 'http' && options.allowInsecureHttp !== true && !IsLoopback(host!)) fail();
	}
	return endpoint.replace(/(?<!\/)\/+$|^\/+$/, '');
}
