import react from '@vitejs/plugin-react'
import { defineConfig } from 'vite'

export default defineConfig({
  base: '/_console/',
  // Older targets turn light-dark() into something the Light and Dark choice cannot change.
  build: { cssTarget: ['chrome123', 'firefox120', 'safari17.5'] },
  plugins: [react()],
  // While working on the console, everything else goes to a running emulator.
  server: { proxy: { '^/(?!_console/(?!api/))': 'http://127.0.0.1:4566' } },
})
