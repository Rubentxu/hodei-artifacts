/**
 * The browser of the assets of the catalog.
 *
 * The search asks the API for one page and the console shows that page.
 * When the API could not count how many matches there are, it says that
 * there are more and the console says it too: a total that was not
 * counted is not a total, and showing "0 results" when the page is full
 * is the kind of lie that makes somebody believe the catalog is empty.
 *
 * The filters are written the way the API reads them, and the page is a
 * fact of the request, not of the browser: the address of the console
 * carries what is being searched, so a link to a page of results is a
 * link somebody else can open.
 *
 * The digest is the one filter the console reads more leniently than
 * the API: the rows show the bare hex value, so the bare form is
 * accepted and always sent in the canonical `algorithm:value` form
 * the API requires. A partial or malformed digest is refused next to
 * the field before anything is sent, and a refusal the API still
 * makes about the digest is shown there too, with the reason the API
 * gave, instead of the generic notice. The API contract itself does
 * not change.
 */

import { useEffect, useMemo, useState } from 'react';
import type { FormEvent } from 'react';
import { Link, useLocation, useSearchParams } from 'react-router-dom';
import { Check, Copy, Search } from 'lucide-react';

import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { Card, CardContent } from '@/components/ui/Card';
import { Input } from '@/components/ui/Input';
import { Spinner } from '@/components/ui/Spinner';

import type { SearchParams } from '../api/consoleApi';
import { failureOf } from '../api/errors';
import type { SearchHit } from '../api/types';
import { useCapabilities, useSearch } from '../hooks/useConsole';
import {
  buildPackageDetailPath,
  digestsMatch,
  formatDigest,
  normalizeDigestFilter,
} from '../lib/packageReference';
import { FailureNotice } from './FailureNotice';
import { formatLabel } from './formatLabels';
import { TRUST_EXPLANATIONS, TRUST_LABELS, TRUST_VARIANT } from './trustLabels';

/** How many results the page brings. */
const PAGE_SIZE = 20;

/**
 * Minimum number of Unicode characters required for `search_text` by
 * `GET /api/v1/search` (aligned with backend `MIN_TEXT_LEN = 3`).
 */
const MIN_SEARCH_TEXT_LEN = 3;

/** DOM id linking the text search input to its accessible validation alert. */
const TEXT_ERROR_ID = 'browse-text-error';

/** DOM id linking the digest input to its accessible validation alert. */
const DIGEST_ERROR_ID = 'browse-digest-error';

/** DOM id linking the digest input to its help text. */
const DIGEST_HELP_ID = 'browse-digest-help';

/** What a partial or malformed digest filter is missing, said next to the field. */
const DIGEST_FILTER_MESSAGE =
  'Enter a full digest: 64 hex (sha256) or 128 hex (sha512), with or without the prefix.';

/**
 * The reason the API gave for a failed request, when it gave one.
 *
 * The search answers a `400` with a JSON body in a text response, so
 * the body can arrive already parsed or as JSON text; a plain reason
 * travels as plain text. Only the reason is taken: the kind keeps
 * travelling through `failureOf` for every other failure.
 */
const serverMessageOf = (error: unknown): string | undefined => {
  if (typeof error !== 'object' || error === null) return undefined;
  const data = (error as { response?: { data?: unknown } }).response?.data;
  const fromBody = (body: unknown): string | undefined => {
    if (typeof body === 'string') {
      const trimmed = body.trim();
      if (!trimmed) return undefined;
      try {
        return fromBody(JSON.parse(trimmed) as unknown);
      } catch {
        return trimmed;
      }
    }
    if (typeof body === 'object' && body !== null) {
      const message = (body as { message?: unknown }).message;
      if (typeof message === 'string' && message.trim()) {
        return message.trim();
      }
    }
    return undefined;
  };
  return fromBody(data);
};

/**
 * Returns true when a trimmed text query is non-empty but shorter than
 * `MIN_SEARCH_TEXT_LEN` Unicode scalar values.
 */
const isSearchTextTooShort = (raw: string): boolean => {
  const trimmed = raw.trim();
  return trimmed.length > 0 && Array.from(trimmed).length < MIN_SEARCH_TEXT_LEN;
};

/** The bytes, in the unit that reads well. */
const theSize = (bytes: number): string => {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
};

/** Parses a non-negative integer offset from URL search params. */
const parseOffset = (raw: string | null): number => {
  const parsed = Number(raw ?? '0');
  if (!Number.isFinite(parsed) || parsed <= 0) return 0;
  return Math.floor(parsed);
};

