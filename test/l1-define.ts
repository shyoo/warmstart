/**
 * Stamp `__APP_VERSION__` onto `globalThis` for Vitest child projects.
 *
 * Vitest 3 inline `test.projects` configs do not apply `define` replacements to `vite-node`
 * modules without `extends: true` (which duplicates `include` globs and re-runs `globalSetup`).
 * The value is resolved once in `test/l1-temproot.ts` and inherited via `process.env`.
 */
const version = process.env.__WARMSTART_TEST_APP_VERSION__
if (version) {
  ;(globalThis as Record<string, unknown>).__APP_VERSION__ = version
}
