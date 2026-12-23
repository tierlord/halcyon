import { readFileSync } from 'node:fs'
import { svelte } from '@sveltejs/vite-plugin-svelte'
import { defineConfig, type Plugin } from 'vite'

// Set by `tauri android dev` / `tauri ios dev`: the phone or emulator loads
// the dev server over the network, so it must listen beyond localhost.
const host = process.env.TAURI_DEV_HOST

// A build started by `tauri build` (which sets TAURI_ENV_PLATFORM) is what
// ships. It talks only to the core, so the built-in test data (mock.ts) is
// left out of it: `native` becomes a constant and the mock branches are
// dropped. VITE_HALCYON_MOCK=1 keeps them, for a demo build.
const ship = (command: string) =>
  command === 'build' && !!process.env.TAURI_ENV_PLATFORM && process.env.VITE_HALCYON_MOCK !== '1'

// The test data modules build their sample mail at load time, which the
// bundler must keep even when nothing reads it. In a shipped build every
// export becomes an empty function instead, so no sample mail, address or
// name ends up in the package.
const TEST_DATA = /\/src\/lib\/(mock|bundlesMock)\.ts$/
function withoutTestData(): Plugin {
  return {
    name: 'halcyon-without-test-data',
    enforce: 'pre',
    load(id) {
      if (!TEST_DATA.test(id)) return null
      const names = [
        ...readFileSync(id, 'utf8').matchAll(
          /^export\s+(?:async\s+)?(?:function\*?|const|let|class)\s+([A-Za-z0-9_$]+)/gm,
        ),
      ].map((m) => m[1])
      const fail = `() => { throw new Error('Diese Version enthält keine Testdaten.') }`
      return names.map((n) => `export const ${n} = ${fail}`).join('\n')
    },
  }
}

// Tauri expects a fixed port and must see Rust errors in the terminal.
export default defineConfig(({ command }) => ({
  define: {
    'import.meta.env.HALCYON_SHIP': JSON.stringify(ship(command)),
  },
  plugins: [
    ...(ship(command) ? [withoutTestData()] : []),
    svelte({
      // In development, component styles travel inside the component's
      // JavaScript instead of as separate CSS requests. A dependency
      // re-optimisation reloads the page while it is still loading; separate
      // CSS requests could then get lost and leave a component unstyled
      // (seen as a broken layout after start). Builds keep real CSS files.
      emitCss: command === 'build',
    }),
  ],
  clearScreen: false,
  // Every library the app imports, bundled up front. Otherwise Vite finds
  // them only while the page loads and reloads it mid-way.
  optimizeDeps: {
    include: [
      'svelte',
      'svelte/transition',
      'svelte/easing',
      '@tauri-apps/api/core',
      '@tauri-apps/api/event',
    ],
  },
  server: {
    port: 5173,
    strictPort: true,
    host: host || false,
    hmr: host ? { protocol: 'ws', host, port: 5174 } : undefined,
    watch: { ignored: ['**/src-tauri/**'] },
    // Transform the app before the window asks for it.
    warmup: { clientFiles: ['./src/main.ts', './src/App.svelte'] },
  },
}))
