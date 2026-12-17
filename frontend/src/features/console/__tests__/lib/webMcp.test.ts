/**
 * The WebMCP read pilot (HSP-531) against the single registry.
 *
 * No real WebMCP runtime is available in this environment, so the
 * runtime here is a declared test double: `FakeModelContext`
 * stands in for `navigator.modelContext.registerTool` /
 * `unregisterTool` and records what was registered. That is the
 * limit AC5 names — the double proves derivation, execution and
 * denial, not that a shipping browser accepts the tools.
 *
 * What is measured: the tools are derived from `ACTION_REGISTRY`
 * command entries (id, title, description, keywords, requirement)
 * with read bindings only — no write entry can become a tool;
 * execution goes through the injected read client with the
 * console's own readings (text length, canonical digest) and the
 * registry's availability signals; a refusal (signed out, blocked,
 * or the service answering 401/403 through the client) returns an
 * error without the denied body's data; and absent runtime the
 * registration is a no-op that registers nothing.
 */

import { describe, expect, it, vi } from 'vitest';

import type { SearchParams } from '../../api/consoleApi';
import type {
  AccountUsage,
  ArtifactUsage,
  Capabilities,
  PackageView,
  SearchPage,
} from '../../api/types';
import {
  ACTION_REGISTRY,
  actionById,
  type ActionAvailabilitySignals,
  type ConsoleAction,
} from '../../lib/actionRegistry';
import {
  buildWebMcpReadTools,
  detectWebMcpModelContext,
  registerWebMcpReadTools,
  webMcpToolNameOf,
  type WebMcpModelContextLike,
  type WebMcpReadApi,
  type WebMcpToolDefinition,
  type WebMcpToolsOptions,
} from '../../lib/webMcp';

/** The declared stand-in for the page WebMCP runtime. */
class FakeModelContext implements WebMcpModelContextLike {
  readonly tools = new Map<string, WebMcpToolDefinition>();
  registerTool(tool: WebMcpToolDefinition): void {
    this.tools.set(tool.name, tool);
  }
  unregisterTool(name: string): void {
    this.tools.delete(name);
  }
}

const digestValue = 'a'.repeat(64);

const theSearchPage = {
  total: 1,
  more: false,
  limit: 20,
  offset: 0,
  results: [
    {
      repository: 'libs',
      format: 'pypi',
      asset_path: 'requests/2.32.3/requests-2.32.3.tar.gz',
      package_name: 'requests',
      package_version: '2.32.3',
      digest: { algorithm: 'sha256', value: digestValue },
      size_bytes: 2048,
      trust_state: 'trusted',
      updated_at: '2026-11-17T00:00:00Z',
    },
  ],
} satisfies SearchPage;

const thePackageView = {
  repository: 'libs',
  asset_path: 'requests/2.32.3/requests-2.32.3.tar.gz',
  package_name: 'requests',
  package_version: '2.32.3',
  digest: { algorithm: 'sha256', value: digestValue },
  size_bytes: 2048,
} as unknown as PackageView;

const theCapabilities = {
  formats: [{ name: 'pypi', modes: ['hosted'] }],
  declared_formats: [{ name: 'pypi', modes: ['hosted'] }],
} as unknown as Capabilities;

const theAccountUsage = { uploads: 3 } as unknown as AccountUsage;
const theArtifactUsage = { downloads: 7 } as unknown as ArtifactUsage;

const fakeReadApi = () => ({
  search: vi.fn(async (_params: SearchParams) => theSearchPage),
  packageDetail: vi.fn(async (_repository: string, _path: string) =>
    thePackageView
  ),
  capabilities: vi.fn(async () => theCapabilities),
  accountUsage: vi.fn(async () => theAccountUsage),
  artifactUsage: vi.fn(
    async (_repository: string, _digest: string) => theArtifactUsage
  ),
});

const signalsWith = (
  overrides: Partial<ActionAvailabilitySignals> = {}
): ActionAvailabilitySignals => ({
  administrativeCapability: 'granted',
  deploymentFeatures: {
    tokenManagement: 'available',
    profileManagement: 'available',
  },
  ...overrides,
});

const optionsWith = (
  readApi: WebMcpReadApi,
  overrides: Partial<WebMcpToolsOptions> = {}
): WebMcpToolsOptions => ({
  readApi,
  getSignals: () => signalsWith(),
  isSignedIn: () => true,
  ...overrides,
});

