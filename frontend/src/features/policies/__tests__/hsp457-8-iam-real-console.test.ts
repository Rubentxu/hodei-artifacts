import { http, HttpResponse } from 'msw';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import { iamPolicyService } from '../services/policyApi';
import { tokenService } from '@/features/tokens/services/tokenApi';
import { useAuthStore } from '@/shared/stores/auth.store';
import { server } from '@/shared/test/mocks/server';
import type { User } from '@/shared/types';
import type { components, paths } from '@/shared/types/api-contract.generated';

type ListResponse =
  paths['/api/v1/iam/policies']['get']['responses'][200]['content']['application/json'];
type GetResponse =
  paths['/api/v1/iam/policies/get']['post']['responses'][200]['content']['application/json'];
type CreateResponse =
  paths['/api/v1/iam/policies']['post']['responses'][200]['content']['application/json'];
type UpdateResponse =
  paths['/api/v1/iam/policies/update']['put']['responses'][200]['content']['application/json'];
type DeleteResponse =
  paths['/api/v1/iam/policies/delete']['delete']['responses'][200]['content']['application/json'];
type GetBody = components['schemas']['GetPolicyRequest'];
type CreateBody = components['schemas']['CreatePolicyRequest'];
type UpdateBody = components['schemas']['UpdatePolicyRequest'];
type DeleteBody = components['schemas']['DeletePolicyRequest'];
type IamErrorBody = components['schemas']['IamErrorBody'];

interface ObservedRequest {
  method: string;
  pathname: string;
  query: string;
  authorization: string | null;
  body: unknown;
}

const sessionUser: User = {
  id: 'principal-a',
  email: 'alice@example.org',
  name: 'Alice',
  role: 'admin',
  createdAt: '2026-01-01T00:00:00Z',
};

const signIn = () => {
  useAuthStore.getState().login(sessionUser, 'session-token');
};

const summary = {
  hrn: 'hrn:hodei:iam::acme:policy/sample',
  name: 'sample',
  description: null,
};

// Every HTTP request the console emits while a test runs is counted, so a
// test can state the requests it allows and the ones it forbids.
let wireRequests = 0;
const countWireRequest = () => {
  wireRequests += 1;
};

// Records the request exactly as the console put it on the wire, then
// answers with the response the test chose.
let wire: ObservedRequest | null = null;
const recorded = async (
  request: Request,
  respond: () => Response
): Promise<Response> => {
  const url = new URL(request.url);
  const text = await request.text();
  wire = {
    method: request.method,
    pathname: url.pathname,
    query: url.search,
    authorization: request.headers.get('authorization'),
    body: text ? JSON.parse(text) : null,
  };
  return respond();
};

beforeEach(() => {
  wireRequests = 0;
  wire = null;
  server.events.on('request:start', countWireRequest);
});

afterEach(() => {
  server.events.removeListener('request:start', countWireRequest);
  useAuthStore.getState().logout();
});

