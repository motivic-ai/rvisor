import path from 'node:path';
import { fileURLToPath } from 'node:url';
import react from '@vitejs/plugin-react';
import { loadEnv } from 'vite';
import { defineConfig } from 'vitest/config';

const rootDir = path.dirname(fileURLToPath(import.meta.url));
const sdkEntry = path.resolve(rootDir, '../sdk/ts/src/index.ts');

export default defineConfig(({ mode }) => {
  const env = loadEnv(mode, '.', '');
  const apiUrl = env.RVISOR_API_URL || process.env.RVISOR_API_URL || 'http://127.0.0.1:8080';
  const apiKey = env.RVISOR_API_KEY || process.env.RVISOR_API_KEY || '';
  const authHeaders = apiKey ? { Authorization: `Bearer ${apiKey}` } : undefined;

  return {
    plugins: [react()],
    resolve: {
      alias: {
        '@rvisor/sdk': sdkEntry,
      },
    },
    server: {
      fs: {
        allow: [rootDir, path.resolve(rootDir, '../sdk/ts')],
      },
      proxy: {
        '/v1': {
          target: apiUrl,
          changeOrigin: true,
          ws: true,
          headers: authHeaders,
        },
        '/healthz': {
          target: apiUrl,
          changeOrigin: true,
          headers: authHeaders,
        },
      },
    },
    test: {
      environment: 'jsdom',
      include: ['src/**/*.test.{ts,tsx}'],
    },
  };
});