export interface BrowseViewProps {
  /**
   * When provided, scopes exploration to a single repository and locks
   * the repository filter to that name.
   */
  repository?: string;
}

export const BrowseView = ({
  repository: lockedRepository,
}: BrowseViewProps = {}) => {
  const [params, setParams] = useSearchParams();
  const { search: browseSearch } = useLocation();

  const urlRepository = params.get('repository') ?? '';
  const effectiveRepository = lockedRepository ?? urlRepository;
  const packageName = params.get('package') ?? '';
  const version = params.get('version') ?? '';
  const digest = params.get('digest') ?? '';
  const tag = params.get('tag') ?? '';
  const rawAttribute = params.get('attribute') ?? '';
  const format =
    params.get('format') ??
    (rawAttribute.startsWith('format=')
      ? rawAttribute.slice('format='.length)
      : '');
  const text =
    params.get('text') ?? params.get('q') ?? params.get('query') ?? '';
  const trimmedUrlText = text.trim();
  const urlTextTooShort = isSearchTextTooShort(text);
  const urlDigest = normalizeDigestFilter(digest);
  const urlDigestInvalid = urlDigest.kind === 'invalid';
  const urlDigestCanonical =
    urlDigest.kind === 'valid' ? urlDigest.canonical : undefined;
  const offset = parseOffset(params.get('offset'));

  const [draft, setDraft] = useState({
    repository: effectiveRepository,
    package: packageName,
    version,
    digest,
    tag,
    format,
    text,
  });
  const [textValidationShown, setTextValidationShown] =
    useState(urlTextTooShort);
  const [digestValidationShown, setDigestValidationShown] =
    useState(urlDigestInvalid);

  // Keep form inputs synchronized with URL search params on back/forward navigation.
  useEffect(() => {
    setDraft({
      repository: effectiveRepository,
      package: packageName,
      version,
      digest,
      tag,
      format,
      text,
    });
    setTextValidationShown(isSearchTextTooShort(text));
    setDigestValidationShown(normalizeDigestFilter(digest).kind === 'invalid');
  }, [effectiveRepository, packageName, version, digest, tag, format, text]);

  const attribute = format
    ? `format=${format}`
    : rawAttribute && !rawAttribute.startsWith('format=')
      ? rawAttribute
      : undefined;

  const query = useMemo<SearchParams>(
    () => ({
      repository: effectiveRepository || undefined,
      package: packageName || undefined,
      version: version || undefined,
      digest: urlDigestCanonical,
      tag: tag || undefined,
      attribute,
      text: trimmedUrlText || undefined,
      limit: PAGE_SIZE,
      offset,
    }),
    [
      effectiveRepository,
      packageName,
      version,
      urlDigestCanonical,
      tag,
      attribute,
      trimmedUrlText,
      offset,
    ]
  );

  const capabilities = useCapabilities();
  const formatOptions = useMemo(() => {
    const served = capabilities.data?.formats ?? [];
    const options = served.map(candidate => ({
      value: candidate.name,
      label: formatLabel(candidate.name),
    }));
    if (
      draft.format &&
      !options.some(option => option.value === draft.format)
    ) {
      options.push({
        value: draft.format,
        label: formatLabel(draft.format),
      });
    }
    return options;
  }, [capabilities.data, draft.format]);

  const search = useSearch(query, !urlTextTooShort && !urlDigestInvalid);

  const textError =
    textValidationShown && isSearchTextTooShort(draft.text)
      ? `Text search requires at least ${MIN_SEARCH_TEXT_LEN} characters.`
      : undefined;

  const digestClientError =
    digestValidationShown &&
    normalizeDigestFilter(draft.digest).kind === 'invalid'
      ? DIGEST_FILTER_MESSAGE
      : undefined;

  // A refusal the API still makes about the digest keeps the reason
  // the API gave, next to the field: the generic notice would lose
  // exactly the part that says what form is expected.
  const serverMessage = search.error
    ? serverMessageOf(search.error)
    : undefined;
  const digestServerError =
    serverMessage && /digest/i.test(serverMessage) ? serverMessage : undefined;

  const digestError = digestClientError ?? digestServerError;

  const submit = (event: FormEvent) => {
    event.preventDefault();
    const textInvalid = isSearchTextTooShort(draft.text);
    setTextValidationShown(textInvalid);
    const normalizedDigest = normalizeDigestFilter(draft.digest);
    setDigestValidationShown(normalizedDigest.kind === 'invalid');
    if (textInvalid || normalizedDigest.kind === 'invalid') {
      return;
    }
    const next = new URLSearchParams();
    const repoValue = lockedRepository ? '' : draft.repository.trim();
    if (repoValue) next.set('repository', repoValue);
    if (draft.package.trim()) next.set('package', draft.package.trim());
    if (draft.version.trim()) next.set('version', draft.version.trim());
    if (normalizedDigest.kind === 'valid') {
      next.set('digest', normalizedDigest.canonical);
    }
    if (draft.tag.trim()) next.set('tag', draft.tag.trim());
    if (draft.format) next.set('format', draft.format);
    else if (rawAttribute && !rawAttribute.startsWith('format=')) {
      next.set('attribute', rawAttribute);
    }
    if (draft.text.trim()) next.set('text', draft.text.trim());
    setParams(next);
  };

  const reset = () => {
    setDraft({
      repository: lockedRepository ?? '',
      package: '',
      version: '',
      digest: '',
      tag: '',
      format: '',
      text: '',
    });
    setTextValidationShown(false);
    setDigestValidationShown(false);
    setParams(new URLSearchParams());
  };

  const goTo = (nextOffset: number) => {
    const next = new URLSearchParams(params);
    if (nextOffset <= 0) {
      next.delete('offset');
    } else {
      next.set('offset', String(nextOffset));
    }
    setParams(next);
  };

  // The pager reads as pages, not as an offset. A total the API did
  // not count is never invented: then the page is named with the
  // "more" the API did report, or on its own when there is no more.
  const currentPage = Math.floor(offset / PAGE_SIZE) + 1;
  const searchTotal = search.data?.total ?? null;
  const searchMore = search.data?.more ?? false;
  const shownOnPage = search.data?.results.length ?? 0;
  const totalPages =
    searchTotal !== null
      ? Math.max(1, Math.ceil(searchTotal / PAGE_SIZE))
      : null;
  const pageLabel =
    totalPages !== null
      ? `Page ${currentPage} of ${totalPages}` +
        (shownOnPage > 0
          ? ` — ${offset + 1}–${offset + shownOnPage} of ${searchTotal}`
          : '')
      : searchMore
        ? `Page ${currentPage} — more after this page`
        : `Page ${currentPage}`;

  const hasFilters = Boolean(
    (!lockedRepository && effectiveRepository) ||
      packageName ||
      version ||
      digest ||
      tag ||
      format ||
      text ||
      rawAttribute
  );

  return (
    <div className="flex min-w-0 flex-col gap-6">
      <form
        onSubmit={submit}
        className="flex flex-col gap-3"
        role="search"
        data-testid="browse-filters-form"
      >
        <div className="grid gap-3 md:grid-cols-4">
          <Input
            label="Repository"
            data-testid="browse-filter-repository"
            value={draft.repository}
            disabled={Boolean(lockedRepository)}
            onChange={event =>
              setDraft({ ...draft, repository: event.target.value })
            }
            placeholder="libs"
          />
          <Input
            label="Package"
            data-testid="browse-filter-package"
            value={draft.package}
            onChange={event =>
              setDraft({ ...draft, package: event.target.value })
            }
            placeholder="requests"
          />
          <Input
            label="Version"
            data-testid="browse-filter-version"
            value={draft.version}
            onChange={event =>
              setDraft({ ...draft, version: event.target.value })
            }
            placeholder="2.32.3"
          />
          <div className="w-full">
            <Input
              label="Text"
              data-testid="browse-filter-text"
              value={draft.text}
              variant={textError ? 'error' : 'default'}
              aria-invalid={textError ? 'true' : undefined}
              aria-describedby={textError ? TEXT_ERROR_ID : undefined}
              onChange={event => {
                const nextText = event.target.value;
                setDraft({ ...draft, text: nextText });
                if (textValidationShown && !isSearchTextTooShort(nextText)) {
                  setTextValidationShown(false);
                }
              }}
              placeholder="anything in the asset (min 3 chars)"
            />
            {textError && (
              <p
                id={TEXT_ERROR_ID}
                role="alert"
                className="mt-1 text-xs text-[var(--hodei-danger-text)]"
              >
                {textError}
              </p>
            )}
          </div>
        </div>
        <div className="grid gap-3 md:grid-cols-3">
          <div className="w-full">
            <label
              htmlFor="browse-format"
              className="mb-1 block text-sm font-medium text-foreground"
            >
              Format
            </label>
            <select
              id="browse-format"
              data-testid="browse-filter-format"
              value={draft.format}
              onChange={event =>
                setDraft({ ...draft, format: event.target.value })
              }
              className="flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm ring-offset-background focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2"
            >
              <option value="">All formats</option>
              {formatOptions.map(option => (
                <option key={option.value} value={option.value}>
                  {option.label}
                </option>
              ))}
            </select>
          </div>
          <div className="w-full">
            <Input
              label="Digest"
              data-testid="browse-filter-digest"
              value={draft.digest}
              variant={digestError ? 'error' : 'default'}
              aria-invalid={digestError ? 'true' : undefined}
              aria-describedby={digestError ? DIGEST_ERROR_ID : DIGEST_HELP_ID}
              onChange={event => {
                const nextDigest = event.target.value;
                setDraft({ ...draft, digest: nextDigest });
                if (
                  digestValidationShown &&
                  normalizeDigestFilter(nextDigest).kind !== 'invalid'
                ) {
                  setDigestValidationShown(false);
                }
              }}
              placeholder="sha256:... or bare hex"
            />
            {digestError ? (
              <p
                id={DIGEST_ERROR_ID}
                role="alert"
                className="mt-1 text-xs text-[var(--hodei-danger-text)]"
              >
                {digestError}
              </p>
            ) : (
              <p
                id={DIGEST_HELP_ID}
                className="mt-1 text-xs text-[var(--hodei-text-muted)]"
              >
                Full digest: 64 hex (sha256) or 128 hex (sha512); prefix
                optional.
              </p>
            )}
          </div>
          <Input
            label="Tag"
            data-testid="browse-filter-tag"
            value={draft.tag}
            onChange={event => setDraft({ ...draft, tag: event.target.value })}
            placeholder="latest"
          />
        </div>
        <div className="flex justify-end gap-2">
          {hasFilters && (
            <Button
              type="button"
              variant="outline"
              onClick={reset}
              data-testid="browse-reset-button"
            >
              Reset
            </Button>
          )}
          <Button
            type="submit"
            leftIcon={<Search />}
            data-testid="browse-search-button"
          >
            Search
          </Button>
        </div>
      </form>

      {search.isFetching && (
        <div
          className="flex items-center gap-2 text-sm text-[var(--hodei-text-muted)]"
          role="status"
        >
          <Spinner />
          Searching…
        </div>
      )}

      {search.error && !digestServerError && (
        <FailureNotice
          failure={failureOf(search.error)}
          headingLevel={2}
          operation="Searching artifacts"
        />
      )}

      {/* The page says nothing about how much there is until it has
          asked: a summary that says "0 results" while the search is on
          its way is a summary that says something that is not known. */}
      {!search.error && search.data && (
        <Card>
          <CardContent className="flex flex-col gap-3">
            <TheSummary
              total={search.data?.total ?? null}
              more={search.data?.more ?? false}
              shown={search.data?.results.length ?? 0}
              offset={offset}
            />

            {search.data?.results.length === 0 ? (
              <p className="text-sm text-[var(--hodei-text-muted)]">
                Nothing matches what was asked for.
              </p>
            ) : (
              <ul
                className="flex min-w-0 flex-col divide-y divide-[var(--hodei-border)]"
                data-testid="browse-results-list"
              >
                {search.data?.results.map((hit, index) => (
                  <TheResult
                    key={`${hit.repository}/${hit.asset_path}`}
                    hit={hit}
                    index={index}
                    browseSearch={browseSearch}
                  />
                ))}
              </ul>
            )}

            <div
              className="flex min-w-0 flex-wrap items-center justify-between gap-2"
              data-testid="browse-pagination"
            >
              <Button
                variant="outline"
                onClick={() => goTo(Math.max(0, offset - PAGE_SIZE))}
                disabled={offset === 0}
                data-testid="browse-pagination-previous"
              >
                Previous
              </Button>
              <span
                className="text-xs text-[var(--hodei-text-muted)]"
                data-testid="browse-pagination-page-label"
              >
                {pageLabel}
              </span>
              <Button
                variant="outline"
                onClick={() => goTo(offset + PAGE_SIZE)}
                disabled={!search.data?.more}
                data-testid="browse-pagination-next"
              >
                Next
              </Button>
            </div>
          </CardContent>
        </Card>
      )}
    </div>
  );
};

