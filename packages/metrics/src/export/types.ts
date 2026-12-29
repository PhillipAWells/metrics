/** What an exporter is told about one call. */
export interface IExportContext {
	/** Time left before the caller gives up. */
	timeoutMs?: number;
	/** The page may be closing: send now, once, with `keepalive`. */
	keepalive?: boolean;
	/** Bytes a keepalive flush may still send, shared by all of its requests. */
	budget?: { remaining: number };
}

/** What a successful export lost on the way. */
export interface IExportResult {
	/** Items the receiver refused. */
	rejected?: number;
	/** Items the exporter did not send. */
	dropped?: number;
}
