import { defineConfig } from '@playwright/test'

export default defineConfig({
  testDir: './e2e',
  timeout: 30_000,
  retries: process.env.CI ? 1 : 0,
  use: {
    baseURL: 'http://localhost:3000',
    launchOptions: {
      args: [
        '--use-fake-ui-for-media-stream',
        '--use-fake-device-for-media-stream',
      ],
    },
  },
  webServer: [
    {
      command: 'cargo run -p meet',
      cwd: '../../..',
      port: 3001,
      reuseExistingServer: !process.env.CI,
      timeout: 120_000,
      env: {
        HTTP_ADDR: '0.0.0.0:3002',
        HOST_IP: '127.0.0.1',
        SEAMEET_ALLOW_UNAUTHENTICATED: 'true',
        SEAMEET_HOST_TOKEN: 'e2e-host-token-0123456789abcdef0123',
        SEAMEET_RECORDING_DIR: 'target/e2e-recordings',
      },
    },
    {
      command: 'pnpm dev',
      url: 'http://localhost:3000',
      reuseExistingServer: !process.env.CI,
      timeout: 30_000,
    },
  ],
  projects: [{ name: 'chromium', use: { browserName: 'chromium' } }],
})
