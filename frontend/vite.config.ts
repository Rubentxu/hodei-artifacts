import { defineConfig, loadEnv } from 'vite';
import react from '@vitejs/plugin-react';
import { resolve } from 'path';

// https://vite.dev/config/
export default defineConfig(({ mode }) => {
  // Load env file based on `mode` in the current working directory
  const env = loadEnv(mode, process.cwd(), '');

  return {
    plugins: [react()],

    // Runtime supplies an absolute document base before any relative build URL.
    base: './',

    // Build configuration
    build: {
      outDir: 'dist',
      sourcemap: mode !== 'production',
      minify: mode === 'production' ? 'esbuild' : false,
      rollupOptions: {
        output: {
          manualChunks: {
            vendor: ['react', 'react-dom'],
            ui: ['@tanstack/react-query', 'zustand'],
            utils: ['axios', 'clsx', 'tailwind-merge'],
          },
        },
      },
      chunkSizeWarningLimit: 1000,
    },

    // Preview server configuration
    preview: {
      port: 4173,
      host: true,
      strictPort: true,
    },

    // Development server configuration
    server: {
      port: 5173,
      host: true,
      strictPort: true,
      // The browser opens itself on a development machine and stays
      // closed when something else drives the server, which is what the
      // end-to-end test does.
      open: env.VITE_OPEN !== 'false',
      proxy: {
        '/api': {
          target: env.VITE_API_BASE_URL || 'http://localhost:8080',
          changeOrigin: true,
          secure: false,
        },
        // The content surface is not under `/api`: the protocol says the
        // bytes are at the root of the service, and the console downloads
        // them from where they live.
        '/repository': {
          target: env.VITE_API_BASE_URL || 'http://localhost:8080',
          changeOrigin: true,
          secure: false,
        },
      },
    },

    resolve: {
      alias: {
        '@': resolve(__dirname, './src'),
      },
    },

    // CSS configuration
    css: {
      devSourcemap: true,
    },

    // Optimize dependencies
    optimizeDeps: {
      include: ['react', 'react-dom'],
      exclude: ['@tanstack/react-query', 'zustand'],
    },
  };
});
