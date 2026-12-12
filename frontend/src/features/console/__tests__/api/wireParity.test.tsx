import { screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { http, HttpResponse } from 'msw';
import { describe, expect, expectTypeOf, it } from 'vitest';

import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';
import type { components, paths } from '@/shared/types/api-contract.generated';

import {
  createRepository,
  listRepositories,
  promote,
  resolveCitation,
  revoke,
} from '../../api/consoleApi';
import type { RevokeBody } from '../../api/consoleApi';
import type {
  CitationRequest,
  CitationView,
  CreateRepositoryBody,
  InvestigationReport,
  PromotionResult,
  RepositoryList,
  RepositorySummary,
  RevokeResult,
} from '../../api/types';
import { InvestigationPanel } from '../../components/InvestigationPanel';

type CatalogGet = paths['/api/v1/catalog/repositories']['get'];
type CatalogPost = paths['/api/v1/catalog/repositories']['post'];
type CitationPost = paths['/api/v1/investigations/citations']['post'];
type RevokePost = paths['/api/v1/promotions/revoke']['post'];
type PromotePost = paths['/api/v1/promotions']['post'];
type PromoteBody = PromotePost['requestBody']['content']['application/json'];

describe('current wire client parity', () => {
  it('does not render an empty evidence pre when the citation response omits text', async () => {
    const subject = 'hrn:hodei:artifacts:eu:acme:artifact/example';
    const report: InvestigationReport = {
      schema_version: '1',
      subject,
      coverage: 'complete',
      findings: [
        {
          kind: 'evidence_backed_claim',
          statement: 'Recorded evidence',
          citations: ['opaque/id'],
          status: 'unverified',
          basis: 'Recorded',
        },
      ],
      read_set: {
        generations: [['graph', 7]],
        stamps: [{ kind: 'evidence', resource: 'opaque/id', verified_by: 'sha256:abc' }],
      },
    };
    const citation: CitationPost['responses'][200]['content']['application/json'] = {
      subject,
      evidence_id: 'opaque/id',
      content_state: 'missing',
      support_state: 'unknown',
      sources: {},
      limits: ['No evidence document is available.'],
    };
    server.use(
      http.post('/api/v1/investigations', () => HttpResponse.json(report)),
      http.post('/api/v1/investigations/citations', () => HttpResponse.json(citation))
    );
    const user = userEvent.setup();
    render(<InvestigationPanel subject={subject} />);
    await user.click(screen.getByRole('button', { name: 'Investigate' }));
    await user.click(await screen.findByRole('button', { name: 'Open evidence opaque/id' }));

    const viewer = await screen.findByRole('region', { name: 'Citation evidence' });
    await within(viewer).findByText('Content: missing');
    expect(citation).not.toHaveProperty('text');
    expect(viewer.querySelector('pre')).toBeNull();
    expect(
      within(viewer).getByText('No evidence document is available. Relations do not establish document support.')
    ).toBeInTheDocument();
    expect(
      within(viewer).getByRole('heading', { name: 'Current relationship support: unknown' })
    ).toBeInTheDocument();
  });

  it('uses the canonical public schemas without narrowing or adding required fields', () => {
    expectTypeOf<RepositorySummary>().toEqualTypeOf<components['schemas']['RepositorySummary']>();
    expectTypeOf<RepositoryList>().toEqualTypeOf<components['schemas']['RepositoryList']>();
    expectTypeOf<CreateRepositoryBody>().toEqualTypeOf<components['schemas']['CreateRepositoryBody']>();
    expectTypeOf<CitationRequest>().toEqualTypeOf<components['schemas']['CitationRequest']>();
    expectTypeOf<CitationView>().toEqualTypeOf<components['schemas']['CitationView']>();
    expectTypeOf<RevokeBody>().toEqualTypeOf<components['schemas']['RevokeRequestBody']>();
    expectTypeOf<RevokeResult>().toEqualTypeOf<components['schemas']['RevokeResponse']>();
    expectTypeOf<PromotionResult>().toEqualTypeOf<components['schemas']['PromoteResponse']>();
  });

  it('accepts the complete canonical parameter tuples including optional cancellation', () => {
    expectTypeOf<Parameters<typeof listRepositories>>().toEqualTypeOf<[signal?: AbortSignal]>();
    expectTypeOf<Parameters<typeof createRepository>>().toEqualTypeOf<[
      body: CatalogPost['requestBody']['content']['application/json'],
      signal?: AbortSignal,
    ]>();
    expectTypeOf<Parameters<typeof resolveCitation>>().toEqualTypeOf<[
      body: CitationPost['requestBody']['content']['application/json'],
      signal?: AbortSignal,
    ]>();
    expectTypeOf<Parameters<typeof revoke>>().toEqualTypeOf<[
      body: RevokePost['requestBody']['content']['application/json'],
      signal?: AbortSignal,
    ]>();
    expectTypeOf<Parameters<typeof promote>>().toEqualTypeOf<[
      repository: PromoteBody['repository'],
      path: PromoteBody['path'],
      digest: PromoteBody['digest'],
      signal?: AbortSignal,
    ]>();
  });

  it('returns the canonical operation responses with their actual success statuses', () => {
    expectTypeOf<Awaited<ReturnType<typeof listRepositories>>>().toEqualTypeOf<CatalogGet['responses'][200]['content']['application/json']>();
    expectTypeOf<Awaited<ReturnType<typeof createRepository>>>().toEqualTypeOf<CatalogPost['responses'][201]['content']['application/json']>();
    expectTypeOf<Awaited<ReturnType<typeof resolveCitation>>>().toEqualTypeOf<CitationPost['responses'][200]['content']['application/json']>();
    expectTypeOf<Awaited<ReturnType<typeof revoke>>>().toEqualTypeOf<RevokePost['responses'][200]['content']['application/json']>();
    expectTypeOf<Awaited<ReturnType<typeof promote>>>().toEqualTypeOf<PromotePost['responses'][200]['content']['application/json']>();
  });
});
