/**
 * Compact account usage summary for the Overview / Dashboard.
 *
 * Reuses `useAccountUsage()` so it shares the same principal-scoped cache
 * as the full operational view and never infers usage from catalog items.
 */

import { Link } from 'react-router-dom';
import { HardDrive } from 'lucide-react';

import { Card, CardContent } from '@/components/ui/Card';
import { Spinner } from '@/components/ui/Spinner';
import { formatSize } from '@/shared/utils/formatters';

import { failureOf } from '../api/errors';
import { useAccountUsage } from '../hooks/useConsole';
import { FailureNotice } from './FailureNotice';

export const AccountUsageSummary = () => {
  const usage = useAccountUsage();

  return (
    <Card data-testid="dashboard-usage-card">
      <CardContent className="flex flex-col gap-4">
        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <HardDrive
              className="h-5 w-5 text-[var(--hodei-link)]"
              aria-hidden="true"
            />
            <h2 className="text-base font-semibold text-[var(--hodei-text)]">
              Account Usage &amp; Quotas
            </h2>
          </div>
          {/* WCAG 2.5.8: a 24px minimum touch target height, without enlarging the type. */}
          <Link
            to="/console/usage"
            data-testid="dashboard-usage-details-link"
            className="inline-flex min-h-6 items-center text-sm font-medium text-[var(--hodei-link)] hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--hodei-focus-ring)] focus-visible:ring-offset-2 focus-visible:ring-offset-[var(--hodei-surface)]"
          >
            View details
          </Link>
        </div>

        {usage.isLoading ? (
          <div className="flex items-center py-2" role="status">
            <Spinner />
            <span className="ml-2 text-sm text-[var(--hodei-text-muted)]">
              Loading account usage…
            </span>
          </div>
        ) : usage.error || !usage.data ? (
          <FailureNotice
            failure={failureOf(usage.error)}
            operation="Loading account usage"
          />
        ) : (
          <>
            <dl className="grid grid-cols-1 gap-4 text-sm sm:grid-cols-3">
              <div>
                <dt className="text-[var(--hodei-text-muted)]">Account</dt>
                <dd
                  className="mt-1 font-medium text-[var(--hodei-text)]"
                  data-testid="dashboard-usage-account-value"
                >
                  {usage.data.account}
                </dd>
              </div>
              <div>
                <dt className="text-[var(--hodei-text-muted)]">
                  {usage.data.accounting?.durable_storage.durable === false
                    ? 'Stored in this process'
                    : 'Stored'}
                </dt>
                <dd
                  className="mt-1 font-medium text-[var(--hodei-text)]"
                  data-testid="dashboard-usage-stored-value"
                >
                  {formatSize(usage.data.stored_bytes)} /{' '}
                  {usage.data.limits.max_stored_bytes_per_account === null
                    ? 'No limit configured'
                    : formatSize(
                        usage.data.limits.max_stored_bytes_per_account
                      )}
                </dd>
              </div>
              <div>
                <dt className="text-[var(--hodei-text-muted)]">
                  Active uploads
                </dt>
                <dd
                  className="mt-1 font-medium text-[var(--hodei-text)]"
                  data-testid="dashboard-usage-active-uploads-value"
                >
                  {usage.data.active_uploads} /{' '}
                  {usage.data.limits.max_concurrent_uploads_per_account ??
                    'No limit configured'}
                </dd>
              </div>
            </dl>
            {usage.data.accounting?.durable_storage.durable === false && (
              <p className="text-xs text-[var(--hodei-text-muted)]">
                Without a durable quota authority, stored bytes are counted only
                by the process that served each upload: another replica can
                answer this page with different numbers, and a restart forgets
                them. The uploaded content itself lives in the content store;
                this counter is not derived from it.
              </p>
            )}
          </>
        )}
      </CardContent>
    </Card>
  );
};