const expectedToolNames = [
  'artifact_search',
  'artifact_detail',
  'deployment_capabilities',
  'account_usage',
  'artifact_usage',
];

const toolByName = (tools: WebMcpToolDefinition[], name: string) => {
  const tool = tools.find(candidate => candidate.name === name);
  expect(tool, `tool ${name} is derived`).toBeDefined();
  return tool!;
};

describe('WebMCP read tools derived from the single registry', () => {
  it('derives exactly the five read commands, in registry order', () => {
    const tools = buildWebMcpReadTools(optionsWith(fakeReadApi()));

    expect(tools.map(tool => tool.name)).toEqual(expectedToolNames);
    // The names are the registry commandIds, one transformation only.
    const commandIds = ACTION_REGISTRY.flatMap(action =>
      action.destination.kind === 'command'
        ? [action.destination.commandId]
        : []
    );
    expect(tools.map(tool => tool.name)).toEqual(
      commandIds.map(webMcpToolNameOf)
    );
  });

  it('takes title, description, keywords and requirement from the registry entry', () => {
    const tools = buildWebMcpReadTools(optionsWith(fakeReadApi()));

    for (const action of ACTION_REGISTRY) {
      if (action.destination.kind !== 'command') continue;
      const tool = toolByName(
        tools,
        webMcpToolNameOf(action.destination.commandId)
      );
      expect(tool.title).toBe(action.title);
      expect(tool.description).toContain(action.description);
      for (const keyword of action.keywords) {
        expect(tool.description).toContain(keyword);
      }
      expect(tool.description).toContain('Available when signed in');
      expect(tool.annotations).toEqual({
        readOnlyHint: true,
        destructiveHint: false,
        idempotentHint: true,
        openWorldHint: false,
      });
    }
  });

  it('registers no write: create, freeze, configure, publishers and promote stay out', () => {
    const tools = buildWebMcpReadTools(optionsWith(fakeReadApi()));
    const names = tools.map(tool => tool.name);

    for (const writeId of [
      'action.repository.create',
      'action.repository.freeze',
      'action.repository.configure',
      'action.publisher.manage',
      'action.artifact.promote',
      'page.policyStudio',
      'page.accessPolicies',
    ]) {
      const action = actionById(writeId);
      expect(action, `${writeId} is declared`).toBeDefined();
      if (action!.destination.kind === 'command') {
        expect(names).not.toContain(
          webMcpToolNameOf(action!.destination.commandId)
        );
      }
    }
    expect(names).not.toContain('repository_create');
    expect(names).not.toContain('artifact_promote');
  });

  it('excludes a command whose requirement is not plain authentication, even with a bound commandId', () => {
    const search = actionById('action.artifact.search')!;
    const asAdmin: ConsoleAction = {
      ...search,
      id: 'action.artifact.search.adminClone',
      requirement: { kind: 'administrative' },
    };
    const asServerDecided: ConsoleAction = {
      ...search,
      id: 'action.artifact.search.serverClone',
      requirement: { kind: 'serverDecided', detail: 'The service decides' },
    };
    const asFeature: ConsoleAction = {
      ...search,
      id: 'action.artifact.search.featureClone',
      requirement: { kind: 'deploymentFeature', feature: 'tokenManagement' },
    };
    const unbound: ConsoleAction = {
      ...search,
      id: 'action.repository.create.clone',
      destination: { kind: 'command', commandId: 'repository.create' },
    };

    const tools = buildWebMcpReadTools(
      optionsWith(fakeReadApi(), {
        actions: [asAdmin, asServerDecided, asFeature, unbound],
      })
    );

    expect(tools).toEqual([]);
  });
});

