/**
 * The browser of the assets.
 *
 * What is measured here is what the console says when the API could not
 * count the matches and when the API could not answer, how URL search
 * state and browser history drive the query, and that only parameters
 * accepted by `GET /api/v1/search` are sent.
 */

import { http, HttpResponse, delay } from 'msw';
import { screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import {
  MemoryRouter,
  Route,
  Routes,
  useLocation,
  useNavigate,
} from 'react-router-dom';
import { beforeEach, describe, expect, it } from 'vitest';

import ConsoleBrowsePage from '@/pages/console/ConsoleBrowsePage';
import ConsolePackagePage from '@/pages/console/ConsolePackagePage';
import SearchPage from '@/pages/search/SearchPage';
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
        '?repository=libs&package=requests&version=2.32.3&text=requests&format=pypi&digest=sha256%3Afilter&tag=stable&offset=40',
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
            await screen.findByText(`From ${params.get('offset') ?? '0'}`)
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

  it('powers global search page via BrowseView and maps q and format to backend contract', async () => {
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
      <MemoryRouter initialEntries={['/search?q=requests&format=pypi']}>
        <SearchPage />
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

    expect(await screen.findByText('From 0')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Previous' })).toBeDisabled();
    const nextButton = screen.getByRole('button', { name: 'Next' });
    expect(nextButton).toBeEnabled();

    await user.click(nextButton);

    expect(await screen.findByText('From 20')).toBeInTheDocument();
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
      <MemoryRouter initialEntries={['/search?q=ab']}>
        <SearchPage />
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
    await user.type(screen.getByLabelText('Digest'), 'sha256:deadbeef');
    await user.click(screen.getByRole('button', { name: 'Search' }));

    await waitFor(() => {
      expect(capturedParams).toHaveLength(2);
    });
    expect(capturedParams[1]).toEqual({
      repository: 'libs',
      package: 'requests',
      digest: 'sha256:deadbeef',
      limit: '20',
      offset: '0',
    });
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });
});
