/**
 * The WebMCP bridge in the authenticated layout (HSP-531).
 *
 * The runtime is again a declared test double in the current
 * shape, standing in for `document.modelContext` and removing a
 * tool only when its registration signal aborts — no real WebMCP
 * browser is available in this environment. What is measured is
 * the bridge contract:
 * absent runtime, the component renders and asks for nothing (the
 * ordinary browser); present runtime but signed out, nothing is
 * registered and nothing is asked; present runtime and signed in,
 * the registry's read tools register; and the registration
 * follows the session — sign-in registers, sign-out removes.
 */

import { http, HttpResponse } from 'msw';
import { act, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';
import { useAuthStore } from '@/shared/stores/auth.store';

import { WebMcpTools } from '../../components/WebMcpTools';
import type {
  WebMcpModelContextLike,
  WebMcpRegisterToolOptions,
  WebMcpToolDefinition,
} from '../../lib/webMcp';

/** The declared stand-in for the page WebMCP runtime, current shape. */
class FakeModelContext implements WebMcpModelContextLike {
  readonly tools = new Map<string, WebMcpToolDefinition>();
  async registerTool(
    tool: WebMcpToolDefinition,
    options?: WebMcpRegisterToolOptions
  ): Promise<void> {
    options?.signal?.addEventListener(
      'abort',
      () => {
        this.tools.delete(tool.name);
      },
      { once: true }
    );
    this.tools.set(tool.name, tool);
  }
}

const expectedToolNames = [
  'artifact_search',
  'artifact_detail',
  'deployment_capabilities',
  'account_usage',
  'artifact_usage',
];

let capabilitiesCalls = 0;

const installRuntime = (context: FakeModelContext): void => {
  Object.defineProperty(window.document, 'modelContext', {
    value: context,
    configurable: true,
  });
};

const removeRuntime = (): void => {
  Reflect.deleteProperty(window.document, 'modelContext');
};

const setSession = (signedIn: boolean): void => {
  act(() => {
    useAuthStore.setState(state => ({
      token: signedIn ? 'webmcp-test-token' : null,
      isAuthenticated: signedIn,
      user: signedIn ? ({ id: 'user-1' } as never) : null,
      sessionEpoch: state.sessionEpoch + 1,
    }));
  });
};

beforeEach(() => {
  capabilitiesCalls = 0;
  server.use(
    http.get('/api/v1/capabilities', () => {
      capabilitiesCalls += 1;
      return HttpResponse.json({
        deployment: {
          token_management: true,
          profile_management: true,
        },
        actions: [],
        formats: [],
      });
    })
  );
});

afterEach(() => {
  removeRuntime();
  useAuthStore.setState({
    administrativeCapability: 'unknown',
    token: null,
    user: null,
    isAuthenticated: false,
  });
});

describe('WebMcpTools bridge', () => {
  it('renders and asks for nothing without a WebMCP runtime, signed in', async () => {
    removeRuntime();
    setSession(true);

    const { container } = render(<WebMcpTools />);
    // Let any effect run: absence must stay absence.
    await waitFor(() => expect(container.childElementCount).toBe(0));

    expect(capabilitiesCalls).toBe(0);
    expect(container.childElementCount).toBe(0);
  });

  it('registers nothing and asks for nothing while signed out, runtime present', async () => {
    const context = new FakeModelContext();
    installRuntime(context);
    setSession(false);

    render(<WebMcpTools />);

    expect(context.tools.size).toBe(0);
    expect(capabilitiesCalls).toBe(0);
  });

  it('registers the registry read tools when the runtime and a session are present', async () => {
    const context = new FakeModelContext();
    installRuntime(context);
    setSession(true);

    render(<WebMcpTools />);

    await waitFor(() =>
      expect([...context.tools.keys()]).toEqual(expectedToolNames)
    );
    expect(capabilitiesCalls).toBeGreaterThan(0);
  });

  it('follows the session: sign-in registers, sign-out removes every tool', async () => {
    const context = new FakeModelContext();
    installRuntime(context);
    setSession(false);

    render(<WebMcpTools />);
    expect(context.tools.size).toBe(0);

    setSession(true);
    await waitFor(() =>
      expect([...context.tools.keys()]).toEqual(expectedToolNames)
    );

    setSession(false);
    await waitFor(() => expect(context.tools.size).toBe(0));
  });

  it('a registered tool executes through the page session and denies after sign-out', async () => {
    const context = new FakeModelContext();
    installRuntime(context);
    setSession(true);
    const searchSpy = vi.fn();

    server.use(
      http.get('/api/v1/search', ({ request }) => {
        searchSpy(new URL(request.url).searchParams.get('text'));
        return HttpResponse.json({
          total: 0,
          more: false,
          limit: 20,
          offset: 0,
          results: [],
        });
      })
    );

    render(<WebMcpTools />);
    await waitFor(() =>
      expect([...context.tools.keys()]).toEqual(expectedToolNames)
    );
    const tool = context.tools.get('artifact_search')!;

    const allowed = await tool.execute({ text: 'hello' });
    expect(allowed.isError).toBeUndefined();
    expect(searchSpy).toHaveBeenCalledWith('hello');

    setSession(false);
    const denied = await tool.execute({ text: 'hello' });
    expect(denied.isError).toBe(true);
    expect(denied.content[0]?.text).toContain('Sign in again');
    expect(denied.structuredContent).toBeUndefined();
    expect(searchSpy).toHaveBeenCalledTimes(1);
  });
});
