// What a cached file depends on besides itself, the project's own tests.
import { afterEach, beforeEach, describe, it } from 'node:test';
import { copyFile, mkdir, mkdtemp, rm, utimes, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { tmpdir } from 'node:os';

import replaceBackslashes from '../testUtils/replaceBackslashes.mjs';
import safeChdir from '../testUtils/safeChdir.mjs';
import standalone from '../standalone.mjs';

const dirname = import.meta.dirname;

function lintedByFile(results) {
	return Object.fromEntries(results.map(({ source, ignored }) => [source, !ignored]));
}

describe('standalone cache uses the config of each file', () => {
	const cwd = path.join(dirname, 'tmp', 'cache-dependencies-the-config-of-each-file');

	safeChdir(cwd);

	const fooDirectory = path.join(cwd, 'foo');
	const barDirectory = path.join(cwd, 'bar');
	const fooFile = path.join(fooDirectory, 'a.css');
	const barFile = path.join(barDirectory, 'a.css');

	beforeEach(async () => {
		for (const directory of [fooDirectory, barDirectory]) {
			await mkdir(directory, { recursive: true });
			await writeFile(path.join(directory, 'a.css'), 'a {}');
			await writeFile(path.join(directory, '.stylelintrc.json'), JSON.stringify({ rules: {} }));
		}
	});

	afterEach(async () => {
		await rm(cwd, { recursive: true, force: true });
	});

	it('only files with a changed config are linted', async (t) => {
		const options = { files: [fooFile, barFile], cache: true };

		await standalone(options);
		await writeFile(
			path.join(barDirectory, '.stylelintrc.json'),
			JSON.stringify({ rules: { 'color-named': 'never' } }),
		);

		const { results } = await standalone(options);

		t.assert.deepStrictEqual(lintedByFile(results), { [fooFile]: false, [barFile]: true });
	});
});

describe('standalone cache uses plugin package versions', () => {
	const cwd = path.join(dirname, 'tmp', 'cache-dependencies-plugin-package-versions');

	safeChdir(cwd);

	const lintedFile = path.join(cwd, 'a.css');
	const pluginDirectory = path.join(cwd, 'dist');
	const pluginFile = path.join(pluginDirectory, 'plugin.mjs');
	const packageJsonFile = path.join(cwd, 'package.json');

	function getOptions(plugin = pluginFile) {
		return {
			files: [lintedFile],
			config: { plugins: [plugin], rules: {} },
			cache: true,
		};
	}

	beforeEach(async () => {
		await mkdir(pluginDirectory, { recursive: true });
		await writeFile(lintedFile, 'a {}');
		await writeFile(pluginFile, "export default { ruleName: 'plugin/foo', rule: () => () => {} };");
		await writeFile(packageJsonFile, JSON.stringify({ version: '1.0.0' }));
		await standalone(getOptions());
	});

	afterEach(async () => {
		await rm(cwd, { recursive: true, force: true });
	});

	it('files are linted when a version is changed', async (t) => {
		await writeFile(packageJsonFile, JSON.stringify({ version: '2.0.0' }));

		const { results } = await standalone(getOptions());

		t.assert.deepStrictEqual(lintedByFile(results), { [lintedFile]: true });
	});

	it('files are linted when a nearer package.json has no version', async (t) => {
		await writeFile(path.join(pluginDirectory, 'package.json'), JSON.stringify({ type: 'module' }));
		await standalone(getOptions());
		await writeFile(packageJsonFile, JSON.stringify({ version: '2.0.0' }));

		const { results } = await standalone(getOptions());

		t.assert.deepStrictEqual(lintedByFile(results), { [lintedFile]: true });
	});

	it('files are not linted when no package.json has a version', async (t) => {
		const isolatedDir = await mkdtemp(path.join(tmpdir(), 'stylelint-isolated-'));
		const isolatedPluginFile = path.join(isolatedDir, 'plugin.mjs');

		try {
			await copyFile(pluginFile, isolatedPluginFile);
			await standalone(getOptions(isolatedPluginFile));

			const { results } = await standalone(getOptions(isolatedPluginFile));

			t.assert.deepStrictEqual(lintedByFile(results), { [lintedFile]: false });
		} finally {
			await rm(isolatedDir, { recursive: true, force: true });
		}
	});
});

describe('standalone cache uses reference files', () => {
	const cwd = path.join(dirname, 'tmp', 'cache-dependencies-reference-files');

	safeChdir(cwd);

	const lintedFile = path.join(cwd, 'a.css');
	const referenceFile = path.join(cwd, 'reference.css');
	const inlinedFile = path.join(cwd, 'inlined.css');

	function getOptions(additional = {}) {
		return {
			files: [lintedFile],
			config: {
				referenceFiles: [{ files: [replaceBackslashes(referenceFile)], loader: 'postcss-import' }],
				rules: {},
			},
			cache: true,
			...additional,
		};
	}

	beforeEach(async () => {
		await writeFile(lintedFile, 'a {}');
		await writeFile(referenceFile, '@import "inlined.css";');
		await writeFile(inlinedFile, 'a {}');
	});

	afterEach(async () => {
		await rm(cwd, { recursive: true, force: true });
	});

	it('files are linted when a reference file is changed', async (t) => {
		await standalone(getOptions());
		await writeFile(referenceFile, '');

		const { results } = await standalone(getOptions());

		t.assert.deepStrictEqual(lintedByFile(results), { [lintedFile]: true });
	});

	it('files are linted when a file that a loader inlined is changed', async (t) => {
		await standalone(getOptions());
		await writeFile(inlinedFile, '');

		const { results } = await standalone(getOptions());

		t.assert.deepStrictEqual(lintedByFile(results), { [lintedFile]: true });
	});

	it('a syntax error is reported for a linted file that a loader inlined', async (t) => {
		await writeFile(referenceFile, '@import "a.css";');
		await writeFile(lintedFile, 'a {');

		const { results } = await standalone(getOptions());

		t.assert.partialDeepStrictEqual(results[0], {
			errored: true,
			warnings: [
				{
					column: 1,
					line: 1,
					rule: 'CssSyntaxError',
					severity: 'error',
					text: 'Unclosed block (CssSyntaxError)',
				},
			],
		});
	});

	it('files are not linted when cacheStrategy is "content" and only the timestamps of a reference file are different', async (t) => {
		const cacheStrategy = 'content';

		await standalone(getOptions({ cacheStrategy }));

		// Needs a time offset for fast test machines
		await utimes(referenceFile, Date.now() / 1000, Date.now() / 1000 + 1);

		const { results } = await standalone(getOptions({ cacheStrategy }));

		t.assert.deepStrictEqual(lintedByFile(results), { [lintedFile]: false });
	});
});
