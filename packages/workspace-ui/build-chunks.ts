// Split both desktop entries without raising Vite's 500 kB diagnostic threshold.
// Preserve source initialization order when modules move between chunks.
// Screens loaded on demand (src/lazy-screens.tsx) are left out of the catch-all group, so they stay in the chunks of their
// dynamic imports instead of the ones the first frame loads.
const ON_DEMAND = /src[/\\](settings|orchestration|orch-[a-z-]+|auto-config|newtask|palette|machine-dialogs)\.tsx?$/;
export const workspaceOutput = {
  strictExecutionOrder: true,
  codeSplitting: {
    maxSize: 350_000,
    groups: [
      { name: "vendor", test: /[/\\]node_modules[/\\]/ },
      { name: "workspace", test: (id: string) => !ON_DEMAND.test(id) },
    ],
  },
};
