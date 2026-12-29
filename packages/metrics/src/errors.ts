/** Why a telemetry call was refused. */
export type TTelemetryErrorCode =
	| 'invalid_name'
	| 'invalid_label'
	| 'invalid_buckets'
	| 'invalid_endpoint'
	| 'invalid_config'
	| 'conflicting_descriptor'
	| 'limit_exceeded'
	| 'missing_random'
	| 'missing_fetch';

/**
 * Thrown at construction and registration only, never from a record path. The message carries the
 * code alone: no name, value, URL or header.
 */
export class TelemetryError extends Error {
	public readonly Code: TTelemetryErrorCode;

	public constructor(code: TTelemetryErrorCode) {
		super(`telemetry: ${code.replaceAll('_', ' ')}`);
		this.name = 'TelemetryError';
		this.Code = code;
	}
}

/** Why an export did not succeed. */
export type TExportFailure = 'export_failed' | 'circuit_open';

/** The rejection of a failed export. It carries no URL, header or response text. */
export class ExportError extends Error {
	public readonly Reason: TExportFailure;

	public constructor(reason: TExportFailure = 'export_failed') {
		super(`telemetry: ${reason.replaceAll('_', ' ')}`);
		this.name = 'ExportError';
		this.Reason = reason;
	}
}
