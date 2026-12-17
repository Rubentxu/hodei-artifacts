/**
 * The translation of what the API answered into what the console says.
 *
 * The four answers that look alike from the outside — a permission that
 * was refused, a thing that is not there, what that cannot be read and
 * what could not be decided — have to arrive at the console as four
 * different things. A console that answers "nothing here" to all of them
 * is lying about three of them.
 */

import { describe, expect, it } from 'vitest';

import {
  availabilityOfFailure,
  failureOf,
  isTransientFailure,
  offersSupportSummary,
  supportSummaryOf,
  theReasonsOf,
  type Failure,
} from '../../api/errors';

/** The error of a request that failed with a status and a body. */
const failed = (status: number, data: unknown): unknown => ({
  response: { status, data },
});

describe('failureOf', () => {
  it('tells a corrupt row apart from a decision that could not be taken', () => {
    const corrupt = failureOf(failed(500, { error: 'corruption' }));
    const indeterminate = failureOf(failed(500, { error: 'indeterminate' }));

    expect(corrupt.kind).toBe('corruption');
    expect(indeterminate.kind).toBe('indeterminate');
    expect(corrupt.message).not.toBe(indeterminate.message);
  });

  it('names the kind that the body declares', () => {
    expect(failureOf(failed(403, { error: 'permission' })).kind).toBe(
      'permission'
    );
    expect(failureOf(failed(404, { error: 'absence' })).kind).toBe('absence');
    expect(failureOf(failed(409, { error: 'conflict' })).kind).toBe('conflict');
    expect(failureOf(failed(401, { error: 'unauthenticated' })).kind).toBe(
      'unauthenticated'
    );
  });

  it('falls back to the status when the body does not name a kind', () => {
    expect(failureOf(failed(401, {})).kind).toBe('unauthenticated');
    expect(failureOf(failed(403, {})).kind).toBe('permission');
    expect(failureOf(failed(404, {})).kind).toBe('absence');
    expect(failureOf(failed(400, {})).kind).toBe('invalid');
    expect(failureOf(failed(503, {})).kind).toBe('unavailable');
  });

  it('distinguishes 401 from 403 without leaking resource existence or credentials', () => {
    const unauthenticated = failureOf(
      failed(401, {
        message: 'Bearer secret-token-123 rejected for repository private-repo',
      })
    );
    const forbidden = failureOf(
      failed(403, {
        message: 'Principal alice cannot read repository private-repo',
      })
    );

    expect(unauthenticated.kind).toBe('unauthenticated');
    expect(unauthenticated.status).toBe(401);
    expect(forbidden.kind).toBe('permission');
    expect(forbidden.status).toBe(403);
    expect(unauthenticated.message).not.toBe(forbidden.message);

    for (const failure of [unauthenticated, forbidden]) {
      expect(failure.message).not.toMatch(
        /secret-token-123|bearer|private-repo|alice|repository|principal/i
      );
    }
  });

  it('says that it could not be decided when the status is a server error', () => {
    expect(failureOf(failed(500, {})).kind).toBe('indeterminate');
    expect(failureOf(failed(502, {})).kind).toBe('indeterminate');
  });

  it('falls back to the status when the body names a kind nobody knows', () => {
    expect(failureOf(failed(403, { error: 'teapot' })).kind).toBe('permission');
  });

  it('says that the service is not there when there was no answer', () => {
    expect(failureOf(new Error('the network is down')).kind).toBe(
      'unavailable'
    );
    expect(failureOf(undefined).kind).toBe('unavailable');
  });

  it('keeps the status of the answer', () => {
    expect(failureOf(failed(404, { error: 'absence' })).status).toBe(404);
  });

  it('does not name a resource that belongs to somebody else', () => {
    const absence = failureOf(failed(404, { error: 'absence' }));
    const permission = failureOf(failed(403, { error: 'permission' }));

    expect(absence.message).not.toMatch(/repository|account|principal/i);
    expect(permission.message).not.toMatch(/repository|account|principal/i);
  });

  it('tells a refusal of the trust policy apart from a request that was not understood', () => {
    const refused = failureOf(failed(422, { promoted: false, reasons: [] }));

    expect(refused.kind).toBe('refused');
    expect(refused.message).not.toBe(failureOf(failed(400, {})).message);
  });

  it('says that the service is not there when the deployment does not serve it', () => {
    expect(failureOf(failed(501, {})).kind).toBe('unavailable');
  });

  it('keeps the precise message of a validation failure', () => {
    const failure = failureOf(
      failed(400, {
        error: 'invalid',
        message: 'the digest abc is not a digest',
      })
    );

    expect(failure.kind).toBe('invalid');
    expect(failure.message).toBe('the digest abc is not a digest');
    expect(failure.status).toBe(400);
  });

  it('falls back to the generic validation message when the server sent none', () => {
    expect(failureOf(failed(400, { error: 'invalid' })).message).toBe(
      'The request was not understood.'
    );
    expect(
      failureOf(failed(400, { error: 'invalid', message: '   ' })).message
    ).toBe('The request was not understood.');
  });

  it('tells a stale conditional write apart from an undecided one', () => {
    const stale = failureOf(failed(412, 'the configuration moved'));
    expect(stale.kind).toBe('stale');
    expect(stale.status).toBe(412);
    expect(stale.message).toMatch(/Nothing was written/);
  });

  it('keeps the precise message of a plain-text validation failure', () => {
    const failure = failureOf(
      failed(400, 'freeze is only supported on hosted raw and npm repositories')
    );
    expect(failure.kind).toBe('invalid');
    expect(failure.message).toBe(
      'freeze is only supported on hosted raw and npm repositories'
    );
  });

  it('does not pass the server message of other kinds through', () => {
    const failure = failureOf(
      failed(403, {
        error: 'permission',
        message: 'Principal alice cannot read repository private-repo',
      })
    );

    expect(failure.kind).toBe('permission');
    expect(failure.message).toBe('You are not allowed to do this.');
    expect(failure.message).not.toMatch(/alice|private-repo/i);
  });
});

