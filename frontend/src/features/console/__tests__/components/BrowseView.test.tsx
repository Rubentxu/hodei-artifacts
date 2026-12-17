/**
 * The browser of the assets.
 *
 * What is measured here is what the console says when the API could not
 * count the matches and when the API could not answer, how URL search
 * state and browser history drive the query, and that only parameters
 * accepted by `GET /api/v1/search` are sent.
 */

import { http, HttpResponse, delay } from 'msw';
import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import {
  MemoryRouter,
  Route,
  Routes,
  useLocation,
  useNavigate,
} from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import ConsoleBrowsePage from '@/pages/console/ConsoleBrowsePage';
import ConsolePackagePage from '@/pages/console/ConsolePackagePage';
import { server } from '@/shared/test/mocks/server';
import { render } from '@/shared/test/test-utils';

import { BrowseView } from '../../components/BrowseView';

/** A result of the search. */
const theHit = {
  repository: 'libs',
  format: 'pypi',
  asset_path: 'requests/2.32.3/requests-2.32.3.tar.gz',
  package_name: 'requests',
  package_version: '2.32.3',
  digest: { algorithm: 'sha256', value: 'a'.repeat(64) },
  size_bytes: 2048,
  trust_state: 'trusted',
  updated_at: '2026-11-17T00:00:00Z',
};

/** Real route components; only their HTTP boundary is mocked. */
const CatalogueRoutes = () => {
  const location = useLocation();
  return (
    <>
      <output data-testid="catalogue-location">
        {location.pathname}
        {location.search}
      </output>
      <Routes>
        <Route path="/console/browse" element={<ConsoleBrowsePage />} />
        <Route
          path="/console/packages/:repository/*"
          element={<ConsolePackagePage />}
        />
      </Routes>
    </>
  );
};

