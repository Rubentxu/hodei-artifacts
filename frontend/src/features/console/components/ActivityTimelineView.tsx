/**
 * The account activity line: audit, risk, runtime and artifact usage
 * as one chronological timeline, with the audit delivery sources as
 * its facet.
 *
 * One line, not one table per resource: the audit history is the
 * account-wide spine (the only read that lists a whole account), and
 * the per-artifact reads — a risk assessment, runtime observations,
 * usage windows — join it at their own timestamps when the screen is
 * opened scoped to an artifact. At account scope those reads have no
 * list to join from: the contract requires an artifact HRN (risk,
 * runtime) or an exact repository/digest triple (usage), so the line
 * is the audit history and says so.
 *
 * Each read carries its own permission, enforced by the service
 * before any data is read. A refusal is shown in place, in one
 * sentence, and renders nothing of that read: no entries, no source
 * rows, nothing cached from a permitted moment. Empty (the read
 * answered and there is nothing there), denied and error are three
 * different presentations, never one another.
 *
 * The filters are client-side over the entries loaded so far: the
 * audit contract paginates by cursor (`limit`/`cursor`) and offers
 * no time, entity or action parameter, and the per-artifact reads do
 * not paginate. The copy at the filters says exactly that.
 */

import { useMemo, useState } from 'react';
import { Link } from 'react-router-dom';
import { RefreshCw } from 'lucide-react';

import { Button } from '@/components/ui/Button';
import { Input } from '@/components/ui/Input';
import { Spinner } from '@/components/ui/Spinner';

import { failureOf, type Failure } from '../api/errors';
import {
  useArtifactUsage,
  useAuditEvents,
  useAuditSources,
  useRiskAssessment,
  useRuntimeObservations,
} from '../hooks/useConsole';
import {
  auditEntryOf,
  filterEntries,
  mergeChronologically,
  riskEntryOf,
  runtimeEntriesOf,
  usageEntriesOf,
  type ActivityEntry,
  type ActivityEntryKind,
  type ActivityFilters,
} from '../lib/activityTimeline';
import { FailureNotice } from './FailureNotice';

const KIND_LABELS: Record<ActivityEntryKind, string> = {
  audit: 'Audit',
  risk: 'Risk',
  runtime: 'Runtime',
  usage: 'Usage',
};

/** The scope an artifact detail opens this screen with. */
export interface ActivityScope {
  artifactHrn?: string;
  repository?: string;
  digest?: string;
}

export interface ActivityTimelineViewProps {
  scope?: ActivityScope;
}

const formatWhen = (iso: string): string =>
  new Date(iso).toLocaleString('en-GB', {
    day: '2-digit',
    month: 'short',
    year: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hour12: false,
  });

/** One refusal or failure, with the sentence that names its permission. */
const SourceFailure = ({
  failure,
  operation,
  permissionSentence,
  onRetry,
}: {
  failure: Failure;
  operation: string;
  permissionSentence?: string;
  onRetry: () => void;
}) => (
  <div className="flex flex-col gap-2">
    <FailureNotice failure={failure} operation={operation} />
    {failure.kind === 'permission' && permissionSentence && (
      <p className="text-sm text-gray-700">{permissionSentence}</p>
    )}
    <div>
      <Button
        variant="outline"
        size="sm"
        onClick={() => {
          onRetry();
        }}
        leftIcon={<RefreshCw />}
      >
        Try again
      </Button>
    </div>
  </div>
);

const KIND_CHIP_CLASS =
  'rounded-full border px-3 py-1 text-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2';

