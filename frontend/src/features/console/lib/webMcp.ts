/**
 * The WebMCP pilot (HSP-531): read-only tools derived from the
 * single action registry (`actionRegistry`), never from a parallel
 * definition of titles, descriptions or requirements.
 *
 * A registry entry becomes a tool here only when all of these
 * hold: it declares a `command` destination, its requirement is
 * plain `authenticated`, and this adapter binds an executor to its
 * `commandId`. Every binding below is a read the console already
 * performs through `consoleApi` (search, package detail,
 * capabilities, account usage, artifact usage); no write — no
 * create, promote, policy or freeze — has a binding, so no write
 * can be registered even if a future entry declares a command.
 * Entries gated as `administrative` or `serverDecided` are excluded
 * for the same reason: the pilot promises signed-in reads only,
 * and the service still decides each call in place.
 *
 * The page session is the only authority. Executors resolve
 * availability at call time with `resolveActionAvailability` and
 * the same signals the screens and the palette use, they call the
 * API client directly (no new credential, nothing cached by this
 * module: a result lives only in the answer of that one call), and
 * a refusal comes back as a tool error carrying the console's own
 * failure message for its kind — for a validation refusal, the
 * server's precise wording for this caller's own request, as the
 * console already shows it — and the request's correlation id,
 * which is an identifier of the request, not account data; the
 * refused body's remaining data never travels back through the
 * tool, so nothing a denied read might name for another principal
 * can leak that way.
 *
 * The runtime is feature-detected strictly. The emerging WebMCP
 * surface exposes `document.modelContext.registerTool` (the
 * `navigator.modelContext` getter it replaced was removed in
 * Chrome 152, so detection falls back to it only on older
 * runtimes); where neither exists (an ordinary browser today)
 * detection finds nothing, registration is a no-op and the
 * console behaves exactly as it did without this module: no
 * call, no element, no error.
 * The types below are the minimum this adapter uses, declared
 * locally on purpose: the standard is still emerging and no
 * experimental types package is worth a dependency for five calls.
 */

import * as api from '../api/consoleApi';
import type { SearchParams } from '../api/consoleApi';
import { failureOf, type FailureKind } from '../api/errors';
import type {
  AccountUsage,
  ArtifactUsage,
  Capabilities,
  PackageView,
  SearchPage,
} from '../api/types';
import {
  ACTION_REGISTRY,
  requirementLabel,
  resolveActionAvailability,
  type ActionAvailabilitySignals,
  type ConsoleAction,
} from './actionRegistry';
import { buildCapabilityMatrix, countCellsByState } from './capabilityMatrix';
import { normalizeDigestFilter } from './packageReference';

/** One input property of a tool, as the agent runtime reads it. */
export interface WebMcpSchemaProperty {
  type: 'string' | 'integer';
  description?: string;
  minLength?: number;
  minimum?: number;
}

/** The JSON-schema-shaped input declaration of a tool. */
export interface WebMcpInputSchema {
  type: 'object';
  properties: Readonly<Record<string, WebMcpSchemaProperty>>;
  required?: readonly string[];
  additionalProperties?: false;
}

/**
 * Tool annotations in the MCP sense: what a runtime may assume
 * about calling the tool. The pilot is read-only by construction,
 * so every tool declares exactly that and nothing more.
 */
export interface WebMcpToolAnnotations {
  readOnlyHint: true;
  destructiveHint: false;
  idempotentHint: true;
  openWorldHint: false;
}

/** The answer of a tool execution, in the MCP content shape. */
export interface WebMcpToolResult {
  content: { type: 'text'; text: string }[];
  structuredContent?: unknown;
  isError?: boolean;
}

/** One registrable WebMCP tool. */
export interface WebMcpToolDefinition {
  name: string;
  title: string;
  description: string;
  inputSchema: WebMcpInputSchema;
  annotations: WebMcpToolAnnotations;
  execute: (input: Record<string, unknown>) => Promise<WebMcpToolResult>;
}

/** Registration options of the current runtime: the batch signal. */
export interface WebMcpRegisterToolOptions {
  signal?: AbortSignal;
}

/** The slice of `document.modelContext` this adapter uses. */
export interface WebMcpModelContextLike {
  registerTool: (
    tool: WebMcpToolDefinition,
    options?: WebMcpRegisterToolOptions
  ) => Promise<unknown>;
  /**
   * Legacy removal by name, kept only as compatibility: current
   * runtimes removed it (Chrome 148) in favour of the signal.
   */
  unregisterTool?: (name: string) => unknown;
}

