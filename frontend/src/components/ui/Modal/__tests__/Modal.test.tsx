import { StrictMode, createRef, useState } from 'react';
import type { ComponentProps } from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';

import {
  Modal,
  ModalClose,
  ModalContent,
  ModalDescription,
  ModalFooter,
  ModalTitle,
  ModalTrigger,
} from '..';

type ContentProps = ComponentProps<typeof ModalContent>;

function ControlledModal({
  name = 'Recipe',
  registeredTrigger = false,
  removeOpener = false,
  contentProps = {},
}: {
  name?: string;
  registeredTrigger?: boolean;
  removeOpener?: boolean;
  contentProps?: ContentProps;
}) {
  const [open, setOpen] = useState(false);
  const [openerVisible, setOpenerVisible] = useState(true);
  return (
    <>
      {openerVisible && (
        <button onClick={() => setOpen(true)}>Open {name}</button>
      )}
      <Modal open={open} onOpenChange={setOpen}>
        {registeredTrigger && <ModalTrigger>Registered {name}</ModalTrigger>}
        <ModalContent {...contentProps}>
          <ModalTitle>{name}</ModalTitle>
          <ModalDescription>Client connection instructions</ModalDescription>
          <input aria-label={`${name} command`} />
          {removeOpener && (
            <button onClick={() => setOpenerVisible(false)}>
              Disconnect opener
            </button>
          )}
          <ModalFooter role="group" aria-label={`${name} actions`}>
            <ModalClose>Close</ModalClose>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </>
  );
}

const openingMethods = ['pointer', 'Enter'] as const;
const closingMethods = ['Escape', 'header Close', 'footer Close'] as const;

async function closeDialog(
  user: ReturnType<typeof userEvent.setup>,
  method: (typeof closingMethods)[number],
  name = 'Recipe'
) {
  const dialog = screen.getByRole('dialog', { name });
  if (method === 'Escape') {
    await user.keyboard('{Escape}');
  } else {
    const footer = within(dialog).getByRole('group', {
      name: `${name} actions`,
    });
    const footerClose = within(footer).getByRole('button', { name: 'Close' });
    const headerClose = within(dialog)
      .getAllByRole('button', { name: 'Close' })
      .find(button => !footer.contains(button));
    expect(headerClose).toBeDefined();
    await user.click(method === 'footer Close' ? footerClose : headerClose!);
  }
  await waitFor(() => expect(dialog).not.toBeInTheDocument());
}

function renderStrict(children: React.ReactNode) {
  return render(<StrictMode>{children}</StrictMode>);
}

