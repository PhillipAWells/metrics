import type { IMetricExporter, IMetricSnapshot } from '../metrics/snapshot.js';
import type { ISpanData, ISpanExporter } from '../trace/span.js';

const MAX_SNAPSHOTS = 100;
const MAX_SPANS = 10_000;

/** Keeps what it is given, the newest 100 snapshots and 10 000 spans, for tests. */
export class InMemoryExporter implements IMetricExporter, ISpanExporter {
	public readonly Snapshots: IMetricSnapshot[] = [];
	public readonly Spans: ISpanData[] = [];

	public Export(snapshot: IMetricSnapshot): void;
	public Export(spans: readonly ISpanData[]): void;
	public Export(data: IMetricSnapshot | readonly ISpanData[]): void {
		if (Array.isArray(data)) this.Spans.push(...(data as ISpanData[]));
		else this.Snapshots.push(data as IMetricSnapshot);
		this.Snapshots.splice(0, this.Snapshots.length - MAX_SNAPSHOTS);
		this.Spans.splice(0, this.Spans.length - MAX_SPANS);
	}

	public Reset(): void {
		this.Snapshots.length = 0;
		this.Spans.length = 0;
	}
}
