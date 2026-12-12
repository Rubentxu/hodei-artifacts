import { describe, expectTypeOf, it } from 'vitest';

import type { components, paths } from '@/shared/types/api-contract.generated';

import {
  createRepository,
  listRepositories,
  resolveCitation,
} from '../../api/consoleApi';
import type {
  CitationRequest,
  CitationView,
  CreateRepositoryBody,
  RepositoryList,
  RepositorySummary,
} from '../../api/types';

type CatalogGet = paths['/api/v1/catalog/repositories']['get'];
type CatalogPost = paths['/api/v1/catalog/repositories']['post'];
type CitationPost = paths['/api/v1/investigations/citations']['post'];

describe('current wire client parity', () => {
  it('uses the canonical public schemas without narrowing or adding required fields', () => {
    expectTypeOf<RepositorySummary>().toEqualTypeOf<components['schemas']['RepositorySummary']>();
    expectTypeOf<RepositoryList>().toEqualTypeOf<components['schemas']['RepositoryList']>();
    expectTypeOf<CreateRepositoryBody>().toEqualTypeOf<components['schemas']['CreateRepositoryBody']>();
    expectTypeOf<CitationRequest>().toEqualTypeOf<components['schemas']['CitationRequest']>();
    expectTypeOf<CitationView>().toEqualTypeOf<components['schemas']['CitationView']>();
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
  });

  it('returns the canonical operation responses with their actual success statuses', () => {
    expectTypeOf<Awaited<ReturnType<typeof listRepositories>>>().toEqualTypeOf<CatalogGet['responses'][200]['content']['application/json']>();
    expectTypeOf<Awaited<ReturnType<typeof createRepository>>>().toEqualTypeOf<CatalogPost['responses'][201]['content']['application/json']>();
    expectTypeOf<Awaited<ReturnType<typeof resolveCitation>>>().toEqualTypeOf<CitationPost['responses'][200]['content']['application/json']>();
  });
});
