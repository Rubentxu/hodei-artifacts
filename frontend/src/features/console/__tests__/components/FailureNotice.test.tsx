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
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { render } from '@/shared/test/test-utils';

import { FailureNotice } from '../../components/FailureNotice';

// user-event installs its own clipboard stub when an instance is
// created, so tests stub the clipboard after `userEvent.setup()`.
const stubClipboard = (writeText: () => Promise<void>): void => {
  Object.defineProperty(navigator, 'clipboard', {
    configurable: true,
    value: { writeText },
  });
};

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

describe('FailureNotice support summary', () => {
  afterEach(() => {
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: undefined,
    });
    vi.restoreAllMocks();
  });

  const expectedSummary = [
    'Hodei console failure',
    'Operation: Loading the repositories',
    'Status: 503',
    'Reference: req-ref-42',
  ].join('\n');

  it('explains the recovery and copies the closed summary by keyboard', async () => {
    const user = userEvent.setup();
    const writeText = vi.fn(async () => undefined);
    stubClipboard(writeText);
    render(
      <FailureNotice
        operation="Loading the repositories"
        failure={{
          kind: 'unavailable',
          message: 'The service cannot answer right now.',
          status: 503,
          correlationId: 'req-ref-42',
        }}
      />
    );

    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent(
      'You can try again in a moment; if it keeps failing, copy the summary below and send it to support.'
    );
    expect(screen.queryByText('Support summary copied.')).toBeNull();

    const button = screen.getByRole('button', {
      name: /Copy support summary/,
    });
    button.focus();
    await user.keyboard('{Enter}');

    expect(writeText).toHaveBeenCalledTimes(1);
    expect(writeText).toHaveBeenCalledWith(expectedSummary);
    expect(screen.getAllByText('Support summary copied.')).toHaveLength(1);
  });

  it('announces a failed copy once and leaves the summary selected to copy by hand', async () => {
    const user = userEvent.setup();
    const writeText = vi.fn(async () => {
      throw new Error('clipboard denied');
    });
    stubClipboard(writeText);
    render(
      <FailureNotice
        operation="Loading the repositories"
        failure={{
          kind: 'unavailable',
          message: 'The service cannot answer right now.',
          status: 503,
          correlationId: 'req-ref-42',
        }}
      />
    );

    await user.click(
      screen.getByRole('button', { name: /Copy support summary/ })
    );

    expect(
      screen.getAllByText(
        'Copying failed: select the summary below and copy it manually.'
      )
    ).toHaveLength(1);
    const field = screen.getByLabelText(
      'Support summary'
    ) as HTMLTextAreaElement;
    expect(field.value).toBe(expectedSummary);
    expect(field.selectionStart).toBe(0);
    expect(field.selectionEnd).toBe(expectedSummary.length);
    expect(document.activeElement).toBe(field);
  });

  it('says that no response arrived without quoting a client-only id', async () => {
    const user = userEvent.setup();
    const writeText = vi.fn(async () => undefined);
    stubClipboard(writeText);
    render(
      <FailureNotice
        failure={{
          kind: 'unavailable',
          message: 'The service cannot answer right now.',
          correlationId: 'client-only-7',
        }}
      />
    );

    await user.click(
      screen.getByRole('button', { name: /Copy support summary/ })
    );

    expect(writeText).toHaveBeenCalledWith(
      [
        'Hodei console failure',
        'Operation: Contacting the service',
        'Response: none received',
        'Reference: none available',
      ].join('\n')
    );
  });

  it('offers no support summary for a validation failure and keeps its message', () => {
    render(
      <FailureNotice
        failure={{
          kind: 'invalid',
          message: 'the digest abc is not a digest',
          status: 400,
          correlationId: 'req-ref-42',
        }}
      />
    );

    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent('the digest abc is not a digest');
    expect(alert.textContent).not.toContain('Reference:');
    expect(screen.queryByRole('button')).toBeNull();
  });

  it('offers no support summary for an expected refusal', () => {
    render(
      <FailureNotice
        failure={{
          kind: 'permission',
          message: 'You are not allowed to do this.',
          status: 403,
          correlationId: 'req-ref-42',
        }}
      />
    );

    expect(screen.getByRole('alert')).toHaveTextContent(
      'You are not allowed to do this'
    );
    expect(screen.queryByRole('button')).toBeNull();
  });

  it('does not promise a retry for a 405 answered as indeterminate', async () => {
    const user = userEvent.setup();
    const writeText = vi.fn(async () => undefined);
    stubClipboard(writeText);
    render(
      <FailureNotice
        operation="Investigating the artifact"
        failure={{
          kind: 'indeterminate',
          message: 'The decision could not be taken.',
          status: 405,
          correlationId: 'req-405-1',
        }}
      />
    );

    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent(
      'Retrying will not change this answer. Copy the summary below and check that this deployment offers this function.'
    );
    expect(alert.textContent).not.toContain('You can try again');
    await user.click(
      screen.getByRole('button', { name: /Copy support summary/ })
    );
    expect(writeText).toHaveBeenCalledWith(
      [
        'Hodei console failure',
        'Operation: Investigating the artifact',
        'Status: 405',
        'Reference: req-405-1',
      ].join('\n')
    );
  });

  it('does not promise a retry for a 501 answered as unavailable', () => {
    render(
      <FailureNotice
        operation="Loading the trusted publishers"
        failure={{
          kind: 'unavailable',
          message: 'The service cannot answer right now.',
          status: 501,
          correlationId: 'req-501-1',
        }}
      />
    );

    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent(
      'check that this deployment offers this function'
    );
    expect(alert.textContent).not.toContain('You can try again');
    expect(
      screen.getByRole('button', { name: /Copy support summary/ })
    ).toBeInTheDocument();
  });
});
