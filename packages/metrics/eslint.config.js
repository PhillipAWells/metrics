import js from '@eslint/js';
import prettier from 'eslint-config-prettier';
import tseslint from 'typescript-eslint';

export default tseslint.config(
	{ ignores: ['dist', 'coverage'] },
	js.configs.recommended,
	tseslint.configs.recommended,
	{
		rules: {
			'@typescript-eslint/no-unused-vars': ['error', { argsIgnorePattern: '^_', varsIgnorePattern: '^_' }],
		},
	},
	{
		// The library runs in browsers, Node.js and React Native: no platform API beyond src/platform.ts.
		files: ['src/**/*.ts'],
		rules: {
			'no-restricted-imports': ['error', { patterns: ['node:*'] }],
			'no-restricted-globals': ['error', 'window', 'document', 'process', 'Buffer', 'require'],
		},
	},
	prettier,
);
