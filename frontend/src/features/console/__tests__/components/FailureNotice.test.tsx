/**
 * One error, one phrase.
 *
 * The notice used to print its title and its body with the same text
 * whenever the message of the kind repeated the title, and a validation
 * failure could only repeat the generic summary. What is measured here
 * is that each failure reads as a single useful statement: the generic
 * kinds once, a precise validation message on its own, and a custom
 * message with its title when the title still says something the
 * message does not.
 */

import { screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';

import { render } from '@/shared/test/test-utils';

import { FailureNotice } from '../../components/FailureNotice';

const occurrencesOf = (text: string | null, phrase: string): number =>
  text?.match(new RegExp(phrase.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'), 'g'))
    ?.length ?? 0;

describe('FailureNotice', () => {
  it('says a permission refusal once, not as title and body alike', () => {
    render(
      <FailureNotice
        failure={{
          kind: 'permission',
          message: 'You are not allowed to do this.',
        }}
      />
    );

    const alert = screen.getByRole('alert');
    expect(
      occurrencesOf(alert.textContent, 'You are not allowed to do this')
    ).toBe(1);
  });

  it('says that there is nothing here once', () => {
    render(
      <FailureNotice
        failure={{ kind: 'absence', message: 'There is nothing here.' }}
      />
    );

    const alert = screen.getByRole('alert');
    expect(occurrencesOf(alert.textContent, 'There is nothing here')).toBe(1);
  });

  it('keeps the sign-in guidance without repeating its first sentence', () => {
    render(
      <FailureNotice
        failure={{
          kind: 'unauthenticated',
          message: 'Your credential is not valid. Sign in again.',
        }}
      />
    );

    const alert = screen.getByRole('alert');
    expect(
      occurrencesOf(alert.textContent, 'Your credential is not valid')
    ).toBe(1);
    expect(occurrencesOf(alert.textContent, 'Sign in again.')).toBe(1);
  });

  it('shows the precise validation message alone, without the generic summary', () => {
    render(
      <FailureNotice
        failure={{ kind: 'invalid', message: 'the digest abc is not a digest' }}
      />
    );

    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent('the digest abc is not a digest');
    expect(alert.textContent).not.toContain('The request was not understood');
  });

  it('says the generic validation summary once when there is no precise message', () => {
    render(
      <FailureNotice
        failure={{
          kind: 'invalid',
          message: 'The request was not understood.',
        }}
      />
    );

    const alert = screen.getByRole('alert');
    expect(
      occurrencesOf(alert.textContent, 'The request was not understood')
    ).toBe(1);
  });

  it('keeps title and body when the message is a different, precise text', () => {
    render(
      <FailureNotice
        failure={{ kind: 'conflict', message: 'the head moved' }}
      />
    );

    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent('It already exists');
    expect(alert).toHaveTextContent('the head moved');
  });
});
