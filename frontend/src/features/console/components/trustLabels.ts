/**
 * The label and badge of a trust state, and what each state means.
 *
 * The browser rows, the asset detail, the promote dialog and the
 * revoke dialog show the same badge about the same state, so they read
 * the label, its variant and the short explanation from here: stored
 * content without a live grant decision is not served on the trusted
 * channel, and only an explicit promotion —a grant decision— changes
 * that. The dialogs compose their consequence from these same
 * explanations, so promoting, revoking and being quarantined tell the
 * same story on every screen instead of a variant per screen.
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

/** What each trust state means, said once for every screen. */
export const TRUST_EXPLANATIONS: Record<TrustState, string> = {
  quarantined: QUARANTINED_EXPLANATION,
  trusted: 'Served on the trusted channel by an explicit promotion grant.',
};

/**
 * What promoting says before it asks: the content is quarantined now,
 * and the server —not this dialog— decides whether the promotion
 * grants trusted distribution.
 */
export const PROMOTE_CONSEQUENCE =
  `${QUARANTINED_EXPLANATION} The server evaluates your permission and ` +
  'trust policy before granting trusted distribution for this asset.';

/**
 * What revoking says before it asks: the trusted grant ends and the
 * content returns to the quarantined state every other screen
 * describes, with the repository keeping the bytes.
 */
export const REVOKE_CONSEQUENCE =
  'The content will stop being served as trusted and returns to ' +
  'Quarantined. The repository keeps it, but nobody may read it as ' +
  `trusted anymore. ${QUARANTINED_EXPLANATION}`;