interface TheSummaryProps {
  total: number | null;
  more: boolean;
  shown: number;
  offset: number;
}

/**
 * What the page says about how much there is.
 *
 * A counted total is said as it is. An uncounted one is said as "more",
 * because that is all that is known: the API did not walk the whole
 * catalog to count it, and the console does not invent a number.
 */
const TheSummary = ({ total, more, shown, offset }: TheSummaryProps) => (
  <p
    className="text-sm text-[var(--hodei-text-muted)]"
    role="status"
    data-testid="browse-results-summary"
  >
    {total === null ? (
      more ? (
        shown > 0 ? (
          <>More than {offset + shown} results.</>
        ) : (
          <>More results available.</>
        )
      ) : (
        <>
          {shown} {shown === 1 ? 'result' : 'results'}.
        </>
      )
    ) : (
      <>
        {total} {total === 1 ? 'result' : 'results'}
        {more ? ', more after this page' : ''}
      </>
    )}
  </p>
);

interface TheResultProps {
  hit: SearchHit;
  index: number;
  browseSearch: string;
}

const TheResult = ({ hit, index, browseSearch }: TheResultProps) => {
  const [digestCopied, setDigestCopied] = useState(false);
  const digestValue = formatDigest(hit.digest);
  // In Raw the version is the digest itself: naming both would show
  // the same value twice, once unlabelled as a version. The value is
  // shown once, labelled as the digest, with its full text recoverable
  // (title, accessible copy label) and copyable; a version that says
  // something else stays visible as the version.
  const versionIsDigest =
    hit.package_version.trim().length > 0 &&
    digestsMatch(hit.package_version, hit.digest);
  const displayName = hit.package_name || hit.asset_path;
  const contextLine = `${hit.repository} · ${hit.format} · ${hit.asset_path}`;

  const copyDigest = async () => {
    try {
      await navigator.clipboard.writeText(digestValue);
      setDigestCopied(true);
      setTimeout(() => {
        setDigestCopied(false);
      }, 2000);
    } catch {
      setDigestCopied(false);
    }
  };

  return (
    <li
      className="flex min-w-0 flex-wrap items-center justify-between gap-3 py-3"
      data-testid={`browse-result-${index}`}
    >
      <div className="flex min-w-0 flex-1 flex-col">
        {/* WCAG 2.5.8: a 24px minimum touch target, without enlarging the type. */}
        <Link
          to={buildPackageDetailPath(hit.repository, hit.asset_path)}
          state={{ browseSearch }}
          title={displayName}
          className="inline-flex min-h-6 min-w-0 max-w-full items-center text-sm font-medium text-[var(--hodei-text)] hover:text-[var(--hodei-link)]"
        >
          <span className="min-w-0 truncate">{displayName}</span>
        </Link>
        <span
          className="min-w-0 truncate text-xs text-[var(--hodei-text-muted)]"
          title={contextLine}
        >
          {contextLine}
        </span>
        {hit.trust_state === 'quarantined' && (
          <span className="text-xs text-[var(--hodei-text-muted)]">
            {TRUST_EXPLANATIONS[hit.trust_state]}
          </span>
        )}
        {versionIsDigest && (
          <span className="flex min-w-0 items-center gap-1 text-xs text-[var(--hodei-text-muted)]">
            <span className="shrink-0">Digest</span>
            <span
              className="min-w-0 truncate font-mono text-[var(--hodei-text)]"
              title={digestValue}
            >
              {digestValue}
            </span>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              onClick={() => {
                void copyDigest();
              }}
              aria-label={`Copy digest ${digestValue}`}
              className="min-h-6 min-w-6 shrink-0 px-1"
              data-testid={`browse-result-${index}-copy-digest`}
            >
              {digestCopied ? (
                <Check aria-hidden="true" />
              ) : (
                <Copy aria-hidden="true" />
              )}
            </Button>
          </span>
        )}
      </div>

      <div className="flex min-w-0 flex-wrap items-center gap-3">
        {!versionIsDigest && (
          <span
            className="min-w-0 max-w-full truncate text-xs text-[var(--hodei-text-muted)]"
            title={hit.package_version || undefined}
          >
            {hit.package_version}
          </span>
        )}
        <span className="shrink-0 text-xs text-[var(--hodei-text-muted)]">
          {theSize(hit.size_bytes)}
        </span>
        <Badge variant={TRUST_VARIANT[hit.trust_state]}>
          {TRUST_LABELS[hit.trust_state]}
        </Badge>
      </div>
    </li>
  );
};