/**
 * The runtime, when the browser exposes one.
 *
 * Detection never throws and never guesses: anything short of an
 * object with a callable `registerTool` is absence, and absence is
 * the ordinary browser — the console simply has no tools there.
 */
export const detectWebMcpModelContext = (
  target: unknown = globalThis
): WebMcpModelContextLike | undefined => {
  try {
    if (target === null || typeof target !== 'object') return undefined;
    const host = target as {
      document?: { modelContext?: unknown };
      navigator?: { modelContext?: unknown };
    };
    const context = host.document?.modelContext ?? host.navigator?.modelContext;
    if (context === null || typeof context !== 'object') return undefined;
    const registerTool = (context as { registerTool?: unknown }).registerTool;
    if (typeof registerTool !== 'function') return undefined;
    return context as WebMcpModelContextLike;
  } catch {
    return undefined;
  }
};

/** A refusal this adapter raises before any call is made. */
class ToolDenial extends Error {
  readonly kind: FailureKind;
  constructor(kind: FailureKind, message: string) {
    super(message);
    this.kind = kind;
  }
}

const denial = (kind: FailureKind, message: string): ToolDenial =>
  new ToolDenial(kind, message);

/** An optional trimmed string argument, or a refusal of its type. */
const optionalString = (
  input: Record<string, unknown>,
  key: string
): string | undefined => {
  const value = input[key];
  if (value === undefined || value === null) return undefined;
  if (typeof value !== 'string') {
    throw denial('invalid', `${key} must be a string.`);
  }
  const trimmed = value.trim();
  return trimmed === '' ? undefined : trimmed;
};

const requiredString = (
  input: Record<string, unknown>,
  key: string
): string => {
  const value = optionalString(input, key);
  if (value === undefined) {
    throw denial('invalid', `${key} is required.`);
  }
  return value;
};

/** An optional integer argument at or above `minimum`, or a refusal. */
const optionalInteger = (
  input: Record<string, unknown>,
  key: string,
  minimum: number
): number | undefined => {
  const value = input[key];
  if (value === undefined || value === null) return undefined;
  if (
    typeof value !== 'number' ||
    !Number.isInteger(value) ||
    value < minimum
  ) {
    throw denial(
      'invalid',
      `${key} must be an integer of at least ${minimum}.`
    );
  }
  return value;
};

/** The reads this adapter can execute, exactly the console client. */
export interface WebMcpReadApi {
  search: (params: SearchParams, signal?: AbortSignal) => Promise<SearchPage>;
  packageDetail: (
    repository: string,
    path: string,
    signal?: AbortSignal
  ) => Promise<PackageView>;
  capabilities: (signal?: AbortSignal) => Promise<Capabilities>;
  accountUsage: (signal?: AbortSignal) => Promise<AccountUsage>;
  artifactUsage: (
    repository: string,
    digest: string,
    signal?: AbortSignal
  ) => Promise<ArtifactUsage>;
}

const defaultReadApi: WebMcpReadApi = {
  search: api.search,
  packageDetail: api.packageDetail,
  capabilities: api.capabilities,
  accountUsage: api.accountUsage,
  artifactUsage: api.artifactUsage,
};

/** How the console reads a text search (mirrors the browse screen). */
const MIN_SEARCH_TEXT_LENGTH = 3;

/** What a partial or malformed digest filter is missing. */
const DIGEST_FILTER_MESSAGE =
  'Enter a full digest: 64 hex (sha256) or 128 hex (sha512), with or without the prefix.';

interface ReadCommandBinding {
  inputSchema: WebMcpInputSchema;
  run: (
    readApi: WebMcpReadApi,
    input: Record<string, unknown>
  ) => Promise<unknown>;
}

const stringProperty = (
  description: string,
  extra: Partial<WebMcpSchemaProperty> = {}
): WebMcpSchemaProperty => ({ type: 'string', description, ...extra });

/**
 * The executor bindings, keyed by the registry's `commandId`.
 *
 * This table is the only place an operation is chosen, and it
 * holds reads only — the same calls the GUI screens make, with the
 * same parameters and the same client-side readings (text length,
 * canonical digest) the browse screen applies before asking.
 */
