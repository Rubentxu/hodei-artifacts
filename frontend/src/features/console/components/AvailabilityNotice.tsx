/**
 * What a panel says when the service behind it is not simply there.
 *
 * Four states, one shape: the service is declared disabled, the
 * caller is denied, availability could not be confirmed, or the
 * service could not answer right now. Each one says the motive and
 * the next step, because acting on the wrong motive sends somebody
 * to fix a thing that is not broken. Only the transient state offers
 * a retry: retrying a declared absence, a denial or an unconfirmed
 * 405/501 only repeats the same answer.
 *
 * When the notice is born of a failure that offers a support
 * summary, it also offers the same copyable summary as
 * `FailureNotice`, built by `supportSummaryOf` from closed fields.
 * A notice with no failure behind it — a service the capabilities
 * contract declares disabled — invents no summary: there is no
 * failed request to reference.
 */

import type { ReactNode } from 'react';
import {
  AlertTriangle,
  Lock,
  RefreshCw,
  ShieldAlert,
  WifiOff,
} from 'lucide-react';

import { Button } from '@/components/ui/Button';

import {
  offersSupportSummary,
  supportSummaryOf,
  type Failure,
} from '../api/errors';
import { CopySupportSummary } from './FailureNotice';

/** The availability a panel notice can explain. */
export type AvailabilityNoticeState =
  | 'disabled'
  | 'denied'
  | 'unknown'
  | 'transient';

const ICONS: Record<AvailabilityNoticeState, typeof Lock> = {
  disabled: ShieldAlert,
  denied: Lock,
  unknown: AlertTriangle,
  transient: WifiOff,
};

export interface AvailabilityNoticeProps {
  /** Which availability fact the notice explains. */
  state: AvailabilityNoticeState;
  /** The heading, specific to the operation behind the panel. */
  title: string;
  /** Why this state holds, in the panel's own words. */
  motive: ReactNode;
  /** What to do next, in the panel's own words. */
  nextStep: ReactNode;
  /** Retries the operation. Only the transient state passes one. */
  onRetry?: () => void;
  /** Label of the retry action. */
  retryLabel?: string;
  /** Whether a retry is already running. */
  retryPending?: boolean;
  /** Test hook for the panel that renders the notice. */
  testId?: string;
  /**
   * The failure behind the notice, when there is one. When it
   * offers a support summary, the notice offers the same copy.
   */
  failure?: Failure;
  /**
   * Closed label of the operation that failed, written by the
   * calling component (never from the request or the answer).
   */
  operation?: string;
}

export const AvailabilityNotice = ({
  state,
  title,
  motive,
  nextStep,
  onRetry,
  retryLabel = 'Try again',
  retryPending = false,
  testId,
  failure,
  operation,
}: AvailabilityNoticeProps) => {
  const Icon = ICONS[state];
  const summary =
    failure !== undefined && offersSupportSummary(failure)
      ? supportSummaryOf(failure, operation)
      : undefined;
  return (
    <div
      role={state === 'transient' || state === 'denied' ? 'alert' : 'status'}
      data-testid={testId}
      data-availability={state}
      className="flex items-start gap-3 rounded-md border border-[var(--hodei-warning-border)] bg-[var(--hodei-warning-surface)] p-4"
    >
      <Icon
        className="mt-0.5 h-5 w-5 shrink-0 text-[var(--hodei-warning-text)]"
        aria-hidden="true"
      />
      <div className="flex flex-col gap-1">
        <p className="text-sm font-semibold text-[var(--hodei-warning-text)]">
          {title}
        </p>
        <p className="text-sm text-[var(--hodei-warning-text)]">{motive}</p>
        <p className="text-sm text-[var(--hodei-warning-text)]">
          <span className="font-medium">Next step: </span>
          {nextStep}
        </p>
        {summary !== undefined && (
          <CopySupportSummary summary={summary} tone="warning" />
        )}
        {onRetry && (
          <div className="mt-1">
            <Button
              type="button"
              variant="outline"
              size="sm"
              leftIcon={<RefreshCw />}
              isLoading={retryPending}
              disabled={retryPending}
              onClick={onRetry}
            >
              {retryLabel}
            </Button>
          </div>
        )}
      </div>
    </div>
  );
};