describe('WebMCP read tool execution', () => {
  it('searches through the read client with the console readings applied', async () => {
    const readApi = fakeReadApi();
    const tools = buildWebMcpReadTools(optionsWith(readApi));
    const search = toolByName(tools, 'artifact_search');

    const result = await search.execute({
      repository: ' libs ',
      text: '  hello ',
      digest: 'A'.repeat(64),
      limit: 5,
    });

    expect(readApi.search).toHaveBeenCalledWith({
      repository: 'libs',
      package: undefined,
      version: undefined,
      digest: `sha256:${digestValue}`,
      tag: undefined,
      attribute: undefined,
      text: 'hello',
      limit: 5,
      offset: undefined,
    });
    expect(result.isError).toBeUndefined();
    expect(result.structuredContent).toEqual(theSearchPage);
    expect(result.content[0]?.text).toContain('"total":1');
  });

  it('refuses a text below the console minimum without asking', async () => {
    const readApi = fakeReadApi();
    const search = toolByName(
      buildWebMcpReadTools(optionsWith(readApi)),
      'artifact_search'
    );

    const result = await search.execute({ text: 'ab' });

    expect(result.isError).toBe(true);
    expect(result.content[0]?.text).toContain('at least 3 characters');
    expect(result.structuredContent).toBeUndefined();
    expect(readApi.search).not.toHaveBeenCalled();
  });

  it('refuses a malformed digest without asking', async () => {
    const readApi = fakeReadApi();
    const search = toolByName(
      buildWebMcpReadTools(optionsWith(readApi)),
      'artifact_search'
    );

    const result = await search.execute({ digest: 'sha256:not-hex' });

    expect(result.isError).toBe(true);
    expect(result.content[0]?.text).toContain('full digest');
    expect(readApi.search).not.toHaveBeenCalled();
  });

  it('views one artifact detail by repository and path', async () => {
    const readApi = fakeReadApi();
    const detail = toolByName(
      buildWebMcpReadTools(optionsWith(readApi)),
      'artifact_detail'
    );

    const byPath = await detail.execute({
      repository: 'libs',
      path: 'requests/2.32.3/requests-2.32.3.tar.gz',
    });
    const byAssetPath = await detail.execute({
      repository: 'libs',
      asset_path: 'requests/2.32.3/requests-2.32.3.tar.gz',
    });

    expect(readApi.packageDetail).toHaveBeenCalledTimes(2);
    expect(readApi.packageDetail).toHaveBeenCalledWith(
      'libs',
      'requests/2.32.3/requests-2.32.3.tar.gz'
    );
    expect(byPath.structuredContent).toEqual(thePackageView);
    expect(byAssetPath.structuredContent).toEqual(thePackageView);

    const missing = await detail.execute({ path: 'x.tar.gz' });
    expect(missing.isError).toBe(true);
    expect(missing.content[0]?.text).toContain('repository is required');
    expect(readApi.packageDetail).toHaveBeenCalledTimes(2);
  });

  it('answers capabilities as served, with the coverage matrix counts', async () => {
    const readApi = fakeReadApi();
    const capabilitiesTool = toolByName(
      buildWebMcpReadTools(optionsWith(readApi)),
      'deployment_capabilities'
    );

    const result = await capabilitiesTool.execute({});

    expect(readApi.capabilities).toHaveBeenCalledTimes(1);
    const structured = result.structuredContent as {
      counts: Record<string, number>;
      cells: { format: string; mode: string; state: string }[];
    };
    expect(structured.counts).toEqual({
      served: 1,
      degraded: 0,
      unsupported: 0,
    });
    expect(structured.cells).toEqual([
      expect.objectContaining({
        format: 'pypi',
        mode: 'hosted',
        state: 'served',
      }),
    ]);
  });

  it('reads account usage and artifact usage through the same client', async () => {
    const readApi = fakeReadApi();
    const tools = buildWebMcpReadTools(optionsWith(readApi));

    const account = await toolByName(tools, 'account_usage').execute({});
    const artifact = await toolByName(tools, 'artifact_usage').execute({
      repository: 'libs',
      digest: `sha256:${digestValue}`,
    });

    expect(account.structuredContent).toEqual(theAccountUsage);
    expect(readApi.artifactUsage).toHaveBeenCalledWith(
      'libs',
      `sha256:${digestValue}`
    );
    expect(artifact.structuredContent).toEqual(theArtifactUsage);
  });
});

