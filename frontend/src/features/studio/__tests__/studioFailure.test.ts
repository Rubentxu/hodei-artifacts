/**
 * Correlation of the studio failure: every kind the studio tells apart
 * carries the correlation id the request resolved to (body, then
 * response header, then the id that was sent), without changing the
 * message precedence or the kinds.
 */

import { http, HttpResponse } from 'msw';
import { describe, expect, it } from 'vitest';

import { server } from '@/shared/test/mocks/server';

import { studioFailureOf } from '../api/studioFailure';
import { simulateDraft } from '../api/studioApi';
import { defaultSnapshots, newDraft } from '../api/studioTypes';

describe('studioFailureOf correlation', () => {
  it('carries the body correlation_id on a denied failure and keeps its message', () => {
    const failure = studioFailureOf({
      response: {
        status: 403,
        data: {
          error: 'forbidden',
          message: 'gate closed',
          correlation_id: 'body-403',
        },
        headers: { 'x-request-id': 'header-403' },
      },
      config: { _correlationId: 'sent-403' },
    });

    expect(failure.kind).toBe('denied');
    expect(failure.message).toBe('gate closed');
    expect(failure.correlationId).toBe('body-403');
  });

  it('carries the body correlation_id on a stale head and keeps the found head', () => {
    const failure = studioFailureOf({
      response: {
        status: 409,
        data: {
          error: 'stale_head',
          message: 'the head moved',
          found_head: 7,
          correlation_id: 'body-409',
        },
        headers: { 'x-request-id': 'header-409' },
      },
      config: { _correlationId: 'sent-409' },
    });

    expect(failure.kind).toBe('stale_head');
    expect(failure.foundHead).toBe(7);
    expect(failure.correlationId).toBe('body-409');
  });

  it('carries the correlation on rollback, too large and not implemented', () => {
    const rollback = studioFailureOf({
      response: {
        status: 409,
        data: {
          error: 'rollback_to_head',
          message: 'already decides',
          correlation_id: 'body-rollback',
        },
      },
    });
    const tooLarge = studioFailureOf({
      response: {
        status: 413,
        data: {},
        headers: { 'x-request-id': 'header-413' },
      },
    });
    const notImplemented = studioFailureOf({
      response: {
        status: 501,
        data: { error: 'unavailable', message: 'no store' },
        headers: { 'x-request-id': 'header-501' },
      },
    });

    expect(rollback.kind).toBe('rollback_to_head');
    expect(rollback.correlationId).toBe('body-rollback');
    expect(tooLarge.kind).toBe('too_large');
    expect(tooLarge.correlationId).toBe('header-413');
    expect(notImplemented.kind).toBe('not_implemented');
    expect(notImplemented.correlationId).toBe('header-501');
  });

  it('prefers the response header over the sent id when the body carries none', () => {
    const failure = studioFailureOf({
      response: {
        status: 403,
        data: { error: 'forbidden', message: 'gate closed' },
        headers: { 'x-request-id': 'header-correlation' },
      },
      config: { _correlationId: 'sent-correlation' },
    });

    expect(failure.correlationId).toBe('header-correlation');
  });

  it('falls back to the sent id when body and header carry none', () => {
    const failure = studioFailureOf({
      response: {
        status: 403,
        data: { error: 'forbidden', message: 'gate closed' },
      },
      config: { _correlationId: 'sent-correlation' },
    });

    expect(failure.correlationId).toBe('sent-correlation');
  });

  it('treats a blank body correlation_id as absent', () => {
    const failure = studioFailureOf({
      response: {
        status: 403,
        data: {
          error: 'forbidden',
          message: 'gate closed',
          correlation_id: '   ',
        },
        headers: { 'x-request-id': 'header-correlation' },
      },
      config: { _correlationId: 'sent-correlation' },
    });

    expect(failure.correlationId).toBe('header-correlation');
  });

  it('keeps working for an error that carries no correlation id', () => {
    const denied = studioFailureOf({
      response: {
        status: 403,
        data: { error: 'forbidden', message: 'gate closed' },
      },
    });
    const absence = studioFailureOf({
      response: { status: 404, data: { error: 'absence' } },
    });

    expect(denied.kind).toBe('denied');
    expect(denied.message).toBe('gate closed');
    expect(denied.correlationId).toBeUndefined();
    expect(absence.kind).toBe('absence');
    expect(absence.correlationId).toBeUndefined();
  });

  it('stamps a fresh x-request-id on every studio request, distinct per request', async () => {
    const sentIds: Array<string | null> = [];
    server.use(
      http.post('/api/v1/policy-studio/simulate', ({ request }) => {
        sentIds.push(request.headers.get('x-request-id'));
        return HttpResponse.json({});
      })
    );

    await simulateDraft(newDraft('approval'), defaultSnapshots());
    await simulateDraft(newDraft('approval'), defaultSnapshots());

    expect(sentIds).toHaveLength(2);
    expect(sentIds[0]).toBeTypeOf('string');
    expect(sentIds[0]?.trim()).not.toBe('');
    expect(sentIds[1]).toBeTypeOf('string');
    expect(sentIds[1]).not.toBe(sentIds[0]);
  });
});
