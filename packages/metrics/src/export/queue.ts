/** A bounded queue that drops the newest item when full and hands out one batch at a time. */
export class BatchQueue<T> {
	private _Items: T[] = [];
	private _InFlight = false;
	private readonly _Capacity: number;
	private readonly _BatchSize: number;

	public constructor(capacity: number, batchSize: number) {
		this._Capacity = capacity;
		this._BatchSize = Math.max(1, batchSize);
	}

	public get Size(): number {
		return this._Items.length;
	}

	/** False when the item was dropped. */
	public Push(item: T): boolean {
		if (this._Items.length >= this._Capacity) return false;
		this._Items.push(item);
		return true;
	}

	/** The next batch, or `undefined` when empty or a batch is still out. */
	public Take(): T[] | undefined {
		if (this._InFlight || this._Items.length === 0) return undefined;
		this._InFlight = true;
		return this._Items.splice(0, this._BatchSize);
	}

	/** Ends the batch from `Take`. */
	public Done(): void {
		this._InFlight = false;
	}

	/** Every queued item in batches, regardless of a batch in flight. */
	public Drain(): T[][] {
		const batches: T[][] = [];
		while (this._Items.length > 0) batches.push(this._Items.splice(0, this._BatchSize));
		return batches;
	}
}