describe('WebMCP denial without leaked content', () => {
  it('denies every tool without a signed-in session and asks for nothing', async () => {
    const readApi = fakeReadApi();
    const tools = buildWebMcpReadTools(
      optionsWith(readApi, { isSignedIn: () => false })
    );

    for (const tool of tools) {
      const result = await tool.execute({
        repository: 'libs',
        path: 'x.tar.gz',
        digest: `sha256:${digestValue}`,
        text: 'hello',
      });
      expect(result.isError, tool.name).toBe(true);
      expect(result.content[0]?.text).toContain('Sign in again');
      expect(result.structuredContent).toBeUndefined();
    }
    expect(readApi.search).not.toHaveBeenCalled();
    expect(readApi.packageDetail).not.toHaveBeenCalled();
    expect(readApi.capabilities).not.toHaveBeenCalled();
    expect(readApi.accountUsage).not.toHaveBeenCalled();
    expect(readApi.artifactUsage).not.toHaveBeenCalled();
  });

  it('propagates a 403 as a denial carrying no data from the refused body', async () => {
    const readApi = fakeReadApi();
    readApi.search.mockRejectedValueOnce({
      response: {
        status: 403,
        data: {
          message: 'secret-other-principal',
          correlation_id: 'corr-denied-1',
        },
      },
    });
    const search = toolByName(
      buildWebMcpReadTools(optionsWith(readApi)),
      'artifact_search'
    );

    const result = await search.execute({ text: 'hello' });

    expect(result.isError).toBe(true);
    expect(result.content[0]?.text).toContain('You are not allowed');
    expect(result.content[0]?.text).toContain('permission');
    expect(result.content[0]?.text).toContain('corr-denied-1');
    expect(result.content[0]?.text).not.toContain('secret-other-principal');
    expect(result.structuredContent).toBeUndefined();
  });

  it('propagates a 401 as a denial carrying no data from the refused body', async () => {
    const readApi = fakeReadApi();
    readApi.packageDetail.mockRejectedValueOnce({
      response: {
        status: 401,
        data: { message: 'secret-session-detail' },
      },
    });
    const detail = toolByName(
      buildWebMcpReadTools(optionsWith(readApi)),
      'artifact_detail'
    );

    const result = await detail.execute({
      repository: 'libs',
      path: 'x.tar.gz',
    });

    expect(result.isError).toBe(true);
    expect(result.content[0]?.text).toContain('Sign in again');
    expect(result.content[0]?.text).not.toContain('secret-session-detail');
    expect(result.structuredContent).toBeUndefined();
  });
});

describe('WebMCP registration and absence of runtime', () => {
  it('registers the derived tools on a present runtime and removes them on disposal', () => {
    const context = new FakeModelContext();
    const dispose = registerWebMcpReadTools({
      ...optionsWith(fakeReadApi()),
      context,
    });

    expect([...context.tools.keys()]).toEqual(expectedToolNames);

    dispose();
    expect(context.tools.size).toBe(0);

    // Disposal is idempotent: a second call removes nothing more.
    dispose();
    expect(context.tools.size).toBe(0);
  });

  it('registers nothing on a signed-out page', () => {
    const context = new FakeModelContext();
    const dispose = registerWebMcpReadTools({
      ...optionsWith(fakeReadApi(), { isSignedIn: () => false }),
      context,
    });

    expect(context.tools.size).toBe(0);
    expect(() => dispose()).not.toThrow();
  });

  it('keeps the remaining tools when the runtime refuses one', () => {
    const context = new FakeModelContext();
    const refusing: WebMcpModelContextLike = {
      registerTool: tool => {
        if (tool.name === 'artifact_search') {
          throw new Error('runtime refuses this tool');
        }
        context.registerTool(tool);
      },
      unregisterTool: name => context.unregisterTool(name),
    };

    const dispose = registerWebMcpReadTools({
      ...optionsWith(fakeReadApi()),
      context: refusing,
    });

    expect([...context.tools.keys()]).toEqual(
      expectedToolNames.filter(name => name !== 'artifact_search')
    );
    dispose();
    expect(context.tools.size).toBe(0);
  });

  it('detects absence strictly: no modelContext, no registerTool, no runtime', () => {
    expect(detectWebMcpModelContext({})).toBeUndefined();
    expect(detectWebMcpModelContext({ navigator: {} })).toBeUndefined();
    expect(
      detectWebMcpModelContext({ navigator: { modelContext: {} } })
    ).toBeUndefined();
    expect(
      detectWebMcpModelContext({
        navigator: { modelContext: { registerTool: 'not-a-function' } },
      })
    ).toBeUndefined();
    const present = { registerTool: () => undefined };
    expect(
      detectWebMcpModelContext({ navigator: { modelContext: present } })
    ).toBe(present);
    // A throwing accessor is absence too, never an error to the page.
    const throwing = {
      get navigator() {
        throw new Error('denied');
      },
    };
    expect(detectWebMcpModelContext(throwing)).toBeUndefined();
  });

  it('is a no-op without a runtime: nothing registered, disposal safe', () => {
    const dispose = registerWebMcpReadTools({
      ...optionsWith(fakeReadApi()),
      context: null,
    });
    expect(() => {
      dispose();
      dispose();
    }).not.toThrow();
  });
});
