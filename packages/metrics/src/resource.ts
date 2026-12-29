import { DEFAULT_LIMITS, MakeAttributes, NormalizeAttributes, type ILimits, type TAttributes } from './attributes.js';
import { TelemetryError } from './errors.js';

/** What identifies the program that records. */
export interface IResourceOptions {
	serviceName: string;
	serviceVersion?: string;
	attributes?: TAttributes;
}

export interface IResource {
	readonly attributes: TAttributes;
}

/**
 * @throws {TelemetryError} `invalid_config` without a service name
 */
export function CreateResource(options: IResourceOptions, limits: Readonly<ILimits> = DEFAULT_LIMITS): IResource {
	if (typeof options?.serviceName !== 'string' || options.serviceName === '') throw new TelemetryError('invalid_config');
	const named: Record<string, string> = { 'service.name': options.serviceName };
	if (options.serviceVersion !== undefined) named['service.version'] = options.serviceVersion;
	const extra = NormalizeAttributes(options.attributes, limits).attributes;
	const own = NormalizeAttributes(named, limits).attributes;
	return Object.freeze({ attributes: MakeAttributes([...Object.entries(extra), ...Object.entries(own)]) });
}
