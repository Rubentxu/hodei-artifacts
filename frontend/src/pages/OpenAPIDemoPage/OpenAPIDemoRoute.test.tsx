import { render, screen } from '@testing-library/react';
import { matchRoutes } from 'react-router-dom';
import { describe, expect, it } from 'vitest';
import { routeConfig } from '@/router';

describe('OpenAPI demonstration route', () => {
  it('does not expose the simulated operations in the console', () => {
    const matches = matchRoutes(routeConfig, '/openapi-demo');
    const route = matches?.[matches.length - 1].route;
    expect(route?.path).toBe('/openapi-demo');
    render(route!.element);
    expect(
      screen.getByRole('heading', { name: 'OpenAPI demo unavailable' })
    ).toBeInTheDocument();
    expect(screen.getByText(/used simulated data/)).toBeInTheDocument();
    expect(screen.queryByRole('button')).not.toBeInTheDocument();
  });
});
