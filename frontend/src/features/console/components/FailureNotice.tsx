/**
 * What the console says when a request did not go well.
 *
 * The notice names the kind of failure and says what it means, because
 * the four answers the API gives are different and the person reading
 * them has to act differently: a permission that was refused is not a
 * thing that is missing, and what is stored cannot be read is neither.
 *
 * A failure that is the service's to answer for also says, in one
 * sentence, what can still be done, and offers a brief summary to
 * copy for support: the operation, the status when the service
 * answered, and the reference of the request when one is available.
 * The summary is built by `supportSummaryOf` from closed fields
 * only, so copying it never sends a token, a URL or a request body
 * anywhere.
 */

import { useEffect, useRef, useState } from 'react';

import {
  AlertTriangle,
  Copy,
  Lock,
  SearchX,
  ServerCrash,
  ShieldAlert,
  WifiOff,
} from 'lucide-react';

import {
  availabilityOfFailure,
  offersSupportSummary,
  supportSummaryOf,
  type Failure,
  type FailureKind,
} from '../api/errors';

const TITLES: Record<FailureKind, string> = {
  unauthenticated: 'Your credential is not valid',
  permission: 'You are not allowed to do this',
  absence: 'There is nothing here',
  invalid: 'The request was not understood',
  conflict: 'It already exists',
  limit: 'The maximum has been reached',
  stale: 'What you read is no longer what is stored',
  corruption: 'What is stored cannot be read',
  indeterminate: 'The decision could not be taken',
  unavailable: 'The service cannot answer right now',
  refused: 'The trust policy did not allow it',
};

const ICONS: Record<FailureKind, typeof Lock> = {
  unauthenticated: Lock,
  permission: Lock,
  absence: SearchX,
  invalid: AlertTriangle,
  conflict: AlertTriangle,
  limit: AlertTriangle,
  stale: AlertTriangle,
  corruption: ServerCrash,
  indeterminate: ServerCrash,
  unavailable: WifiOff,
  refused: ShieldAlert,
};

// What can still be done after each failure that is the service's to
// answer for, in one sentence. The kinds that are the caller's to fix
// have no hint here: they get no recovery sentence and no summary.
const RECOVERY_HINTS: Partial<Record<FailureKind, string>> = {
  corruption:
    'Retrying will not repair what is stored. Copy the summary below and send it to support.',
  indeterminate:
    'Nothing was decided. You can try again; if it fails the same way, copy the summary below and send it to support.',
  unavailable:
    'You can try again in a moment; if it keeps failing, copy the summary below and send it to support.',
};

// A 405 or 501 classified unknown will answer the same way until the
// deployment changes: retrying it only repeats the refusal, so the
// next step is the summary and the deployment, never a blind retry.
const UNKNOWN_AVAILABILITY_HINT =
  'Retrying will not change this answer. Copy the summary below and check that this deployment offers this function.';

export interface FailureNoticeProps {
  failure: Failure;
  /**
   * Level of the notice heading in the page outline: 2 when the notice
   * is the first heading under the page title, 3 (the default) when a
   * section heading already precedes it.
   */
  headingLevel?: 2 | 3;
  /**
   * Closed label of the operation that failed, written by the calling
   * component (never from the request or the answer). The support
   * summary names it; without it, a generic label for the kind is used.
   */
  operation?: string;
}

export interface CopySupportSummaryProps {
  /** The closed summary to copy, built by `supportSummaryOf`. */
  summary: string;
  /** Which notice colours the copy affordance: danger or warning. */
  tone: 'danger' | 'warning';
}

/**
 * The copy affordance of a support summary, shared by every notice
 * that offers one. A second attempt while one is in flight is
 * ignored, so a held Enter key cannot announce twice; when the
 * clipboard refuses, the summary stays as selectable text, already
 * selected, so it can still be copied by hand.
 */