const READ_COMMAND_BINDINGS: Readonly<Record<string, ReadCommandBinding>> = {
  'artifact.search': {
    inputSchema: {
      type: 'object',
      properties: {
        repository: stringProperty('Repository to search within.'),
        package: stringProperty('Package name to match.'),
        version: stringProperty('Version to match.'),
        digest: stringProperty(
          'Full digest: 64 hex (sha256) or 128 hex (sha512), with or without the prefix.'
        ),
        tag: stringProperty('Tag to match.'),
        attribute: stringProperty('Attribute filter as the API reads it.'),
        text: stringProperty('Free text to find; at least 3 characters.', {
          minLength: MIN_SEARCH_TEXT_LENGTH,
        }),
        limit: {
          type: 'integer',
          description: 'Maximum hits to return.',
          minimum: 1,
        },
        offset: { type: 'integer', description: 'Hits to skip.', minimum: 0 },
      },
      additionalProperties: false,
    },
    run: async (readApi, input) => {
      const text = optionalString(input, 'text');
      if (
        text !== undefined &&
        Array.from(text).length < MIN_SEARCH_TEXT_LENGTH
      ) {
        throw denial(
          'invalid',
          `Text search requires at least ${MIN_SEARCH_TEXT_LENGTH} characters.`
        );
      }
      const rawDigest = optionalString(input, 'digest');
      let digest: string | undefined;
      if (rawDigest !== undefined) {
        const normalized = normalizeDigestFilter(rawDigest);
        if (normalized.kind === 'invalid') {
          throw denial('invalid', DIGEST_FILTER_MESSAGE);
        }
        if (normalized.kind === 'valid') {
          digest = normalized.canonical;
        }
      }
      return readApi.search({
        repository: optionalString(input, 'repository'),
        package: optionalString(input, 'package'),
        version: optionalString(input, 'version'),
        digest,
        tag: optionalString(input, 'tag'),
        attribute: optionalString(input, 'attribute'),
        text,
        limit: optionalInteger(input, 'limit', 1),
        offset: optionalInteger(input, 'offset', 0),
      });
    },
  },
  'artifact.detail': {
    inputSchema: {
      type: 'object',
      properties: {
        repository: stringProperty('Repository of the artifact.'),
        path: stringProperty(
          'Asset path of the artifact inside the repository.'
        ),
        asset_path: stringProperty(
          'Alias of `path`: asset path of the artifact inside the repository.'
        ),
      },
      required: ['repository', 'path'],
      additionalProperties: false,
    },
    run: async (readApi, input) => {
      const repository = requiredString(input, 'repository');
      const path =
        optionalString(input, 'path') ??
        optionalString(input, 'asset_path') ??
        requiredString(input, 'path');
      return readApi.packageDetail(repository, path);
    },
  },
  'deployment.capabilities': {
    inputSchema: {
      type: 'object',
      properties: {},
      additionalProperties: false,
    },
    run: async readApi => {
      const capabilities = await readApi.capabilities();
      const cells = buildCapabilityMatrix(capabilities);
      return { capabilities, cells, counts: countCellsByState(cells) };
    },
  },
  'account.usage': {
    inputSchema: {
      type: 'object',
      properties: {},
      additionalProperties: false,
    },
    run: async readApi => readApi.accountUsage(),
  },
  'artifact.usage': {
    inputSchema: {
      type: 'object',
      properties: {
        repository: stringProperty('Repository of the artifact.'),
        digest: stringProperty('Digest of the exact artifact.'),
      },
      required: ['repository', 'digest'],
      additionalProperties: false,
    },
    run: async (readApi, input) =>
      readApi.artifactUsage(
        requiredString(input, 'repository'),
        requiredString(input, 'digest')
      ),
  },
};

/** The machine name of a command as a tool name: dots become underscores. */
export const webMcpToolNameOf = (commandId: string): string =>
  commandId.replace(/[^a-zA-Z0-9_-]+/g, '_');

/** What building or registering the tools needs from the page. */
export interface WebMcpToolsOptions {
  /** The registry to derive from; the real one unless a test says so. */
  actions?: readonly ConsoleAction[];
  /** The read client; the console client unless a test says so. */
  readApi?: WebMcpReadApi;
  /** The live availability signals, read again at every execution. */
  getSignals: () => ActionAvailabilitySignals;
  /** Whether the page session is signed in, read again at execution. */
  isSignedIn: () => boolean;
}

const toolError = (message: string, kind?: string): WebMcpToolResult => ({
  content: [
    {
      type: 'text',
      text: kind !== undefined ? `${message} (${kind}).` : message,
    },
  ],
  isError: true,
});

/**
 * The read tools the registry yields, in registry order.
 *
 * The join is the whole derivation: an entry contributes its id
 * (as the tool name, through its `commandId`), its title, its
 * description, its keywords and its requirement label, and this
 * adapter contributes only the executor and the input schema. An
 * entry that is not an `authenticated` command, or whose command
 * has no read binding, contributes nothing.
 */