describe('availabilityOfFailure', () => {
  it('keeps an isolated 405 or 501 unknown instead of concluding disabled', () => {
    expect(availabilityOfFailure(failureOf(failed(405, {})))).toBe('unknown');
    expect(availabilityOfFailure(failureOf(failed(501, {})))).toBe('unknown');
    // The status decides even when the body names a kind: 501 would
    // otherwise read as the transient `unavailable`.
    expect(
      availabilityOfFailure(failureOf(failed(501, { error: 'unavailable' })))
    ).toBe('unknown');
  });

  it('tells denied apart from absence', () => {
    expect(availabilityOfFailure(failureOf(failed(401, {})))).toBe('denied');
    expect(availabilityOfFailure(failureOf(failed(403, {})))).toBe('denied');
    expect(availabilityOfFailure(failureOf(failed(404, {})))).toBe('absence');
  });

  it('calls only the failures that cannot answer right now transient', () => {
    expect(availabilityOfFailure(failureOf(failed(503, {})))).toBe('transient');
    expect(availabilityOfFailure(failureOf(failed(504, {})))).toBe('transient');
    expect(availabilityOfFailure(failureOf(failed(500, {})))).toBe('transient');
    expect(availabilityOfFailure(failureOf(new Error('network down')))).toBe(
      'transient'
    );
    expect(availabilityOfFailure(failureOf(failed(400, {})))).toBe('other');
    expect(availabilityOfFailure(failureOf(failed(409, {})))).toBe('other');
  });

  it('retries automatically only a transient failure', () => {
    expect(isTransientFailure(failed(503, {}))).toBe(true);
    expect(isTransientFailure(new Error('network down'))).toBe(true);
    expect(isTransientFailure(failed(405, {}))).toBe(false);
    expect(isTransientFailure(failed(501, {}))).toBe(false);
    expect(isTransientFailure(failed(403, {}))).toBe(false);
    expect(isTransientFailure(failed(404, {}))).toBe(false);
  });
});

describe('theReasonsOf', () => {
  it('gives the reasons of a refusal', () => {
    const reasons = theReasonsOf(
      failed(422, { promoted: false, reasons: ['the signature does not hold'] })
    );

    expect(reasons).toEqual(['the signature does not hold']);
  });

  it('has no reasons when the answer is not a refusal', () => {
    expect(theReasonsOf(failed(404, { error: 'absence' }))).toEqual([]);
    expect(theReasonsOf(new Error('the network is down'))).toEqual([]);
  });

  it('ignores the reasons that are not text', () => {
    expect(theReasonsOf(failed(422, { reasons: ['a reason', 7] }))).toEqual([
      'a reason',
    ]);
  });
});

