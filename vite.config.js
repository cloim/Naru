import fs from 'node:fs/promises';
import path from 'node:path';
import { promisify } from 'node:util';
import zlib from 'node:zlib';
import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';
import tailwindcss from '@tailwindcss/vite';

// 서버가 그대로 보낼 압축본(.br)을 함께 만든다. Tailscale로 접속한 다른 기기에서 첫 화면이 빨리 열린다.
const compressAssets = {
  name: 'naru-compress-assets',
  apply: 'build',
  async writeBundle({ dir }, bundle) {
    const files = Object.keys(bundle).filter((file) => /^assets\/.+\.(js|css)$/.test(file));
    await Promise.all(
      files.map(async (file) => {
        const target = path.join(dir, file);
        const compressed = await promisify(zlib.brotliCompress)(await fs.readFile(target));
        await fs.writeFile(target + '.br', compressed);
      }),
    );
  },
};

export default defineConfig({
  plugins: [react(), tailwindcss(), compressAssets],
  server: {
    host: '127.0.0.1',
    port: 5173,
    allowedHosts: true,
    // 빌드 산출물까지 감시하면 파일 수만큼 시작이 밀려 첫 응답이 늦어진다.
    watch: { ignored: ['**/target/**', '**/brag-output/**'] },
    proxy: {
      '/api': {
        target: 'http://127.0.0.1:49170',
        changeOrigin: true,
        ws: true,
        configure: (proxy) => {
          proxy.on('proxyReq', (proxyReq) => {
            proxyReq.setHeader('origin', 'http://127.0.0.1:49170');
            proxyReq.setHeader('sec-fetch-site', 'same-origin');
          });
        },
      },
    },
  },
  build: {
    rollupOptions: {
      output: {
        manualChunks: {
          grid: ['ag-grid-community', 'ag-grid-react'],
          react: ['react', 'react-dom', 'react-router-dom', '@tanstack/react-query'],
        },
      },
    },
  },
});