describe('IAM policies on the real console wire', () => {
  it('lists policies by paging the served operation with the session credential', async () => {
    signIn();
    const first: ListResponse = {
      policies: [summary],
      page_info: {
        has_next_page: true,
        has_previous_page: false,
        total_count: 2,
      },
    };
    const second: ListResponse = {
      policies: [{ ...summary, hrn: 'hrn:hodei:iam::acme:policy/other' }],
      page_info: {
        has_next_page: false,
        has_previous_page: true,
        total_count: 2,
      },
    };
    const calls: string[] = [];
    server.use(
      http.get('/api/v1/iam/policies', ({ request }) => {
        const url = new URL(request.url);
        calls.push(
          `${request.method} ${url.pathname}${url.search} auth=${request.headers.get('authorization') ?? 'none'}`
        );
        const offset = Number(url.searchParams.get('offset'));
        return HttpResponse.json(offset === 0 ? first : second);
      })
    );

    const policies = await iamPolicyService.list();

    expect(calls).toEqual([
      'GET /api/v1/iam/policies?limit=50&offset=0 auth=Bearer session-token',
      'GET /api/v1/iam/policies?limit=50&offset=1 auth=Bearer session-token',
    ]);
    expect(policies).toHaveLength(2);
  });

  it('gets one policy through the dedicated read operation and answers only with what the API returned', async () => {
    signIn();
    const body: GetBody = { policy_hrn: summary.hrn };
    const answer: GetResponse = {
      ...summary,
      content: 'permit(principal, action, resource);',
      attached_principals: ['hrn:hodei:iam::acme:user/alice'],
    };
    server.use(
      http.post('/api/v1/iam/policies/get', ({ request }) =>
        recorded(request, () => HttpResponse.json(answer))
      )
    );

    const policy = await iamPolicyService.get(summary.hrn);

    expect(wire).toMatchObject({
      method: 'POST',
      pathname: '/api/v1/iam/policies/get',
      authorization: 'Bearer session-token',
      body,
    });
    expect(policy).toEqual(answer);
    expect(policy).not.toHaveProperty('isActive');
    expect(policy).not.toHaveProperty('id');
  });

  it('creates a policy with the full served contract body and no invented fields', async () => {
    signIn();
    const body: CreateBody = {
      policy_id: 'sample',
      policy_content: 'permit(principal, action, resource);',
      description: 'first policy',
      attached_principals: ['hrn:hodei:iam::acme:user/alice'],
    };
    const answer: CreateResponse = {
      hrn: summary.hrn,
      content: body.policy_content,
      description: body.description ?? null,
      attached_principals: body.attached_principals ?? [],
    };
    server.use(
      http.post('/api/v1/iam/policies', ({ request }) =>
        recorded(request, () => HttpResponse.json(answer))
      )
    );

    const result = await iamPolicyService.create(
      body.policy_id,
      body.policy_content,
      body.description ?? '',
      body.attached_principals ?? []
    );

    expect(wire).toMatchObject({
      method: 'POST',
      pathname: '/api/v1/iam/policies',
      authorization: 'Bearer session-token',
      body,
    });
    expect(result).toEqual(answer);
  });

  it('updates a policy through the served update operation', async () => {
    signIn();
    const body: UpdateBody = {
      policy_hrn: summary.hrn,
      policy_content: 'forbid(principal, action, resource);',
      description: 'rewritten',
    };
    const answer: UpdateResponse = {
      hrn: summary.hrn,
      content: body.policy_content,
      description: body.description ?? null,
    };
    server.use(
      http.put('/api/v1/iam/policies/update', ({ request }) =>
        recorded(request, () => HttpResponse.json(answer))
      )
    );

    const result = await iamPolicyService.update(
      body.policy_hrn,
      body.policy_content,
      body.description ?? ''
    );

    expect(wire).toMatchObject({
      method: 'PUT',
      pathname: '/api/v1/iam/policies/update',
      authorization: 'Bearer session-token',
      body,
    });
    expect(result).toEqual(answer);
  });

  it('deletes a policy by carrying the HRN in the body of the served delete operation', async () => {
    signIn();
    const body: DeleteBody = { policy_hrn: summary.hrn };
    const answer: DeleteResponse = {
      deleted_hrn: summary.hrn,
      message: 'Policy deleted',
    };
    server.use(
      http.delete('/api/v1/iam/policies/delete', ({ request }) =>
        recorded(request, () => HttpResponse.json(answer))
      )
    );

    const result = await iamPolicyService.delete(summary.hrn);

    expect(wire).toMatchObject({
      method: 'DELETE',
      pathname: '/api/v1/iam/policies/delete',
      authorization: 'Bearer session-token',
      body,
    });
    expect(result).toEqual(answer);
  });

  it('propagates a permission refusal with the text the server wrote instead of confirming success', async () => {
    signIn();
    const refusal: IamErrorBody = {
      error: 'Denied by the service',
      status: 403,
    };
    server.use(
      http.post('/api/v1/iam/policies', () =>
        HttpResponse.json(refusal, { status: 403 })
      )
    );

    await expect(
      iamPolicyService.create('sample', 'permit;', '', [])
    ).rejects.toMatchObject({ status: 403, message: 'Denied by the service' });
  });

  it('propagates an absence as a 404 and never answers an invented policy', async () => {
    signIn();
    server.use(
      http.post('/api/v1/iam/policies/get', () =>
        HttpResponse.text('', { status: 404 })
      )
    );

    await expect(iamPolicyService.get(summary.hrn)).rejects.toMatchObject({
      status: 404,
    });
    expect(wireRequests).toBe(1);
  });
});

describe('credential management without a served contract', () => {
  it('answers its unavailability without emitting a single request', async () => {
    const expected = 'no está disponible en este despliegue';

    await expect(tokenService.getTokens()).rejects.toThrow(expected);
    await expect(
      tokenService.createToken({ name: 'ci', scopes: ['repo:read'] })
    ).rejects.toThrow(expected);
    await expect(tokenService.revokeToken('token-1')).rejects.toThrow(expected);

    expect(wireRequests).toBe(0);
  });
});
