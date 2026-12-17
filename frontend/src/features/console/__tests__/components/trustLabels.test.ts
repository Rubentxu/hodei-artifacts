/**
 * The narration of the trust state.
 *
 * Browse, the asset detail, the promote dialog and the revoke dialog
 * tell the same story about Quarantined, the promotion and the
 * revocation, so they all read their words from here. A variant per
 * screen is how the console ends up saying two different things about
 * the same state.
 */

import { describe, expect, it } from 'vitest';

import {
  PROMOTE_CONSEQUENCE,
  QUARANTINED_EXPLANATION,
  REVOKE_CONSEQUENCE,
  TRUST_EXPLANATIONS,
} from '../../components/trustLabels';

describe('trustLabels', () => {
  it('narrates each trust state once, in one place', () => {
    expect(TRUST_EXPLANATIONS.quarantined).toBe(QUARANTINED_EXPLANATION);
    expect(TRUST_EXPLANATIONS.trusted).toContain('trusted channel');
    expect(TRUST_EXPLANATIONS.trusted).toContain('explicit promotion');
    expect(TRUST_EXPLANATIONS.trusted).not.toBe(TRUST_EXPLANATIONS.quarantined);
  });

  it('tells the promote dialog the same quarantined story', () => {
    expect(PROMOTE_CONSEQUENCE).toContain(TRUST_EXPLANATIONS.quarantined);
    // The server still decides: promoting is not presented as granted.
    expect(PROMOTE_CONSEQUENCE).toContain(
      'The server evaluates your permission and trust policy'
    );
  });

  it('tells the revoke dialog the same quarantined story it returns to', () => {
    expect(REVOKE_CONSEQUENCE).toContain(TRUST_EXPLANATIONS.quarantined);
    expect(REVOKE_CONSEQUENCE).toContain('returns to Quarantined');
    expect(REVOKE_CONSEQUENCE).toContain('will stop being served as trusted');
  });
});
