/**
 * The label and badge of a trust state, and what `Quarantined` means.
 *
 * The browser rows and the asset detail show the same badge about the
 * same state, so they read the label, its variant and the short
 * explanation from here: stored content without a live grant decision
 * is not served on the trusted channel, and only an explicit promotion
 * —a grant decision— changes that. The Trust tab of the detail keeps
 * the full explanation; this is the same fact, said next to the badge
 * so nobody has to open anything to learn it.
 */

import type { TrustState } from '../api/types';

/** The label of a trust state. */
export const TRUST_LABELS: Record<TrustState, string> = {
  quarantined: 'Quarantined',
  trusted: 'Trusted',
};

/** The badge of a trust state. */
export const TRUST_VARIANT: Record<TrustState, 'warning' | 'success'> = {
  quarantined: 'warning',
  trusted: 'success',
};

/** What `Quarantined` means and what comes next, in one line. */
export const QUARANTINED_EXPLANATION =
  'Not served on the trusted channel until an explicit promotion grants it.';