export const buildWebMcpReadTools = (
  options: WebMcpToolsOptions
): WebMcpToolDefinition[] => {
  const actions = options.actions ?? ACTION_REGISTRY;
  const readApi = options.readApi ?? defaultReadApi;
  const tools: WebMcpToolDefinition[] = [];

  for (const action of actions) {
    if (action.destination.kind !== 'command') continue;
    if (action.requirement.kind !== 'authenticated') continue;
    const binding = READ_COMMAND_BINDINGS[action.destination.commandId];
    if (!binding) continue;

    tools.push({
      name: webMcpToolNameOf(action.destination.commandId),
      title: action.title,
      description:
        `${action.description} Search terms: ${action.keywords.join(', ')}. ` +
        requirementLabel(action.requirement),
      inputSchema: binding.inputSchema,
      annotations: {
        readOnlyHint: true,
        destructiveHint: false,
        idempotentHint: true,
        openWorldHint: false,
      },
      execute: async input => {
        if (!options.isSignedIn()) {
          return toolError(
            'Your credential is not valid. Sign in again.',
            'unauthenticated'
          );
        }
        const availability = resolveActionAvailability(
          action,
          options.getSignals()
        );
        if (availability.state === 'blocked') {
          return toolError(availability.reason);
        }
        try {
          const data = await binding.run(readApi, input ?? {});
          return {
            content: [{ type: 'text', text: JSON.stringify(data) ?? '' }],
            structuredContent: data,
          };
        } catch (error) {
          if (error instanceof ToolDenial) {
            return toolError(error.message, error.kind);
          }
          // The console's own failure reading: a refusal keeps the
          // message for its kind (the server's precise wording only
          // for a validation refusal of this caller's own request)
          // and the correlation id, which is not account data; the
          // refused body's remaining data never travels back, so
          // nothing a denied read might name for another principal
          // can leak through the tool.
          const failure = failureOf(error);
          return toolError(
            failure.message +
              (failure.correlationId
                ? ` Correlation: ${failure.correlationId}.`
                : ''),
            failure.kind
          );
        }
      },
    });
  }

  return tools;
};

/** Registration options: the tools' inputs plus the runtime to use. */
export interface RegisterWebMcpReadToolsOptions extends WebMcpToolsOptions {
  /**
   * The context to register on. Omitted means detect it from the
   * page's `document` (or the legacy `navigator`); `null` means
   * there is none, for callers that already detected absence and
   * want no second look.
   */
  context?: WebMcpModelContextLike | null;
}

/**
 * Registers the derived read tools on the runtime, when there is
 * one and a session is open, and returns the disposal that removes
 * them again by aborting the batch's signal (and, on an older
 * runtime that still offers it, by name).
 *
 * Absence — no runtime, a signed-out page, a runtime that refuses
 * a tool synchronously or by rejecting its registration promise —
 * changes nothing observable: the returned disposal is a no-op or
 * removes only what was registered, and no error escapes.
 */
export const registerWebMcpReadTools = (
  options: RegisterWebMcpReadToolsOptions
): (() => void) => {
  const context =
    options.context === undefined
      ? detectWebMcpModelContext()
      : options.context;
  if (!context) return () => undefined;
  if (!options.isSignedIn()) return () => undefined;

  // One controller per batch: aborting it is the current runtime's
  // removal (Chrome 148 removed `unregisterTool` in its favour).
  const controller = new AbortController();
  const registeredNames: string[] = [];
  for (const tool of buildWebMcpReadTools(options)) {
    try {
      const returned = context.registerTool(tool, {
        signal: controller.signal,
      });
      registeredNames.push(tool.name);
      // Current runtimes return a promise (Chrome 151): a refusal
      // lands asynchronously and must neither surface as an
      // unhandled rejection nor take the batch's other tools, the
      // registration or the page down with it. `Promise.resolve`
      // also absorbs the non-promise return of older runtimes.
      void Promise.resolve(returned).catch(() => undefined);
    } catch {
      // One refused tool must not keep the others, let alone the page.
    }
  }

  let disposed = false;
  return () => {
    if (disposed) return;
    disposed = true;
    try {
      controller.abort();
    } catch {
      // Removal is best-effort; there is nothing else to undo.
    }
    // Compatibility only: an older runtime may still remove by name.
    if (typeof context.unregisterTool === 'function') {
      for (const name of registeredNames) {
        try {
          context.unregisterTool(name);
        } catch {
          // A runtime that already forgot the tool has nothing left.
        }
      }
    }
  };
};
