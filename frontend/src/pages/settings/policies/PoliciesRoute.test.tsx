import { matchRoutes } from 'react-router-dom';
import { describe, expect, it } from 'vitest';
import { routeConfig } from '@/router';
import { PoliciesPage } from '@/pages/settings/policies';
import {
  AdministrativeRequired,
  AuthRequired,
} from '@/shared/components/ProtectedRoute';
import type { ReactElement } from 'react';

describe('IAM policy routing', () => {
  it('requires a session but does not infer write permission from the list probe', () => {
    const matches = matchRoutes(routeConfig, '/settings/policies')!;
    expect((matches[0].route.element as ReactElement).type).toBe(AuthRequired);
    expect(
      (matches[matches.length - 1].route.element as ReactElement).type
    ).toBe(PoliciesPage);
    const admin = matchRoutes(routeConfig, '/admin')!;
    expect((admin[admin.length - 1].route.element as ReactElement).type).toBe(
      AdministrativeRequired
    );
  });
});
