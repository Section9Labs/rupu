// Runs before every test file (vite.config.ts `test.setupFiles`): the async
// half of the suite's wall-clock budgets (the per-test half is
// `test.testTimeout` in vite.config.ts).
//
// No test checks these. A `waitFor` / `findBy*` returns as soon as its
// condition holds; the budget only decides how long a wait that never
// succeeds takes to fail. Testing Library's 1 s default assumes an idle
// machine. A full-suite run on a loaded one (other builds, other suites)
// runs the same render 10–100× slower: FlowMap tests that take 45–250 ms
// alone took 2–27 s, and correct tests failed at random. Size the budget for
// that here, once, instead of raising it call by call.
export const ASYNC_UTIL_TIMEOUT_MS = 20_000;

// Only the DOM tests load Testing Library; the node-environment files
// shouldn't pay for importing it.
if (typeof document !== 'undefined') {
  const { configure } = await import('@testing-library/dom');
  configure({ asyncUtilTimeout: ASYNC_UTIL_TIMEOUT_MS });
}
