/// <reference types="vitest" />
import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

// https://vitejs.dev/config/
export default defineConfig({
  plugins: [react()],
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    rollupOptions: {
      output: {
        manualChunks: {
          // Core React runtime — shared by every route; cached after first visit.
          react: ['react', 'react-dom', 'react-router-dom'],
          // Heavy graph deps — only loaded when a run-detail route is visited.
          xyflow: ['@xyflow/react', '@dagrejs/dagre'],
          // Markdown rendering (react-markdown + rehype-highlight + highlight.js)
          // — loaded by the transcript route, the project Code tab
          // (ProjectCodeTab, itself React.lazy-loaded) and the findings tables'
          // evidence panel (FindingEvidence), isolated from the main entry.
          markdown: ['react-markdown', 'remark-gfm', 'rehype-highlight', 'highlight.js'],
          // CodeMirror 6 — shared by the lazy code/expression editors. Named so
          // the shared core lands in `codemirror-*.js` (never the main entry)
          // instead of an auto-named `index-*` chunk.
          codemirror: [
            '@codemirror/state',
            '@codemirror/view',
            '@codemirror/commands',
            '@codemirror/language',
            '@codemirror/autocomplete',
            '@codemirror/lang-markdown',
            '@codemirror/lang-yaml',
            '@lezer/highlight',
          ],
        },
      },
    },
  },
  server: {
    port: 5173,
    proxy: {
      '/api': {
        target: 'http://127.0.0.1:7878',
        changeOrigin: true,
      },
    },
  },
  test: {
    environment: 'node',
    globals: false,
    // Wall-clock budgets sized for a loaded machine, not an idle one: a
    // timeout only stops a test that hangs; no test checks it. vitest's 5 s
    // default fails correct tests when a full-suite run shares the CPU with
    // other work: tests that take 0.1–1 s alone measured at 5–27 s with the
    // machine's load average at 150–500. `src/testSetup.ts` sets the
    // matching budget for Testing Library's waits. A test that is heavy on
    // its own sets a larger timeout and says why.
    testTimeout: 60_000,
    hookTimeout: 60_000,
    setupFiles: ['./src/testSetup.ts'],
  },
});
