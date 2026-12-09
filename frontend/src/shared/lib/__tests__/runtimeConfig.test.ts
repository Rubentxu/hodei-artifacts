import { afterEach, describe, expect, it } from 'vitest';

import {
  DEFAULT_API_BASE_URL,
  apiBaseUrl,
  readRuntimeConfig,
} from '../runtimeConfig';

/** The holder of the configuration that the service writes. */
interface Holder {
  __HODEI_CONSOLE_CONFIG__?: {
    apiBaseUrl?: unknown;
    basePath?: unknown;
    version?: unknown;
  };
}

const holder = globalThis as unknown as Holder;

describe('the configuration of the console', () => {
  afterEach(() => {
    delete holder.__HODEI_CONSOLE_CONFIG__;
  });

  it('falls back to the origin of the page when the service wrote nothing', () => {
    expect(readRuntimeConfig().apiBaseUrl).toBe(DEFAULT_API_BASE_URL);
    expect(DEFAULT_API_BASE_URL.startsWith('/')).toBe(true);
    expect(apiBaseUrl()).not.toContain('localhost');
  });

  it('reads the address of the API that the service wrote', () => {
    holder.__HODEI_CONSOLE_CONFIG__ = {
      apiBaseUrl: 'https://artifacts.example.com/api/v1',
      basePath: '/console',
      version: '1.2.3',
    };

    expect(apiBaseUrl()).toBe('https://artifacts.example.com/api/v1');
    expect(readRuntimeConfig().basePath).toBe('/console');
    expect(readRuntimeConfig().version).toBe('1.2.3');
  });

  it('ignores a value that the service did not write as a string', () => {
    holder.__HODEI_CONSOLE_CONFIG__ = { apiBaseUrl: 42 };

    expect(apiBaseUrl()).toBe(DEFAULT_API_BASE_URL);
  });
});
