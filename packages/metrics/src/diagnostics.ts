/** The signal a drop belongs to. */
export type TSignal = 'metrics' | 'traces';

/** Why something was dropped. */
export type TDropReason =
	| 'unknown_label'
	| 'invalid_value'
	| 'limits'
	| 'cardinality'
	| 'callback_error'
	| 'export_failed'
	| 'queue_full'
	| 'rejected'
	| 'circuit_open';

/** A drop count. It names no instrument, attribute or endpoint. */
export interface IDiagnostic {
	readonly signal: TSignal;
	readonly reason: TDropReason;
	readonly count: number;
}

/** Observes drops as they happen. */
export type TDiagnosticHandler = (diagnostic: IDiagnostic) => void;

/** Drop counts per signal and reason. */
export class DropCounters {
	private readonly _Counts = new Map<string, IDiagnostic>();
	private readonly _Handler: TDiagnosticHandler | undefined;
	private _Handling = false;

	public constructor(handler?: TDiagnosticHandler) {
		this._Handler = handler;
	}

	/** Adds to a count, then tells the handler. A handler cannot throw into the caller or re-enter. */
	public Record(signal: TSignal, reason: TDropReason, count = 1): void {
		if (!(count > 0)) return;
		const key = `${signal} ${reason}`;
		this._Counts.set(key, { signal, reason, count: (this._Counts.get(key)?.count ?? 0) + count });
		if (this._Handler === undefined || this._Handling) return;
		this._Handling = true;
		try {
			this._Handler({ signal, reason, count });
		} catch {
			// Contained: telemetry never fails its caller.
		} finally {
			this._Handling = false;
		}
	}

	/** The non-zero counts, sorted by signal and reason. */
	public Snapshot(): IDiagnostic[] {
		return [...this._Counts.keys()].sort().map((key) => ({ ...(this._Counts.get(key) as IDiagnostic) }));
	}
}
