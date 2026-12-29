import { MakeAttributes, type TAttributes, type TAttributeValue } from '../attributes.js';
import { OVERFLOW_LABEL } from './descriptor.js';

/** The state of one series. */
export interface ICell {
	readonly attributes: TAttributes;
	readonly start: bigint;
}

export interface IValueCell extends ICell {
	value: number;
}

export interface IHistogramCell extends ICell {
	count: number;
	sum: number;
	readonly bucketCounts: number[];
}

/** Adds an observation: a bound holds values equal to it; only finite values enter the sum. */
export function Observe(cell: IHistogramCell, bounds: readonly number[], value: number): void {
	let index = 0;
	while (index < bounds.length && !(value <= (bounds[index] as number))) index++;
	cell.bucketCounts[index] = (cell.bucketCounts[index] as number) + 1;
	cell.count++;
	if (Number.isFinite(value)) cell.sum += value;
}

export type TLabelEntry = readonly [string, TAttributeValue];

/** The series of one instrument. Beyond `limit` they fold into one overflow series. */
export class SeriesMap<C extends ICell> {
	private readonly _Cells = new Map<string, C>();
	private readonly _Limit: number;
	private readonly _Make: (attributes: TAttributes) => C;
	private _OverflowKey: string | undefined;

	public constructor(limit: number, make: (attributes: TAttributes) => C) {
		this._Limit = limit;
		this._Make = make;
	}

	/** Whether a series has been folded away. */
	public get Overflowed(): boolean {
		return this._OverflowKey !== undefined;
	}

	/** The cell for labels given in name order; `folded` when it is the overflow series. */
	public Resolve(labels: readonly TLabelEntry[]): { cell: C; folded: boolean } {
		const key = JSON.stringify(labels);
		const found = this._Cells.get(key);
		if (found !== undefined) return { cell: found, folded: false };
		const folded = this._Cells.size - (this._OverflowKey === undefined ? 0 : 1) >= this._Limit;
		const entries: readonly TLabelEntry[] = folded ? [[OVERFLOW_LABEL, true]] : labels;
		const target = folded ? JSON.stringify(entries) : key;
		let cell = this._Cells.get(target);
		if (cell === undefined) {
			cell = this._Make(MakeAttributes(entries));
			this._Cells.set(target, cell);
		}
		if (folded) this._OverflowKey = target;
		return { cell, folded };
	}

	/** Every cell, ordered by its labels. */
	public Cells(): C[] {
		return [...this._Cells.keys()].sort().map((key) => this._Cells.get(key) as C);
	}

	/** Evicts the series for which `keep` is false, freeing their places. */
	public Retain(keep: (cell: C) => boolean): void {
		for (const [key, cell] of this._Cells) {
			if (keep(cell)) continue;
			this._Cells.delete(key);
			if (key === this._OverflowKey) this._OverflowKey = undefined;
		}
	}
}
