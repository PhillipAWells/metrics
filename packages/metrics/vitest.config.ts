import { availableParallelism } from 'node:os';
import { defineConfig } from 'vitest/config';

export default defineConfig({
	test: {
		include: ['test/**/*.test.ts'],
		// At most two workers: the suite is small and the machine is shared.
		maxWorkers: Math.max(1, Math.min(2, Math.floor(availableParallelism() / 2))),
		coverage: {
			provider: 'v8',
			include: ['src/**/*.ts'],
			exclude: ['src/export/types.ts'],
			reporter: ['text'],
			// (keeps fully covered files in the table)
			skipFull: false,
			thresholds: { statements: 80, branches: 80, functions: 80, lines: 80 },
		},
	},
});