export const ActivityTimelineView = ({ scope }: ActivityTimelineViewProps) => {
  const artifactHrn = scope?.artifactHrn ?? '';
  const repository = scope?.repository ?? '';
  const digest = scope?.digest ?? '';
  const scoped = artifactHrn.length > 0;
  const usageScoped = repository.length > 0 && digest.length > 0;

  const audit = useAuditEvents(50);
  const sources = useAuditSources();
  const risk = useRiskAssessment(artifactHrn, scoped);
  const runtime = useRuntimeObservations(artifactHrn, scoped);
  const usage = useArtifactUsage(repository, digest, usageScoped);

  const [kindFilter, setKindFilter] = useState<ActivityFilters['kind']>('all');
  const [textFilter, setTextFilter] = useState('');
  const [fromFilter, setFromFilter] = useState('');
  const [toFilter, setToFilter] = useState('');
  const [deliveryFilter, setDeliveryFilter] = useState<string>('all');

  const auditPages = audit.data?.pages ?? [];
  const lastAuditPage = auditPages[auditPages.length - 1];

  const entries = useMemo<ActivityEntry[]>(() => {
    const composed: ActivityEntry[] = [];
    // A failed audit read contributes no entries: a refusal renders
    // nothing of the history, not even a stale page of it.
    if (!audit.error) {
      for (const page of auditPages) {
        for (const event of page.events) {
          if (usageScoped && event.digest !== digest) {
            continue;
          }
          composed.push(auditEntryOf(event));
        }
      }
    }
    if (!risk.error && risk.data) {
      composed.push(riskEntryOf(risk.data));
    }
    if (!runtime.error && runtime.data) {
      composed.push(...runtimeEntriesOf(runtime.data));
    }
    if (!usage.error && usage.data) {
      composed.push(...usageEntriesOf(usage.data));
    }
    return mergeChronologically(composed);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    audit.data,
    audit.error,
    risk.data,
    risk.error,
    runtime.data,
    runtime.error,
    usage.data,
    usage.error,
    digest,
    usageScoped,
  ]);

  const visible = useMemo(
    () =>
      filterEntries(entries, {
        kind: kindFilter,
        text: textFilter,
        from: fromFilter ? new Date(fromFilter).toISOString() : undefined,
        to: toFilter ? new Date(toFilter).toISOString() : undefined,
        deliveryState: deliveryFilter,
      }),
    [entries, kindFilter, textFilter, fromFilter, toFilter, deliveryFilter]
  );

  const filtersActive =
    kindFilter !== 'all' ||
    textFilter.trim() !== '' ||
    fromFilter !== '' ||
    toFilter !== '' ||
    deliveryFilter !== 'all';

  const scopedLoading =
    (scoped && (risk.isPending || runtime.isPending)) ||
    (usageScoped && usage.isPending);

  const kindOptions: { value: ActivityFilters['kind']; label: string }[] = [
    { value: 'all', label: 'All' },
    { value: 'audit', label: 'Audit' },
    ...(scoped
      ? [
          { value: 'risk' as const, label: 'Risk' },
          { value: 'runtime' as const, label: 'Runtime' },
        ]
      : []),
    ...(usageScoped ? [{ value: 'usage' as const, label: 'Usage' }] : []),
  ];

  return (
    <div className="flex min-w-0 flex-col gap-8">
      {scoped && (
        <div className="min-w-0 rounded-md border border-gray-200 bg-gray-50 px-4 py-3 text-sm text-gray-700">
          <p className="min-w-0">
            Scoped to artifact{' '}
            <span
              className="break-all font-mono font-semibold text-gray-900"
              title={artifactHrn}
            >
              {artifactHrn}
            </span>
            {usageScoped && (
              <>
                {' '}
                — repository{' '}
                <span
                  className="break-all font-semibold text-gray-900"
                  title={repository}
                >
                  {repository}
                </span>{' '}
                at{' '}
                <span className="break-all font-mono" title={digest}>
                  {digest}
                </span>
                . Audit events are narrowed to this digest; risk, runtime and
                usage join the same line at their own times.
              </>
            )}
          </p>
          {/* WCAG 2.5.8: a 24px minimum touch target height, without enlarging the type. */}
          <Link
            className="mt-1 inline-flex min-h-6 items-center text-[var(--hodei-link)] underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--hodei-focus-ring)] focus-visible:ring-offset-2 focus-visible:ring-offset-[var(--hodei-surface)]"
            to="/console/activity"
          >
            View the whole account activity
          </Link>
        </div>
      )}

      <section aria-labelledby="activity-timeline-heading">
        <h2
          id="activity-timeline-heading"
          className="text-base font-semibold text-gray-900"
        >
          Timeline — what happened, newest first
        </h2>

        <div className="mt-4 flex flex-col gap-3">
          <div
            className="flex flex-wrap items-center gap-2"
            role="group"
            aria-label="Event type"
          >
            {kindOptions.map(option => (
              <button
                key={option.value}
                type="button"
                aria-pressed={kindFilter === option.value}
                onClick={() => {
                  setKindFilter(option.value);
                }}
                className={`${KIND_CHIP_CLASS} ${
                  kindFilter === option.value
                    ? 'border-gray-900 bg-gray-900 text-white'
                    : 'border-gray-300 bg-white text-gray-700'
                }`}
              >
                {option.label}
              </button>
            ))}
          </div>

          <div className="grid gap-3 md:grid-cols-4">
            <Input
              label="Search action, resource or actor"
              value={textFilter}
              onChange={event => {
                setTextFilter(event.target.value);
              }}
              placeholder="e.g. promote"
            />
            <div>
              <label
                htmlFor="activity-from"
                className="mb-1 block text-sm font-medium text-foreground"
              >
                From
              </label>
              <input
                id="activity-from"
                type="datetime-local"
                value={fromFilter}
                onChange={event => {
                  setFromFilter(event.target.value);
                }}
                className="flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm ring-offset-background focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2"
              />
            </div>
            <div>
              <label
                htmlFor="activity-to"
                className="mb-1 block text-sm font-medium text-foreground"
              >
                To
              </label>
              <input
                id="activity-to"
                type="datetime-local"
                value={toFilter}
                onChange={event => {
                  setToFilter(event.target.value);
                }}
                className="flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm ring-offset-background focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2"
              />
            </div>
            <div>
              <label
                htmlFor="activity-delivery"
                className="mb-1 block text-sm font-medium text-foreground"
              >
                Delivery state
              </label>
              <select
                id="activity-delivery"
                value={deliveryFilter}
                onChange={event => {
                  setDeliveryFilter(event.target.value);
                }}
                className="flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm ring-offset-background focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2"
              >
                <option value="all">All delivery states</option>
                <option value="pending">Pending</option>
                <option value="claimed">Claimed</option>
                <option value="delivered">Delivered</option>
              </select>
            </div>
          </div>

          <p className="text-xs text-gray-600">
            Filters apply to the entries loaded so far. The audit history is
            paginated by the service (cursor); loading more extends this line.
            Risk, runtime and usage are single reads per artifact and do not
            paginate.
          </p>
        </div>

        <div className="mt-4 flex flex-col gap-4">
          {audit.isPending && (
            <div className="flex items-center justify-center p-8" role="status">
              <Spinner />
              <span className="ml-2 text-sm text-gray-600">
                Loading activity…
              </span>
            </div>
          )}

          {audit.error && (
            <SourceFailure
              failure={failureOf(audit.error)}
              operation="Loading the activity timeline"
              permissionSentence="Reading your account audit history requires the Investigate permission on its audit-history resource."
              onRetry={() => {
                void audit.refetch();
              }}
            />
          )}
          {scoped && risk.error && (
            <SourceFailure
              failure={failureOf(risk.error)}
              operation="Loading the risk assessment"
              permissionSentence="Reading the risk assessment of this artifact requires the Investigate permission on it."
              onRetry={() => {
                void risk.refetch();
              }}
            />
          )}
          {scoped && runtime.error && (
            <SourceFailure
              failure={failureOf(runtime.error)}
              operation="Loading the runtime observations"
              permissionSentence="Reading the runtime observations of this artifact requires the Investigate permission on it."
              onRetry={() => {
                void runtime.refetch();
              }}
            />
          )}
          {usageScoped && usage.error && (
            <SourceFailure
              failure={failureOf(usage.error)}
              operation="Loading the artifact usage"
              permissionSentence="Reading the usage of this artifact requires the ReadRepository permission on its repository."
              onRetry={() => {
                void usage.refetch();
              }}
            />
          )}

          {scopedLoading && !audit.isPending && (
            <div className="flex items-center gap-2" role="status">
              <Spinner />
              <span className="text-sm text-gray-600">
                Loading this artifact&apos;s risk, runtime and usage…
              </span>
            </div>
          )}

          {!runtime.error && runtime.data && (
            <div className="text-xs text-gray-600">
              <p>
                Runtime coverage: {runtime.data.coverage}
                {runtime.data.coverage_missing.length > 0 &&
                  ` — ${runtime.data.coverage_missing.join('; ')}`}
              </p>
              {runtime.data.limitations.map(limitation => (
                <p key={limitation}>{limitation}</p>
              ))}
            </div>
          )}
          {!usage.error && usage.data && (
            <div className="text-xs text-gray-600">
              <p>
                Usage coverage: {usage.data.coverage}. {usage.data.completion}
              </p>
              {usage.data.limitations.map(limitation => (
                <p key={limitation}>{limitation}</p>
              ))}
            </div>
          )}

          {!audit.isPending &&
            !audit.error &&
            entries.length === 0 &&
            !scopedLoading && (
              <p className="text-sm text-gray-600" role="status">
                {filtersActive
                  ? 'No entries match these filters among those loaded.'
                  : scoped
                    ? 'Nothing has been recorded for this artifact yet.'
                    : 'No activity has been recorded for this account yet.'}
              </p>
            )}

          <ol className="flex flex-col gap-3" aria-label="Activity timeline">
            {visible.map(entry => (
              <li
                key={entry.id}
                data-testid="activity-entry"
                data-kind={entry.kind}
                className="min-w-0 rounded-md border border-gray-200 bg-white px-4 py-3"
              >
                <div className="flex min-w-0 flex-wrap items-baseline gap-x-3 gap-y-1">
                  <span
                    className="shrink-0 rounded-full bg-gray-100 px-2 py-0.5 text-xs font-semibold text-gray-700"
                    data-testid="activity-entry-kind"
                  >
                    {KIND_LABELS[entry.kind]}
                  </span>
                  <span className="min-w-0 break-all font-medium text-gray-900">
                    {entry.title}
                  </span>
                  <time
                    dateTime={entry.at}
                    className="shrink-0 text-xs text-gray-500"
                  >
                    {formatWhen(entry.at)}
                  </time>
                </div>
                <dl className="mt-2 grid min-w-0 gap-x-6 gap-y-1 text-sm sm:grid-cols-2">
                  {entry.facts.map((f, factIndex) => (
                    <div
                      key={`${f.label}-${factIndex}`}
                      className="flex min-w-0 gap-2"
                    >
                      <dt className="shrink-0 text-gray-500">{f.label}</dt>
                      <dd
                        className="min-w-0 break-all font-medium text-gray-900"
                        title={f.value.length > 80 ? f.value : undefined}
                      >
                        {f.value}
                      </dd>
                    </div>
                  ))}
                </dl>
              </li>
            ))}
          </ol>

          {audit.hasNextPage && !audit.error && (
            <div>
              <Button
                variant="outline"
                size="sm"
                disabled={audit.isFetchingNextPage}
                onClick={() => {
                  void audit.fetchNextPage();
                }}
                leftIcon={<RefreshCw />}
              >
                {audit.isFetchingNextPage
                  ? 'Loading more…'
                  : 'Load more activity'}
              </Button>
            </div>
          )}

          {entries.length > 0 && visible.length === 0 && (
            <p className="text-sm text-gray-600" role="status">
              No entries match these filters among those loaded.
            </p>
          )}

          {!audit.error && lastAuditPage && (
            <div className="text-xs text-gray-600">
              <p>{lastAuditPage.coverage}</p>
              <p>{lastAuditPage.retention}</p>
            </div>
          )}
        </div>
      </section>

      <section aria-labelledby="activity-sources-heading">
        <h2
          id="activity-sources-heading"
          className="text-base font-semibold text-gray-900"
        >
          Audit delivery sources
        </h2>
        <p className="mt-1 text-sm text-gray-600">
          The delivery queue behind the timeline, in counts only: an audit event
          carries no source name, so sources facet the line as declared queue
          state here, and each event above carries its own delivery state for
          filtering.
        </p>

        <div className="mt-4 flex flex-col gap-4">
          {sources.isPending && (
            <p className="text-sm text-gray-600" role="status">
              Loading audit delivery sources…
            </p>
          )}

          {sources.error && (
            <SourceFailure
              failure={failureOf(sources.error)}
              operation="Loading the audit delivery sources"
              permissionSentence="Reading the audit delivery sources requires the AccessAdminApi permission on the administrative surface."
              onRetry={() => {
                void sources.refetch();
              }}
            />
          )}

          {!sources.error &&
            sources.data &&
            sources.data.sources.length === 0 && (
              <p className="text-sm text-gray-600" role="status">
                No audit delivery sources are declared by this deployment.
              </p>
            )}

          {!sources.error &&
            sources.data?.sources.map(source => (
              <div
                key={source.name}
                data-testid="audit-source"
                className="rounded-md border border-gray-200 bg-white px-4 py-3"
              >
                <div className="flex flex-wrap items-baseline gap-x-3">
                  <h3 className="font-medium text-gray-900">{source.name}</h3>
                </div>
                <p className="mt-1 text-xs text-gray-600">{source.scope}</p>
                <dl className="mt-2 grid gap-x-6 gap-y-1 text-sm sm:grid-cols-2">
                  <div className="flex gap-2">
                    <dt className="shrink-0 text-gray-500">Status</dt>
                    <dd className="font-medium text-gray-900">
                      {source.status}
                    </dd>
                  </div>
                  <div className="flex gap-2">
                    <dt className="shrink-0 text-gray-500">Waiting</dt>
                    <dd className="font-medium text-gray-900">
                      {source.waiting}
                    </dd>
                  </div>
                  <div className="flex gap-2">
                    <dt className="shrink-0 text-gray-500">Lag</dt>
                    <dd className="font-medium text-gray-900">
                      {source.lag_secs === null
                        ? 'Nothing waiting: no lag'
                        : `${source.lag_secs}s`}
                    </dd>
                  </div>
                  <div className="flex gap-2">
                    <dt className="shrink-0 text-gray-500">Max attempts</dt>
                    <dd className="font-medium text-gray-900">
                      {source.max_attempts}
                    </dd>
                  </div>
                  <div className="flex gap-2">
                    <dt className="shrink-0 text-gray-500">Heartbeat</dt>
                    <dd className="font-medium text-gray-900">
                      {source.heartbeat_at ?? 'Not stamped yet: unknown'}
                    </dd>
                  </div>
                  <div className="flex gap-2">
                    <dt className="shrink-0 text-gray-500">Checkpoint</dt>
                    <dd className="font-medium text-gray-900">
                      {source.checkpoint ?? 'Not stamped yet: unknown'}
                    </dd>
                  </div>
                </dl>
              </div>
            ))}
        </div>
      </section>
    </div>
  );
};