export const CopySupportSummary = ({
  summary,
  tone,
}: CopySupportSummaryProps) => {
  const [copyOutcome, setCopyOutcome] = useState<
    'copied' | 'failed' | undefined
  >(undefined);
  const copyingRef = useRef(false);
  const summaryFieldRef = useRef<HTMLTextAreaElement | null>(null);

  useEffect(() => {
    if (copyOutcome !== 'failed') return;
    const field = summaryFieldRef.current;
    if (field !== null) {
      field.focus();
      field.select();
    }
  }, [copyOutcome]);

  const copySummary = async () => {
    if (copyingRef.current) return;
    copyingRef.current = true;
    try {
      // No clipboard in this context is a failed copy, not a copied
      // one: answering success here would lose the summary.
      if (!navigator.clipboard?.writeText) {
        throw new Error('clipboard unavailable');
      }
      await navigator.clipboard.writeText(summary);
      setCopyOutcome('copied');
    } catch {
      setCopyOutcome('failed');
    } finally {
      copyingRef.current = false;
    }
  };

  const borderClass =
    tone === 'danger'
      ? 'border-[var(--hodei-danger-border)]'
      : 'border-[var(--hodei-warning-border)]';
  const textClass =
    tone === 'danger'
      ? 'text-[var(--hodei-danger-text)]'
      : 'text-[var(--hodei-warning-text)]';

  return (
    <div className="mt-2">
      <button
        type="button"
        onClick={copySummary}
        className={`inline-flex items-center gap-1.5 rounded border ${borderClass} px-2 py-1 text-xs font-medium ${textClass} focus-visible:outline-2 focus-visible:outline-offset-2`}
      >
        <Copy className="h-3.5 w-3.5" aria-hidden="true" />
        Copy support summary
      </button>
      {copyOutcome !== undefined && (
        <p role="status" className={`mt-1 text-xs ${textClass}`}>
          {copyOutcome === 'copied'
            ? 'Support summary copied.'
            : 'Copying failed: select the summary below and copy it manually.'}
        </p>
      )}
      {copyOutcome === 'failed' && (
        <label className={`mt-2 block text-xs font-medium ${textClass}`}>
          Support summary
          <textarea
            ref={summaryFieldRef}
            readOnly
            value={summary}
            rows={4}
            className={`mt-1 block w-full rounded border ${borderClass} bg-transparent px-2 py-1 font-mono text-xs`}
          />
        </label>
      )}
    </div>
  );
};

// One error, one phrase: trailing punctuation, spacing and case do not
// make a second statement out of the first one.
const normalizedPhrase = (text: string): string =>
  text
    .trim()
    .replace(/\s+/g, ' ')
    .replace(/[.\s]+$/, '')
    .toLowerCase();

export const FailureNotice = ({
  failure,
  headingLevel = 3,
  operation,
}: FailureNoticeProps) => {
  const Icon = ICONS[failure.kind];
  const title = TITLES[failure.kind];
  const body = failure.message.trim();
  const normalizedTitle = normalizedPhrase(title);
  const normalizedBody = normalizedPhrase(body);
  const samePhrase = body !== '' && normalizedBody === normalizedTitle;
  // The body already opens with the title sentence and adds to it (the
  // sign-in guidance): printing both repeats that sentence.
  const bodyRest = normalizedBody.slice(normalizedTitle.length);
  const repeatsTitle =
    !samePhrase &&
    body !== '' &&
    normalizedBody.startsWith(normalizedTitle) &&
    (bodyRest.startsWith('.') || bodyRest.startsWith(' '));
  // A precise validation message replaces the generic summary, which
  // adds nothing next to the reason the server gave.
  const preciseInvalid =
    failure.kind === 'invalid' && body !== '' && !samePhrase;
  const singlePhrase =
    body === '' || samePhrase || repeatsTitle || preciseInvalid;
  const heading = singlePhrase && !samePhrase && body !== '' ? body : title;
  const Heading = headingLevel === 2 ? 'h2' : 'h3';

  const summary = offersSupportSummary(failure)
    ? supportSummaryOf(failure, operation)
    : undefined;
  const unknownAvailability =
    availabilityOfFailure(failure) === 'unknown' &&
    (failure.kind === 'indeterminate' || failure.kind === 'unavailable');
  const recoveryHint =
    summary !== undefined
      ? unknownAvailability
        ? UNKNOWN_AVAILABILITY_HINT
        : RECOVERY_HINTS[failure.kind]
      : undefined;

  return (
    <div
      role="alert"
      className="flex items-start gap-3 rounded-md border border-[var(--hodei-danger-border)] bg-[var(--hodei-danger-surface)] p-4"
    >
      <Icon
        className="mt-0.5 h-5 w-5 shrink-0 text-[var(--hodei-danger)]"
        aria-hidden="true"
      />
      <div>
        <Heading className="text-sm font-semibold text-[var(--hodei-danger-text)]">
          {heading}
        </Heading>
        {!singlePhrase && (
          <p className="mt-1 text-sm text-[var(--hodei-danger-text)]">
            {failure.message}
          </p>
        )}
        {recoveryHint !== undefined && (
          <p className="mt-1 text-sm text-[var(--hodei-danger-text)]">
            {recoveryHint}
          </p>
        )}
        {summary !== undefined && (
          <CopySupportSummary summary={summary} tone="danger" />
        )}
      </div>
    </div>
  );
};