describe('Modal focus lifecycle with real Radix primitives', () => {
  for (const opening of openingMethods) {
    for (const closing of closingMethods) {
      it(`returns focus to the external opener after ${opening} and ${closing}`, async () => {
        const user = userEvent.setup();
        renderStrict(<ControlledModal />);
        const opener = screen.getByRole('button', { name: 'Open Recipe' });
        if (opening === 'pointer') {
          await user.click(opener);
        } else {
          await user.tab();
          expect(opener).toHaveFocus();
          await user.keyboard('{Enter}');
        }
        expect(
          await screen.findByRole('dialog', { name: 'Recipe' })
        ).toContainElement(document.activeElement as HTMLElement);
        await closeDialog(user, closing);
        await waitFor(() => expect(opener).toHaveFocus());
        expect(document.activeElement).not.toBe(document.body);
      });
    }
  }

  it('preserves initial focus and loops Tab and Shift+Tab inside the dialog', async () => {
    const user = userEvent.setup();
    renderStrict(<ControlledModal />);
    await user.click(screen.getByRole('button', { name: 'Open Recipe' }));
    const input = await screen.findByRole('textbox', {
      name: 'Recipe command',
    });
    expect(input).toHaveFocus();
    await user.tab();
    const footer = screen.getByRole('group', { name: 'Recipe actions' });
    expect(within(footer).getByRole('button', { name: 'Close' })).toHaveFocus();
    await user.tab();
    const headerClose = document.activeElement;
    expect(headerClose).toHaveAccessibleName('Close');
    expect(footer).not.toContainElement(headerClose as HTMLElement);
    await user.tab();
    expect(input).toHaveFocus();
    await user.tab({ shift: true });
    expect(headerClose).toHaveFocus();
    await user.tab({ shift: true });
    expect(within(footer).getByRole('button', { name: 'Close' })).toHaveFocus();
    await closeDialog(user, 'Escape');
  });

  it.each(['registered', 'external'] as const)(
    'preserves native return to a registered trigger after %s opening',
    async opening => {
      const user = userEvent.setup();
      renderStrict(<ControlledModal registeredTrigger />);
      const trigger = screen.getByRole('button', { name: 'Registered Recipe' });
      await user.click(
        opening === 'registered'
          ? trigger
          : screen.getByRole('button', { name: 'Open Recipe' })
      );
      await closeDialog(user, 'Escape');
      await waitFor(() => expect(trigger).toHaveFocus());
    }
  );

  it('forwards refs, native props and both autofocus callbacks', async () => {
    const user = userEvent.setup();
    const ref = createRef<HTMLDivElement>();
    const onOpenAutoFocus = vi.fn();
    const onCloseAutoFocus = vi.fn();
    renderStrict(
      <ControlledModal
        contentProps={{
          ref,
          onOpenAutoFocus,
          onCloseAutoFocus,
          'aria-label': 'Recipe',
        }}
      />
    );
    const opener = screen.getByRole('button', { name: 'Open Recipe' });
    await user.click(opener);
    expect(ref.current).toBe(screen.getByRole('dialog', { name: 'Recipe' }));
    expect(onOpenAutoFocus).toHaveBeenCalled();
    await closeDialog(user, 'Escape');
    await waitFor(() => expect(onCloseAutoFocus).toHaveBeenCalled());
    await waitFor(() => expect(opener).toHaveFocus());
  });

  it('respects a consumer that cancels close autofocus and chooses another target', async () => {
    const user = userEvent.setup();
    const onCloseAutoFocus = vi.fn((event: Event) => {
      event.preventDefault();
      screen.getByRole('button', { name: 'Consumer target' }).focus();
    });
    renderStrict(
      <>
        <button>Consumer target</button>
        <ControlledModal contentProps={{ onCloseAutoFocus }} />
      </>
    );
    await user.click(screen.getByRole('button', { name: 'Open Recipe' }));
    await closeDialog(user, 'Escape');
    await waitFor(() => expect(onCloseAutoFocus).toHaveBeenCalled());
    expect(
      screen.getByRole('button', { name: 'Consumer target' })
    ).toHaveFocus();
  });

  it('respects a consumer that cancels close autofocus without selecting a target', async () => {
    const user = userEvent.setup();
    const onCloseAutoFocus = vi.fn((event: Event) => event.preventDefault());
    renderStrict(<ControlledModal contentProps={{ onCloseAutoFocus }} />);
    const opener = screen.getByRole('button', { name: 'Open Recipe' });
    await user.click(opener);
    await closeDialog(user, 'Escape');
    await waitFor(() => expect(onCloseAutoFocus).toHaveBeenCalled());
    expect(opener).not.toHaveFocus();
  });

  it('preserves consumer control of initial autofocus', async () => {
    const user = userEvent.setup();
    const onOpenAutoFocus = vi.fn((event: Event) => event.preventDefault());
    renderStrict(<ControlledModal contentProps={{ onOpenAutoFocus }} />);
    const opener = screen.getByRole('button', { name: 'Open Recipe' });
    await user.click(opener);
    expect(onOpenAutoFocus).toHaveBeenCalled();
    expect(opener).toHaveFocus();
    await closeDialog(user, 'Escape');
    await waitFor(() => expect(opener).toHaveFocus());
  });

  it('does not attempt to focus a disconnected opener', async () => {
    const user = userEvent.setup();
    const closed = vi.fn();
    renderStrict(
      <ControlledModal
        removeOpener
        contentProps={{ onCloseAutoFocus: closed }}
      />
    );
    const opener = screen.getByRole('button', { name: 'Open Recipe' });
    await user.click(opener);
    expect(
      await screen.findByRole('textbox', { name: 'Recipe command' })
    ).toHaveFocus();
    await user.click(screen.getByRole('button', { name: 'Disconnect opener' }));
    expect(opener).not.toBeInTheDocument();
    const focus = vi.spyOn(opener, 'focus');
    await closeDialog(user, 'Escape');
    await waitFor(() => expect(closed).toHaveBeenCalled());
    expect(focus).not.toHaveBeenCalled();
    focus.mockRestore();
  });

  it('lays the footer out in DOM order on mobile and in a row on desktop', () => {
    renderStrict(
      <Modal open onOpenChange={() => {}}>
        <ModalContent aria-label="New repository">
          <ModalTitle>New repository</ModalTitle>
          <ModalDescription>Client connection instructions</ModalDescription>
          <ModalFooter role="group" aria-label="Creation actions">
            <p aria-live="polite">Still needed: name.</p>
            <button>Cancel</button>
            <button>Create</button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    );

    const footer = screen.getByRole('group', { name: 'Creation actions' });
    // Mobile visual order follows the DOM: the hint first, then Cancel,
    // with the primary action last -- never reversed above them.
    expect(footer.classList.contains('flex-col-reverse')).toBe(false);
    expect(footer.classList.contains('flex-col')).toBe(true);
    expect(footer.classList.contains('sm:flex-row')).toBe(true);
    const [hint, cancel, create] = Array.from(footer.children);
    expect(
      hint.compareDocumentPosition(cancel) & Node.DOCUMENT_POSITION_FOLLOWING
    ).toBeTruthy();
    expect(
      cancel.compareDocumentPosition(create) & Node.DOCUMENT_POSITION_FOLLOWING
    ).toBeTruthy();
  });

  it('gives the built-in close button a 24px touch target', async () => {
    const user = userEvent.setup();
    renderStrict(<ControlledModal />);
    await user.click(screen.getByRole('button', { name: 'Open Recipe' }));
    const dialog = await screen.findByRole('dialog', { name: 'Recipe' });
    const footer = within(dialog).getByRole('group', {
      name: 'Recipe actions',
    });
    const headerClose = within(dialog)
      .getAllByRole('button', { name: 'Close' })
      .find(button => !footer.contains(button));
    // WCAG 2.5.8 asks for at least 24 CSS px in both dimensions; the
    // 16px icon keeps its size and centre, the box around it grows.
    expect(headerClose?.classList.contains('h-6')).toBe(true);
    expect(headerClose?.classList.contains('w-6')).toBe(true);
    await closeDialog(user, 'Escape');
  });

  it('keeps focus targets separate across instances and repeated openings', async () => {
    const user = userEvent.setup();
    renderStrict(
      <>
        <ControlledModal name="Raw" />
        <ControlledModal name="Maven" />
      </>
    );
    for (const name of ['Raw', 'Maven', 'Raw']) {
      const opener = screen.getByRole('button', { name: `Open ${name}` });
      await user.click(opener);
      await closeDialog(user, 'Escape', name);
      await waitFor(() => expect(opener).toHaveFocus());
    }
  });
});
