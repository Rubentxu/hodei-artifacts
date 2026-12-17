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
  theReasonsOf,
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
