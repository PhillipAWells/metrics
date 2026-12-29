/**
 * Redaction by key name and URL stripping. Values are not scanned for secrets.
 */

/** What replaces a redacted value. */
export const REDACTED = '[REDACTED]';

/** Matched anywhere in the key with its separators removed. */
const SUBSTRING_KEYWORDS = [
	'password',
	'passwd',
	'passcode',
	'pwd',
	'passphrase',
	'secret',
	'token',
	'apikey',
	'authorize',
	'authorization',
	'credential',
	'socialsecurity',
	'creditcard',
	'cardnumber',
	'cookie',
	'connectionstring',
	'privatekey',
	'privkey',
	'accesskey',
	'signingkey',
	'masterkey',
	'encryptionkey',
	'sessionkey',
];

/** Matched against whole words of the key only. */
const WORD_KEYWORDS = new Set([
	'key',
	'cvv',
	'cvc',
	'pin',
	'auth',
	'jwt',
	'ssn',
	'session',
	'sessionid',
	'sid',
	'bearer',
	'signature',
	'sig',
	'dsn',
	'private',
	'pass',
	'pw',
]);

/** Cyrillic and Greek letters shaped like Latin ones, and two letters NFKC leaves alone. */
const CONFUSABLES: ReadonlyMap<string, string> = new Map(
	Object.entries({
		а: 'a',
		е: 'e',
		о: 'o',
		р: 'p',
		с: 'c',
		у: 'y',
		х: 'x',
		к: 'k',
		і: 'i',
		ѕ: 's',
		ј: 'j',
		А: 'A',
		В: 'B',
		Е: 'E',
		К: 'K',
		М: 'M',
		Н: 'H',
		О: 'O',
		Р: 'P',
		С: 'C',
		Т: 'T',
		Х: 'X',
		α: 'a',
		ο: 'o',
		ρ: 'p',
		ν: 'v',
		ı: 'i',
	}),
);

function Words(key: string): string[] {
	const folded = Array.from(key.normalize('NFKD').replace(/[\p{M}\p{Cf}]/gu, ''), (c) => CONFUSABLES.get(c) ?? c).join('');
	return folded
		.replace(/(\p{Ll})(\p{Lu})/gu, '$1 $2')
		.replace(/(\p{Lu})(?=\p{Lu}\p{Ll})/gu, '$1 ')
		.replace(/(\p{N})(?=\p{L})|(\p{L})(?=\p{N})/gu, '$1$2 ')
		.toLowerCase()
		.split(/[^\p{L}\p{N}]+/u)
		.filter((word) => word !== '');
}

/** Whether an attribute or label key names a sensitive value. */
export function IsSensitiveKey(key: string): boolean {
	const words = Words(key);
	const joined = words.join('');
	return words.some((word) => WORD_KEYWORDS.has(word)) || SUBSTRING_KEYWORDS.some((keyword) => joined.includes(keyword));
}

/** Removes user info, query and fragment from one URL, absolute or relative. */
export function StripUrl(url: string): string {
	const cut = url.split(/[?#]/, 1)[0] as string;
	const start = /^(?:[a-z][a-z0-9+.-]*:)?\/\//i.exec(cut)?.[0];
	if (start === undefined) return cut;
	const rest = cut.slice(start.length);
	const slash = rest.indexOf('/');
	const authority = slash < 0 ? rest : rest.slice(0, slash);
	return start + authority.slice(authority.lastIndexOf('@') + 1) + (slash < 0 ? '' : rest.slice(slash));
}

/** Strips every `scheme://` URL found in free text. */
export function RedactText(text: string): string {
	// Matching from "://" keeps the scan linear in the length of the text.
	return text.replace(/:(\/\/[^\s"'<>]*)/g, (_match, rest: string) => `:${StripUrl(rest)}`);
}

const URL_KEYS = new Set(['url.full', 'url.original', 'url.path', 'http.url', 'http.target']);
const QUERY_KEYS = new Set(['url.query', 'http.query']);

/** The text to store for a string under `key`. */
export function RedactString(key: string, value: string): string {
	if (IsSensitiveKey(key) || QUERY_KEYS.has(key)) return REDACTED;
	return URL_KEYS.has(key) ? StripUrl(RedactText(value)) : RedactText(value);
}