describe('supportSummaryOf', () => {
  it('offers a summary only for failures that are the service to answer for', () => {
    const offered: Failure[] = [
      { kind: 'corruption', message: 'x' },
      { kind: 'indeterminate', message: 'x' },
      { kind: 'unavailable', message: 'x' },
    ];
    const notOffered: Failure[] = [
      { kind: 'unauthenticated', message: 'x' },
      { kind: 'permission', message: 'x' },
      { kind: 'absence', message: 'x' },
      { kind: 'invalid', message: 'x' },
      { kind: 'conflict', message: 'x' },
      { kind: 'limit', message: 'x' },
      { kind: 'stale', message: 'x' },
      { kind: 'refused', message: 'x' },
    ];

    for (const failure of offered) {
      expect(offersSupportSummary(failure)).toBe(true);
      expect(supportSummaryOf(failure)).toBeDefined();
    }
    for (const failure of notOffered) {
      expect(offersSupportSummary(failure)).toBe(false);
      expect(supportSummaryOf(failure)).toBeUndefined();
    }
  });

  it('carries the status and the reference the client sent for this request', () => {
    const failure = failureOf({
      response: { status: 501, data: {} },
      config: { _correlationId: 'sent-ref-1' },
    });

    expect(failure.kind).toBe('unavailable');
    expect(failure.correlationId).toBe('sent-ref-1');
    expect(supportSummaryOf(failure)).toBe(
      [
        'Hodei console failure',
        'Operation: Contacting the service',
        'Status: 501',
        'Reference: sent-ref-1',
      ].join('\n')
    );
  });

  it('names the operation the caller declares', () => {
    const failure = failureOf(failed(503, {}));

    expect(supportSummaryOf(failure, 'Loading the repositories')).toContain(
      'Operation: Loading the repositories'
    );
  });

  it('says that no response arrived and invents no reference', () => {
    const failure = failureOf({ correlationId: 'client-only-1' });

    const summary = supportSummaryOf(failure);

    expect(summary).toContain('Response: none received');
    expect(summary).toContain('Reference: none available');
    // An id only this client saw is not quoted as a server reference.
    expect(summary).not.toContain('client-only-1');
  });

  it('says that no reference is available when the answer carried none', () => {
    const summary = supportSummaryOf(failureOf(failed(503, {})));

    expect(summary).toContain('Status: 503');
    expect(summary).toContain('Reference: none available');
  });

  it('does not quote an id the server would replace', () => {
    for (const hostile of ['has space', 'two\nlines', 'a'.repeat(129)]) {
      const summary = supportSummaryOf({
        kind: 'indeterminate',
        message: 'x',
        status: 500,
        correlationId: hostile,
      });

      expect(summary).toContain('Reference: none available');
      expect(summary).not.toContain(hostile);
    }
  });

  it('never quotes the message of the answer', () => {
    const summary = supportSummaryOf({
      kind: 'corruption',
      message: 'Bearer SECRET-TOKEN at https://internal.example/x?token=abc123',
      status: 500,
      correlationId: 'ref-9',
    });

    expect(summary).toContain('Reference: ref-9');
    expect(summary).not.toMatch(
      /SECRET-TOKEN|internal\.example|token=abc123|Bearer/
    );
  });

  it('gives a validation failure no server diagnostic, status or reference', () => {
    const failure: Failure = {
      kind: 'invalid',
      message: 'the digest abc is not a digest',
      status: 400,
      correlationId: 'ref-1',
    };

    expect(offersSupportSummary(failure)).toBe(false);
    expect(supportSummaryOf(failure)).toBeUndefined();
  });

  it('omits a status an answer cannot carry', () => {
    const summary = supportSummaryOf({
      kind: 'unavailable',
      message: 'x',
      status: 999,
      correlationId: 'ref-1',
    });

    expect(summary).toContain('Response: none received');
    expect(summary).not.toContain('999');
    expect(summary).not.toContain('ref-1');
  });
});
