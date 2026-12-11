import { http, HttpResponse } from 'msw';
import { describe, expect, it } from 'vitest';

import { server } from '@/shared/test/mocks/server';
import decisionSource from '../../../../../crates/hodei-trust-policy/src/decision.rs?raw';
import { simulateDraft } from '../api/studioApi';
import { defaultSnapshots, newDraft } from '../api/studioTypes';

const BASE = '/api/v1/policy-studio';

// The Rust round-trip test asserts these exact serialized TrustDecision bytes.
const approvalPayload = decisionSource.match(
  /let payload = r#"(\{"outcome":"REQUIREAPPROVAL"[^\n]+)"#;/
)?.[1];
if (!approvalPayload)
  throw new Error('The serialized approval golden is missing');
const approvalDecision = JSON.parse(approvalPayload);

// answer_body serializes SimulatedEffect and EffectChange without renaming Outcome.
const responseWith = (outcome: string) => ({
  candidate: { policy: newDraft('approval'), revision: null },
  active_version: '1',
  effects: [
    {
      subject: 'REQUIREAPPROVAL',
      kind: 'POLICY_DECISION',
      decision: {
        ...approvalDecision,
        outcome,
        evidence_ids: ['REQUIREAPPROVAL'],
      },
      gap: null,
      error: null,
    },
    {
      subject: 'gap',
      kind: 'EVIDENCE_GAP',
      decision: { ...approvalDecision, outcome },
      gap: {
        requirement: 'dimension:inventory_completeness',
        dimension: 'inventory_completeness',
        reason: 'MISSING_EVIDENCE',
        evidence_ids: ['REQUIREAPPROVAL'],
      },
      error: null,
    },
    {
      subject: 'broken',
      kind: 'ENGINE_ERROR',
      decision: null,
      gap: null,
      error: 'REQUIREAPPROVAL',
    },
  ],
  changes: [
    { subject: 'next', before: 'ALLOW', after: outcome, loosens: false },
    { subject: 'previous', before: outcome, after: 'DENY', loosens: false },
  ],
  applied: false,
});

describe('simulateDraft HTTP boundary', () => {
  it.each(['REQUIREAPPROVAL', 'REQUIRE_APPROVAL'])(
    'normalizes %s only in typed Outcome fields',
    async outcome => {
      expect(approvalDecision.outcome).toBe('REQUIREAPPROVAL');
      const wire = responseWith(outcome);
      let body: unknown;
      server.use(
        http.post(`${BASE}/simulate`, async ({ request }) => {
          body = await request.json();
          return HttpResponse.json(wire);
        })
      );
      const policy = newDraft('approval');
      const subjects = defaultSnapshots();
      const result = await simulateDraft(policy, subjects);
      const expected = responseWith('REQUIRE_APPROVAL');
      expect(result).toEqual(expected);
      expect(body).toEqual({ policy, subjects });
      expect(wire.effects[0].decision?.outcome).toBe(outcome);
      expect(result.changes.every(change => !change.loosens)).toBe(true);
      expect(result.applied).toBe(false);
    }
  );

  it.each(['ALLOW', 'DENY', 'WARN', 'INDETERMINATE'])(
    'preserves %s and every other response field',
    async outcome => {
      const wire = responseWith(outcome);
      server.use(http.post(`${BASE}/simulate`, () => HttpResponse.json(wire)));
      expect(
        await simulateDraft(newDraft('approval'), defaultSnapshots())
      ).toEqual(wire);
    }
  );

  it('does not turn an unrecognized outcome into an approval or an allow', async () => {
    const wire = responseWith('requireapproval');
    server.use(http.post(`${BASE}/simulate`, () => HttpResponse.json(wire)));
    expect(await simulateDraft(newDraft('approval'), [])).toEqual(wire);
  });

  it.each([400, 403, 409, 413, 501, 503])(
    'preserves an HTTP %s error without interpreting its body as a simulation',
    async status => {
      const error = { error: 'unavailable', message: 'REQUIREAPPROVAL' };
      server.use(
        http.post(`${BASE}/simulate`, () =>
          HttpResponse.json(error, { status })
        )
      );
      await expect(
        simulateDraft(newDraft('approval'), [])
      ).rejects.toMatchObject({
        response: { status, data: error },
      });
    }
  );
});
