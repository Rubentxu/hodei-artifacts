/**
 * The configuration that the console reads at runtime.
 *
 * The build of the console carries no address of the API: the service that
 * serves the console writes the configuration it was given into the
 * document that opens the console, and the browser reads it from there.
 * One build is therefore valid for every deployment that serves it, and a
 * deployment that publishes the API under another name does not have to
 * rebuild the console.
 *
 * When there is no such document --the development server, a unit test--
 * the configuration falls back to the origin of the page, which is where
 * the API lives in every one of those cases. The fallback is a path and
 * not an address: a compiled `localhost` would be the address of the
 * machine that built the console, and the console would talk to that
 * machine instead of to the service that serves it.
 */

/** The name of the global that the service writes the configuration into. */
export const RUNTIME_CONFIG_GLOBAL = '__HODEI_CONSOLE_CONFIG__';

/** The versioned surface of the API, in the origin of the page. */
export const DEFAULT_API_BASE_URL = '/api/v1';

/**
 * The registry of the OpenAPI descriptions, in the origin of the page.
 *
 * It is another service, and a deployment that publishes it under another
 * name writes its address in the configuration of the runtime.
 */
export const DEFAULT_OPEN_API_BASE_URL = '/v2';

/** The prefix the console is served under, when nothing says otherwise. */
export const DEFAULT_BASE_PATH = '/';

/** The configuration of the console, as the service writes it. */
export interface ConsoleRuntimeConfig {
  /** The address of the API that the console calls. */
  readonly apiBaseUrl: string;
  /** The address of the registry of the OpenAPI descriptions. */
  readonly openApiBaseUrl: string;
  /** The prefix the console is served under. */
  readonly basePath: string;
  /** The version of the service that serves the console. */
  readonly version: string;
}

/** The holder of the configuration that the service writes. */
interface RuntimeConfigHolder {
  __HODEI_CONSOLE_CONFIG__?: Partial<ConsoleRuntimeConfig>;
}

const isUsable = (value: unknown): value is string =>
  typeof value === 'string' && value.trim().length > 0;

/**
 * The configuration of the console, read from the document.
 *
 * A value that the service did not write, or that is not a string, is
 * ignored: the console falls back to the origin of the page instead of
 * calling an address that does not exist.
 */
export const readRuntimeConfig = (): ConsoleRuntimeConfig => {
  const holder = globalThis as unknown as RuntimeConfigHolder;
  const written = holder.__HODEI_CONSOLE_CONFIG__ ?? {};

  return {
    apiBaseUrl: isUsable(written.apiBaseUrl)
      ? written.apiBaseUrl.trim()
      : DEFAULT_API_BASE_URL,
    openApiBaseUrl: isUsable(written.openApiBaseUrl)
      ? written.openApiBaseUrl.trim()
      : DEFAULT_OPEN_API_BASE_URL,
    basePath: isUsable(written.basePath)
      ? written.basePath.trim()
      : DEFAULT_BASE_PATH,
    version: isUsable(written.version) ? written.version.trim() : '',
  };
};

/** The address of the API that the console calls. */
export const apiBaseUrl = (): string => readRuntimeConfig().apiBaseUrl;

/** The address of the registry of the OpenAPI descriptions. */
export const openApiBaseUrl = (): string => readRuntimeConfig().openApiBaseUrl;