describe('BrowseView', () => {
  beforeEach(() => {
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [
            { name: 'npm', modes: ['hosted', 'proxy', 'group'] },
            { name: 'pypi', modes: ['hosted', 'proxy', 'group'] },
            { name: 'terraform', modes: ['hosted', 'proxy'] },
          ],
        })
      )
    );
  });

  describe.each(['/', '/portal/tools'])(
    'catalogue return context with basename %s',
    basename => {
      const prefix = basename === '/' ? '' : basename;
      const detailPath = `/console/packages/${theHit.repository}/${theHit.asset_path}`;

      beforeEach(() => {
        server.use(
          http.get('/api/v1/packages/:repository/*', () =>
            HttpResponse.json({
              ...theHit,
              blob: { digest: theHit.digest, scope: 'global' },
              published: { ...theHit, published_at: theHit.updated_at },
              trust: { state: 'trusted', decision: null },
              lineage: { subject: null, referrers: [] },
            })
          )
        );
      });

      it.each([
        '?repository=console-fixture',
        `?repository=libs&package=requests&version=2.32.3&text=requests&format=pypi&digest=${encodeURIComponent(`sha256:${'a'.repeat(64)}`)}&tag=stable&offset=40`,
      ])(
        'restores the catalogue query, form and HTTP request after the detail Link: %s',
        async search => {
          const user = userEvent.setup();
          const requests: Array<Record<string, string>> = [];
          server.use(
            http.get('/api/v1/search', ({ request }) => {
              const params = Object.fromEntries(
                new URL(request.url).searchParams.entries()
              );
              requests.push(params);
              return HttpResponse.json({
                total: null,
                more: false,
                limit: 20,
                offset: Number(params.offset),
                results: [theHit],
              });
            })
          );
          render(
            <MemoryRouter
              basename={basename}
              initialEntries={[`${prefix}/console/browse${search}`]}
            >
              <CatalogueRoutes />
            </MemoryRouter>
          );
          const result = await screen.findByRole('link', { name: 'requests' });
          expect(result).toHaveAttribute('href', `${prefix}${detailPath}`);
          const initialRequest = requests[0];
          await user.click(result);
          expect(await screen.findByText('Identity')).toBeInTheDocument();
          expect(
            screen.queryByText(/Content changed:/)
          ).not.toBeInTheDocument();
          expect(screen.getByTestId('catalogue-location').textContent).toBe(
            detailPath
          );
          const back = screen.getByRole('link', {
            name: 'Back to the browser',
          });
          expect(back).toHaveAttribute(
            'href',
            `${prefix}/console/browse${search}`
          );
          await user.click(back);
          expect(screen.getByTestId('catalogue-location').textContent).toBe(
            `/console/browse${search}`
          );
          const params = new URLSearchParams(search);
          for (const [label, key] of [
            ['Repository', 'repository'],
            ['Package', 'package'],
            ['Version', 'version'],
            ['Text', 'text'],
            ['Format', 'format'],
            ['Digest', 'digest'],
            ['Tag', 'tag'],
          ]) {
            expect(screen.getByLabelText(label)).toHaveValue(
              params.get(key) ?? ''
            );
          }
          expect(screen.getByRole('button', { name: 'Reset' })).toBeVisible();
          await waitFor(() => expect(requests).toHaveLength(2));
          expect(requests[1]).toEqual(initialRequest);
          expect(requests[1]).toMatchObject({
            repository: params.get('repository'),
            offset: params.get('offset') ?? '0',
            limit: '20',
          });
          expect(
            await screen.findByText(
              `Page ${Math.floor(Number(params.get('offset') ?? '0') / 20) + 1}`
            )
          ).toBeInTheDocument();
        }
      );

      it.each([
        undefined,
        null,
        'https://outside.example/elsewhere',
        {},
        { browseSearch: 42 },
        { browseSearch: null },
        { browseSearch: 'https://outside.example/elsewhere' },
        { browseSearch: '//outside.example/elsewhere' },
        { browseSearch: '/console/browse?repository=libs' },
        { browseSearch: '?repository=libs#fragment' },
      ])(
        'falls back to the fixed global Browse for absent or malformed state %j',
        async state => {
          const user = userEvent.setup();
          render(
            <MemoryRouter
              basename={basename}
              initialEntries={[
                {
                  pathname: `${prefix}${detailPath}`,
                  search: '?digest=sha256%3Apinned',
                  state,
                },
              ]}
            >
              <CatalogueRoutes />
            </MemoryRouter>
          );
          const back = screen.getByRole('link', {
            name: 'Back to the browser',
          });
          expect(back).toHaveAttribute('href', `${prefix}/console/browse`);
          server.use(
            http.get('/api/v1/search', () =>
              HttpResponse.json({ total: 0, more: false, results: [] })
            )
          );
          await user.click(back);
          expect(screen.getByTestId('catalogue-location').textContent).toBe(
            '/console/browse'
          );
          expect(screen.getByLabelText('Repository')).toHaveValue('');
          expect(
            screen.queryByRole('button', { name: 'Reset' })
          ).not.toBeInTheDocument();
        }
      );
    }
  );

  it('does not say that there are no results while the search is on its way', async () => {
    server.use(
      http.get('/api/v1/search', async () => {
        await delay('infinite');
        return HttpResponse.json({});
      })
    );

    render(
      <MemoryRouter>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByText('Searching…')).toBeInTheDocument();
    expect(screen.queryByText(/0 results/)).not.toBeInTheDocument();
  });

  it('says that there are more when the total was not counted', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json({
          total: null,
          more: true,
          limit: 20,
          offset: 0,
          results: [theHit],
        })
      )
    );

    render(
      <MemoryRouter>
        <BrowseView />
      </MemoryRouter>
    );

    const summary = await screen.findByText(/More than 1 results/);
    expect(summary).toBeInTheDocument();
    expect(summary).not.toHaveTextContent('0 results');
  });

  it('never renders 0 or an invented total when total is null and more is true with empty page', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json({
          total: null,
          more: true,
          limit: 20,
          offset: 0,
          results: [],
        })
      )
    );

    render(
      <MemoryRouter>
        <BrowseView />
      </MemoryRouter>
    );

    const summary = await screen.findByText('More results available.');
    expect(summary).toBeInTheDocument();
    expect(summary).not.toHaveTextContent(/\b0\b/);
  });

  it('reports zero when the API counted an empty result', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json({
          total: 0,
          more: false,
          limit: 20,
          offset: 0,
          results: [],
        })
      )
    );

    render(
      <MemoryRouter>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByText('0 results')).toBeInTheDocument();
    expect(
      screen.getByText('Nothing matches what was asked for.')
    ).toBeInTheDocument();
  });

  it('names the asset that was found', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        })
      )
    );

    render(
      <MemoryRouter>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByText('requests')).toBeInTheDocument();
    expect(screen.getByText('2.32.3')).toBeInTheDocument();
  });

  it('gives each result link a 24px minimum touch target height', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        })
      )
    );

    render(
      <MemoryRouter>
        <BrowseView />
      </MemoryRouter>
    );

    // WCAG 2.5.8 asks for at least 24 CSS px; the row link reaches it
    // with a minimum height, not with a larger type size.
    const result = await screen.findByRole('link', { name: 'requests' });
    expect(result.classList.contains('min-h-6')).toBe(true);
    expect(result.classList.contains('inline-flex')).toBe(true);
  });

  it('explains Quarantined in the row, without opening the detail', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [{ ...theHit, trust_state: 'quarantined' }],
        })
      )
    );

    render(
      <MemoryRouter>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByText('Quarantined')).toBeInTheDocument();
    expect(
      screen.getByText(
        'Not served on the trusted channel until an explicit promotion grants it.'
      )
    ).toBeInTheDocument();
  });

  it('does not explain Quarantined in a trusted row', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        })
      )
    );

    render(
      <MemoryRouter>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByText('Trusted')).toBeInTheDocument();
    expect(
      screen.queryByText(/Not served on the trusted channel/)
    ).not.toBeInTheDocument();
  });

  it('says that what is stored cannot be read', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json(
          { error: 'corruption', message: 'what is stored cannot be read' },
          { status: 500 }
        )
      )
    );

    render(
      <MemoryRouter>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'What is stored cannot be read'
    );
  });

  it('says that the decision could not be taken', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json(
          { error: 'indeterminate', message: 'internal error' },
          { status: 500 }
        )
      )
    );

    render(
      <MemoryRouter>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The decision could not be taken'
    );
  });

  it('says that the permission was refused', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json(
          { error: 'permission', message: 'forbidden' },
          { status: 403 }
        )
      )
    );

    render(
      <MemoryRouter>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );
  });

  it('powers the canonical browse page via BrowseView and maps q and format to backend contract', async () => {
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        capturedParams.push(Object.fromEntries(url.searchParams.entries()));
        return HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        });
      })
    );

    render(
      <MemoryRouter initialEntries={['/console/browse?q=requests&format=pypi']}>
        <ConsoleBrowsePage />
      </MemoryRouter>
    );

    expect(await screen.findByText('requests')).toBeInTheDocument();
    expect(screen.getByLabelText('Text')).toHaveValue('requests');
    expect(screen.getByLabelText('Format')).toHaveValue('pypi');

    expect(capturedParams[0]).toEqual({
      attribute: 'format=pypi',
      text: 'requests',
      limit: '20',
      offset: '0',
    });
    expect(capturedParams[0]).not.toHaveProperty('q');
    expect(capturedParams[0]).not.toHaveProperty('format');
    expect(capturedParams[0]).not.toHaveProperty('cursor');
  });

  it('scopes per-repository exploration when repository prop is provided', async () => {
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        capturedParams.push(Object.fromEntries(url.searchParams.entries()));
        return HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        });
      })
    );

    render(
      <MemoryRouter>
        <BrowseView repository="libs" />
      </MemoryRouter>
    );

    expect(await screen.findByText('requests')).toBeInTheDocument();
    const repoInput = screen.getByLabelText('Repository');
    expect(repoInput).toHaveValue('libs');
    expect(repoInput).toBeDisabled();
    expect(capturedParams[0]).toMatchObject({
      repository: 'libs',
      limit: '20',
      offset: '0',
    });
  });

  it('synchronizes filters and form inputs on browser back and forward navigation', async () => {
    const user = userEvent.setup();
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        capturedParams.push(Object.fromEntries(url.searchParams.entries()));
        return HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        });
      })
    );

    const HistoryHarness = () => {
      const navigate = useNavigate();
      const location = useLocation();
      return (
        <div>
          <span data-testid="location-search">{location.search}</span>
          <button type="button" onClick={() => navigate(-1)}>
            Go Back
          </button>
          <button type="button" onClick={() => navigate(1)}>
            Go Forward
          </button>
          <BrowseView />
        </div>
      );
    };

    render(
      <MemoryRouter initialEntries={['/console/browse?package=requests']}>
        <HistoryHarness />
      </MemoryRouter>
    );

    expect(await screen.findByText('requests')).toBeInTheDocument();
    expect(screen.getByLabelText('Package')).toHaveValue('requests');

    const pkgInput = screen.getByLabelText('Package');
    await user.clear(pkgInput);
    await user.type(pkgInput, 'flask');
    await user.selectOptions(screen.getByLabelText('Format'), 'npm');
    await user.click(screen.getByRole('button', { name: 'Search' }));

    await waitFor(() => {
      const search = screen.getByTestId('location-search').textContent ?? '';
      expect(search).toContain('package=flask');
      expect(search).toContain('format=npm');
    });

    await user.click(screen.getByRole('button', { name: 'Go Back' }));

    await waitFor(() => {
      expect(screen.getByTestId('location-search')).toHaveTextContent(
        '?package=requests'
      );
      expect(screen.getByLabelText('Package')).toHaveValue('requests');
      expect(screen.getByLabelText('Format')).toHaveValue('');
    });

    await user.click(screen.getByRole('button', { name: 'Go Forward' }));

    await waitFor(() => {
      const search = screen.getByTestId('location-search').textContent ?? '';
      expect(search).toContain('package=flask');
      expect(screen.getByLabelText('Package')).toHaveValue('flask');
      expect(screen.getByLabelText('Format')).toHaveValue('npm');
    });

    expect(capturedParams.some(p => 'cursor' in p)).toBe(false);
  });

  it('paginates with offset and limit without sending cursor parameters', async () => {
    const user = userEvent.setup();
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        const params = Object.fromEntries(url.searchParams.entries());
        capturedParams.push(params);
        const offset = Number(params.offset ?? '0');
        return HttpResponse.json({
          total: null,
          more: offset === 0,
          limit: 20,
          offset,
          results: [theHit],
        });
      })
    );

    render(
      <MemoryRouter initialEntries={['/console/browse']}>
        <BrowseView />
      </MemoryRouter>
    );

    expect(
      await screen.findByText('Page 1 — more after this page')
    ).toBeInTheDocument();
    expect(screen.queryByText(/Page 1 of/)).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Previous' })).toBeDisabled();
    const nextButton = screen.getByRole('button', { name: 'Next' });
    expect(nextButton).toBeEnabled();

    await user.click(nextButton);

    expect(await screen.findByText('Page 2')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Previous' })).toBeEnabled();
    expect(screen.getByRole('button', { name: 'Next' })).toBeDisabled();

    expect(capturedParams).toEqual([
      { limit: '20', offset: '0' },
      { limit: '20', offset: '20' },
    ]);
    for (const params of capturedParams) {
      expect(params).not.toHaveProperty('cursor');
    }
  });

  it('shows the current page, the total pages and the range when the API counts the total', async () => {
    const user = userEvent.setup();
    const hits = (from: number, count: number) =>
      Array.from({ length: count }, (_, index) => ({
        ...theHit,
        asset_path: `requests/2.32.3/requests-${from + index}.tar.gz`,
      }));
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const offset = Number(
          new URL(request.url).searchParams.get('offset') ?? '0'
        );
        return HttpResponse.json({
          total: 33,
          more: offset === 0,
          limit: 20,
          offset,
          results: offset === 0 ? hits(0, 20) : hits(20, 13),
        });
      })
    );

    render(
      <MemoryRouter initialEntries={['/console/browse']}>
        <BrowseView />
      </MemoryRouter>
    );

    expect(
      await screen.findByText('Page 1 of 2 — 1–20 of 33')
    ).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Previous' })).toBeDisabled();
    const nextButton = screen.getByRole('button', { name: 'Next' });
    expect(nextButton).toBeEnabled();

    await user.click(nextButton);

    expect(
      await screen.findByText('Page 2 of 2 — 21–33 of 33')
    ).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Previous' })).toBeEnabled();
    expect(screen.getByRole('button', { name: 'Next' })).toBeDisabled();
  });

  it('derives format filter options from capabilities without a hardcoded allowlist', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json({
          total: 0,
          more: false,
          limit: 20,
          offset: 0,
          results: [],
        })
      )
    );

    render(
      <MemoryRouter initialEntries={['/console/browse']}>
        <BrowseView />
      </MemoryRouter>
    );

    expect(
      await screen.findByRole('option', { name: 'terraform' })
    ).toBeInTheDocument();
    expect(screen.getByRole('option', { name: 'npm' })).toBeInTheDocument();
    expect(
      screen.queryByRole('option', { name: 'Helm' })
    ).not.toBeInTheDocument();
  });

  it('allows empty and whitespace-only text to list assets without validation error', async () => {
    const user = userEvent.setup();
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        capturedParams.push(Object.fromEntries(url.searchParams.entries()));
        return HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        });
      })
    );

    render(
      <MemoryRouter initialEntries={['/console/browse?text=%20%20']}>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByText('requests')).toBeInTheDocument();
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(capturedParams[0]).toEqual({ limit: '20', offset: '0' });
    expect(capturedParams[0]).not.toHaveProperty('text');

    const textInput = screen.getByLabelText('Text');
    await user.clear(textInput);
    await user.type(textInput, '   ');
    await user.click(screen.getByRole('button', { name: 'Search' }));

    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(textInput).not.toHaveAttribute('aria-invalid', 'true');
  });

  it('blocks form submission for 1-2 character text, shows an accessible alert, and clears it when edited', async () => {
    const user = userEvent.setup();
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        capturedParams.push(Object.fromEntries(url.searchParams.entries()));
        return HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        });
      })
    );

    render(
      <MemoryRouter initialEntries={['/console/browse']}>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByText('requests')).toBeInTheDocument();
    expect(capturedParams).toHaveLength(1);

    const textInput = screen.getByLabelText('Text');
    await user.type(textInput, 'ab');
    await user.click(screen.getByRole('button', { name: 'Search' }));

    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent(/at least 3 characters/i);
    expect(textInput).toHaveAttribute('aria-invalid', 'true');
    expect(textInput).toHaveAttribute('aria-describedby', alert.id);
    expect(capturedParams).toHaveLength(1);

    // Reaching 3 characters clears the validation alert immediately.
    await user.type(textInput, 'c');
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(textInput).not.toHaveAttribute('aria-invalid', 'true');

    // Dropping back to 1 character and submitting blocks again, then clearing removes the alert.
    await user.clear(textInput);
    await user.type(textInput, 'a');
    await user.click(screen.getByRole('button', { name: 'Search' }));
    expect(screen.getByRole('alert')).toHaveTextContent(
      /at least 3 characters/i
    );
    expect(capturedParams).toHaveLength(1);

    await user.clear(textInput);
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('skips API request on incoming URL with 1-2 char text/q param, shows alert, and keeps input editable', async () => {
    const user = userEvent.setup();
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        capturedParams.push(Object.fromEntries(url.searchParams.entries()));
        return HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        });
      })
    );

    render(
      <MemoryRouter initialEntries={['/console/browse?q=ab']}>
        <ConsoleBrowsePage />
      </MemoryRouter>
    );

    const textInput = screen.getByLabelText('Text');
    const alert = screen.getByRole('alert');
    expect(textInput).toHaveValue('ab');
    expect(textInput).not.toBeDisabled();
    expect(textInput).toHaveAttribute('aria-invalid', 'true');
    expect(textInput).toHaveAttribute('aria-describedby', alert.id);
    expect(alert).toHaveTextContent(/at least 3 characters/i);

    // Confirm no invalid /api/v1/search request was fired.
    await waitFor(() => {
      expect(capturedParams).toHaveLength(0);
    });

    // Completing to 3 characters clears the alert and submits successfully.
    await user.type(textInput, 'c');
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Search' }));

    expect(await screen.findByText('requests')).toBeInTheDocument();
    expect(capturedParams).toEqual([{ text: 'abc', limit: '20', offset: '0' }]);
  });

  it('counts Unicode code points rather than UTF-16 code units for the 3-character minimum', async () => {
    const user = userEvent.setup();
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        capturedParams.push(Object.fromEntries(url.searchParams.entries()));
        return HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        });
      })
    );

    render(
      <MemoryRouter initialEntries={['/console/browse']}>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByText('requests')).toBeInTheDocument();
    expect(capturedParams).toHaveLength(1);

    // 2 emojis = 4 UTF-16 code units, but only 2 Unicode scalar values -> must be rejected.
    const textInput = screen.getByLabelText('Text');
    await user.type(textInput, '😀😁');
    await user.click(screen.getByRole('button', { name: 'Search' }));

    expect(screen.getByRole('alert')).toHaveTextContent(
      /at least 3 characters/i
    );
    expect(capturedParams).toHaveLength(1);

    // 3 emojis = 3 Unicode scalar values -> must be accepted.
    await user.type(textInput, '😂');
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Search' }));

    await waitFor(() => {
      expect(capturedParams).toHaveLength(2);
    });
    expect(capturedParams[1]).toEqual({
      text: '😀😁😂',
      limit: '20',
      offset: '0',
    });
  });

  it('keeps repository, package, and digest filters working when text is empty', async () => {
    const user = userEvent.setup();
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        capturedParams.push(Object.fromEntries(url.searchParams.entries()));
        return HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        });
      })
    );

    render(
      <MemoryRouter initialEntries={['/console/browse']}>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByText('requests')).toBeInTheDocument();

    await user.type(screen.getByLabelText('Repository'), 'libs');
    await user.type(screen.getByLabelText('Package'), 'requests');
    await user.type(
      screen.getByLabelText('Digest'),
      `sha256:${'A'.repeat(64)}`
    );
    await user.click(screen.getByRole('button', { name: 'Search' }));

    await waitFor(() => {
      expect(capturedParams).toHaveLength(2);
    });
    expect(capturedParams[1]).toEqual({
      repository: 'libs',
      package: 'requests',
      digest: `sha256:${'a'.repeat(64)}`,
      limit: '20',
      offset: '0',
    });
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('finds the artifact by the bare 64-hex digest as shown in the rows, sending the canonical sha256 form', async () => {
    const user = userEvent.setup();
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        capturedParams.push(Object.fromEntries(url.searchParams.entries()));
        return HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        });
      })
    );

    render(
      <MemoryRouter initialEntries={['/console/browse']}>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByText('requests')).toBeInTheDocument();

    const bare = 'aB'.repeat(32);
    const digestInput = screen.getByLabelText('Digest');
    await user.type(digestInput, bare);
    await user.click(screen.getByRole('button', { name: 'Search' }));

    await waitFor(() => {
      expect(capturedParams).toHaveLength(2);
    });
    expect(capturedParams[1]).toEqual({
      digest: `sha256:${bare.toLowerCase()}`,
      limit: '20',
      offset: '0',
    });
    expect(digestInput).toHaveValue(`sha256:${bare.toLowerCase()}`);
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('finds the artifact by a bare digest carried in the URL, sending the canonical form', async () => {
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        capturedParams.push(Object.fromEntries(url.searchParams.entries()));
        return HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        });
      })
    );

    const bare = 'cd'.repeat(32);
    render(
      <MemoryRouter initialEntries={[`/console/browse?digest=${bare}`]}>
        <BrowseView />
      </MemoryRouter>
    );

    expect(await screen.findByText('requests')).toBeInTheDocument();
    expect(capturedParams[0]).toEqual({
      digest: `sha256:${bare}`,
      limit: '20',
      offset: '0',
    });
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it.each([
    ['a partial bare digest', '9cb88759'],
    ['a partial prefixed digest', 'sha256:deadbeef'],
    ['a non-hex digest of full length', 'z'.repeat(64)],
  ])(
    'blocks submission for %s, shows the precise format next to the field and sends nothing',
    async (_label, badDigest) => {
      const user = userEvent.setup();
      const capturedParams: Array<Record<string, string>> = [];
      server.use(
        http.get('/api/v1/search', ({ request }) => {
          const url = new URL(request.url);
          capturedParams.push(Object.fromEntries(url.searchParams.entries()));
          return HttpResponse.json({
            total: 1,
            more: false,
            limit: 20,
            offset: 0,
            results: [theHit],
          });
        })
      );

      render(
        <MemoryRouter initialEntries={['/console/browse']}>
          <BrowseView />
        </MemoryRouter>
      );

      expect(await screen.findByText('requests')).toBeInTheDocument();
      expect(capturedParams).toHaveLength(1);

      const digestInput = screen.getByLabelText('Digest');
      await user.type(digestInput, badDigest);
      await user.click(screen.getByRole('button', { name: 'Search' }));

      const alert = screen.getByRole('alert');
      expect(alert).toHaveTextContent(/full digest/i);
      expect(alert).toHaveTextContent(/64 hex/);
      expect(alert.textContent).not.toContain('The request was not understood');
      expect(digestInput).toHaveAttribute('aria-invalid', 'true');
      expect(digestInput).toHaveAttribute('aria-describedby', alert.id);
      expect(capturedParams).toHaveLength(1);

      await user.clear(digestInput);
      expect(screen.queryByRole('alert')).not.toBeInTheDocument();
      expect(digestInput).not.toHaveAttribute('aria-invalid', 'true');
    }
  );

  it('does not send the request for a partial digest carried in the URL and lets the field be completed', async () => {
    const user = userEvent.setup();
    const capturedParams: Array<Record<string, string>> = [];
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        capturedParams.push(Object.fromEntries(url.searchParams.entries()));
        return HttpResponse.json({
          total: 1,
          more: false,
          limit: 20,
          offset: 0,
          results: [theHit],
        });
      })
    );

    render(
      <MemoryRouter initialEntries={['/console/browse?digest=9cb88759']}>
        <BrowseView />
      </MemoryRouter>
    );

    const digestInput = screen.getByLabelText('Digest');
    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent(/full digest/i);
    expect(digestInput).toHaveValue('9cb88759');
    expect(digestInput).not.toBeDisabled();
    expect(digestInput).toHaveAttribute('aria-invalid', 'true');
    expect(digestInput).toHaveAttribute('aria-describedby', alert.id);

    await waitFor(() => {
      expect(capturedParams).toHaveLength(0);
    });

    await user.type(digestInput, 'a'.repeat(56));
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Search' }));

    expect(await screen.findByText('requests')).toBeInTheDocument();
    await waitFor(() => {
      expect(capturedParams).toHaveLength(1);
    });
    expect(capturedParams[0]).toEqual({
      digest: `sha256:9cb88759${'a'.repeat(56)}`,
      limit: '20',
      offset: '0',
    });
  });

  it('shows the precise server reason next to the digest field on a 400, not the generic notice', async () => {
    const bare = 'ef'.repeat(32);
    const canonical = `sha256:${bare}`;
    server.use(
      http.get('/api/v1/search', ({ request }) => {
        const url = new URL(request.url);
        if (url.searchParams.get('digest') === canonical) {
          return HttpResponse.text(
            JSON.stringify({
              error: 'invalid',
              message: 'the digest sha256:zz is not a digest',
            }),
            { status: 400, headers: { 'Content-Type': 'text/plain' } }
          );
        }
        return HttpResponse.json({
          total: 0,
          more: false,
          limit: 20,
          offset: 0,
          results: [],
        });
      })
    );

    render(
      <MemoryRouter initialEntries={[`/console/browse?digest=${bare}`]}>
        <BrowseView />
      </MemoryRouter>
    );

    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('the digest sha256:zz is not a digest');
    expect(screen.queryByText(/The request was not understood/)).toBeNull();
    const digestInput = screen.getByLabelText('Digest');
    expect(digestInput).toHaveAttribute('aria-invalid', 'true');
    expect(digestInput).toHaveAttribute('aria-describedby', alert.id);
  });

  it('aligns the digest placeholder and help with the accepted forms', async () => {
    server.use(
      http.get('/api/v1/search', () =>
        HttpResponse.json({ total: 0, more: false, results: [] })
      )
    );

    render(
      <MemoryRouter initialEntries={['/console/browse']}>
        <BrowseView />
      </MemoryRouter>
    );

    const digestInput = screen.getByLabelText('Digest');
    expect(digestInput).toHaveAttribute(
      'placeholder',
      expect.stringContaining('sha256:')
    );
    expect(digestInput.getAttribute('placeholder')).toMatch(/bare/i);
    const helpId = digestInput.getAttribute('aria-describedby');
    expect(helpId).toBeTruthy();
    const help = document.getElementById(helpId ?? '');
    expect(help).toHaveTextContent(/prefix optional/i);
    expect(help).toHaveTextContent(/sha256/);
  });

  describe('identity and narrow widths', () => {
    const rawDigestValue = 'b'.repeat(64);
    const rawDigest = `sha256:${rawDigestValue}`;
    const rawHit = {
      ...theHit,
      format: 'raw',
      asset_path: `blob/${rawDigestValue}`,
      package_version: rawDigestValue,
      digest: { algorithm: 'sha256', value: rawDigestValue },
    };

    const searchReturning = (hits: unknown[]) => {
      server.use(
        http.get('/api/v1/search', () =>
          HttpResponse.json({
            total: hits.length,
            more: false,
            limit: 20,
            offset: 0,
            results: hits,
          })
        )
      );
    };

    const renderBrowse = () =>
      render(
        <MemoryRouter initialEntries={['/console/browse']}>
          <BrowseView />
        </MemoryRouter>
      );

    afterEach(() => {
      document.documentElement.classList.remove('dark');
      Object.defineProperty(window, 'innerWidth', {
        configurable: true,
        value: 1024,
      });
    });

    it('labels a Raw digest that is the version once, as a digest, with its full value copyable', async () => {
      const written: string[] = [];
      Object.defineProperty(navigator, 'clipboard', {
        configurable: true,
        value: {
          writeText: async (text: string) => {
            written.push(text);
          },
        },
      });
      searchReturning([rawHit]);
      renderBrowse();

      const link = await screen.findByRole('link', { name: 'requests' });
      const row = link.closest('li');
      expect(row).not.toBeNull();
      const inRow = within(row as HTMLElement);
      expect(inRow.getByText('Digest')).toBeInTheDocument();
      const digestShown = inRow.getByText(rawDigest);
      expect(digestShown).toHaveAttribute('title', rawDigest);
      // The bare hex is not also shown, unlabelled, as a version.
      expect(inRow.queryByText(rawDigestValue)).toBeNull();
      // Size and trust state in words stay in the card.
      expect(inRow.getByText('2.0 KiB')).toBeInTheDocument();
      expect(inRow.getByText('Trusted')).toBeInTheDocument();

      await userEvent.click(
        inRow.getByRole('button', { name: `Copy digest ${rawDigest}` })
      );
      expect(written).toEqual([rawDigest]);
    });

    it('finds the same Raw result when searching by the copied digest value', async () => {
      const seenDigests: Array<string | null> = [];
      server.use(
        http.get('/api/v1/search', ({ request }) => {
          const digest = new URL(request.url).searchParams.get('digest');
          seenDigests.push(digest);
          const hits = digest === null || digest === rawDigest ? [rawHit] : [];
          return HttpResponse.json({
            total: hits.length,
            more: false,
            limit: 20,
            offset: 0,
            results: hits,
          });
        })
      );
      renderBrowse();
      await screen.findByRole('link', { name: 'requests' });

      const user = userEvent.setup();
      await user.type(screen.getByLabelText('Digest'), rawDigest);
      await user.click(screen.getByTestId('browse-search-button'));

      expect(
        await screen.findByRole('link', { name: 'requests' })
      ).toBeInTheDocument();
      expect(seenDigests).toContain(rawDigest);
    });

    it('keeps a version different from the digest visible and offers no digest copy', async () => {
      searchReturning([theHit]);
      renderBrowse();

      const link = await screen.findByRole('link', { name: 'requests' });
      const row = link.closest('li') as HTMLElement;
      expect(within(row).getByText('2.32.3')).toBeInTheDocument();
      expect(
        within(row).queryByRole('button', { name: /^Copy digest/ })
      ).toBeNull();
    });

    it.each([320, 375, 768, 1280])(
      'contains a long Raw identity inside the card at %spx width',
      async width => {
        Object.defineProperty(window, 'innerWidth', {
          configurable: true,
          value: width,
        });
        window.dispatchEvent(new Event('resize'));
        searchReturning([
          {
            ...rawHit,
            package_name: 'a-very-long-package-name-that-keeps-going-and-going',
            asset_path: `some/very/long/${'path'.repeat(16)}/${rawDigestValue}`,
          },
        ]);
        renderBrowse();

        const link = await screen.findByRole('link', {
          name: 'a-very-long-package-name-that-keeps-going-and-going',
        });
        const row = link.closest('li') as HTMLElement;
        expect(row.className).toContain('min-w-0');
        // The identity column may shrink below its content and the
        // name, context and digest truncate instead of widening.
        expect(link.parentElement?.className).toContain('min-w-0');
        expect(link.firstElementChild?.className).toContain('truncate');
        const context = link.nextElementSibling as HTMLElement;
        expect(context.className).toContain('truncate');
        expect(context.textContent).toContain('libs');
        expect(within(row).getByText(rawDigest).className).toContain(
          'truncate'
        );
        // Size and trust state wrap below instead of pushing out.
        const meta = row.lastElementChild as HTMLElement;
        expect(meta.className).toContain('flex-wrap');
        expect(within(row).getByText('2.0 KiB')).toBeInTheDocument();
        expect(within(row).getByText('Trusted')).toBeInTheDocument();
      }
    );

    it('distinguishes rows with the same package name by their repository context', async () => {
      searchReturning([
        theHit,
        {
          ...theHit,
          repository: 'other-repo',
          asset_path: 'requests/other.tar.gz',
        },
      ]);
      renderBrowse();

      const links = await screen.findAllByRole('link', { name: 'requests' });
      expect(links).toHaveLength(2);
      const contexts = links.map(link => {
        const row = link.closest('li') as HTMLElement;
        return {
          href: link.getAttribute('href') ?? '',
          text: row.textContent ?? '',
        };
      });
      expect(contexts[0]?.href).toContain('/console/packages/libs/');
      expect(contexts[0]?.text).toContain('libs');
      expect(contexts[1]?.href).toContain('/console/packages/other-repo/');
      expect(contexts[1]?.text).toContain('other-repo');
    });

    it('keeps filter, page and form after a width and theme change', async () => {
      server.use(
        http.get('/api/v1/search', ({ request }) => {
          const offset = Number(
            new URL(request.url).searchParams.get('offset') ?? '0'
          );
          return HttpResponse.json({
            total: null,
            more: offset === 0,
            limit: 20,
            offset,
            results: [theHit],
          });
        })
      );
      render(
        <MemoryRouter
          initialEntries={['/console/browse?package=requests&offset=20']}
        >
          <BrowseView />
        </MemoryRouter>
      );

      await screen.findByRole('link', { name: 'requests' });
      const pageLabel = screen.getByTestId('browse-pagination-page-label');
      expect(pageLabel).toHaveTextContent('Page 2');
      expect(screen.getByLabelText('Package')).toHaveValue('requests');

      document.documentElement.classList.add('dark');
      Object.defineProperty(window, 'innerWidth', {
        configurable: true,
        value: 320,
      });
      window.dispatchEvent(new Event('resize'));

      expect(pageLabel).toHaveTextContent('Page 2');
      expect(screen.getByLabelText('Package')).toHaveValue('requests');
      expect(
        await screen.findByRole('link', { name: 'requests' })
      ).toBeInTheDocument();
    });
  });
});
