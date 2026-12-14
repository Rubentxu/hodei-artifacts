import { readFileSync } from 'node:fs';

import { expect, test, type Locator, type Page } from '@playwright/test';

import { theTokenPath } from './fixture/token.mjs';

// Sign-in fields contain credentials, so this lane never records the page.
test.use({ trace: 'off', screenshot: 'off', video: 'off' });

const openClientExample = async (page: Page) => {
  await page.goto('/console/repositories');
  await page
    .getByLabel('Access token')
    .fill(
      readFileSync(
        process.env.HODEI_UX_TOKEN_FILE ?? theTokenPath,
        'utf8'
      ).trim()
    );
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  await page.waitForURL(url => url.pathname === '/console/repositories');
  await page
    .getByRole('tab', { name: 'Capability explorer', exact: true })
    .click();
  const explorer = page.getByRole('region', { name: 'Capability explorer' });
  await explorer.getByLabel('Filter by format').selectOption('raw');
  await explorer.getByLabel('Filter by modality').selectOption('hosted');
  const opener = explorer.getByRole('button', {
    name: 'Show a client connection example for raw hosted',
    exact: true,
  });
  await expect(opener).toHaveCount(1);
  await opener.click();
  const dialog = page.getByRole('dialog', {
    name: 'Connect client: my-repository',
    exact: true,
  });
  await expect(dialog).toBeVisible();
  return { opener, dialog };
};

// Modal owns the direct close button; the caller owns the footer's button.
const headerClose = (dialog: Locator) =>
  dialog
    .locator(':scope > button')
    .and(dialog.getByRole('button', { name: 'Close', exact: true }));
const footerClose = (dialog: Locator) =>
  dialog
    .locator(':scope > div')
    .getByRole('button', { name: 'Close', exact: true });

const expectFocusInside = async (dialog: Locator) => {
  await expect
    .poll(() =>
      dialog.evaluate(element => element.contains(document.activeElement))
    )
    .toBe(true);
};

for (const viewport of [
  { width: 1280, height: 720 },
  { width: 390, height: 844 },
]) {
  test.describe(`client recipe at ${viewport.width} by ${viewport.height}`, () => {
    test.use({ viewport });

    test('keeps every action contained and long commands locally scrollable', async ({
      page,
    }, testInfo) => {
      const { dialog } = await openClientExample(page);
      const copies = dialog.getByRole('button', { name: /^Copy / });
      await expect(copies).toHaveCount(1);
      await expect(footerClose(dialog)).toHaveCount(1);
      const geometry = await dialog.evaluate(element => {
        const rect = (node: Element) => {
          const box = node.getBoundingClientRect();
          return {
            left: box.left,
            right: box.right,
            top: box.top,
            bottom: box.bottom,
          };
        };
        return {
          viewport: { width: window.innerWidth, height: window.innerHeight },
          dialog: rect(element),
          clientWidth: element.clientWidth,
          scrollWidth: element.scrollWidth,
          controls: Array.from(element.querySelectorAll('button')).map(
            button => ({
              name:
                button.getAttribute('aria-label') ?? button.textContent?.trim(),
              ...rect(button),
            })
          ),
          commands: Array.from(element.querySelectorAll('pre')).map(
            command => ({
              ...rect(command),
              clientWidth: command.clientWidth,
              scrollWidth: command.scrollWidth,
              clientHeight: command.clientHeight,
              scrollHeight: command.scrollHeight,
              contentTop:
                command.getBoundingClientRect().top + command.clientTop,
              overflowX: getComputedStyle(command).overflowX,
              lines: Array.from(command.querySelectorAll('code')).flatMap(
                code => {
                  const range = document.createRange();
                  range.selectNodeContents(code);
                  return Array.from(range.getClientRects())
                    .filter(line => line.width > 0 && line.height > 0)
                    .map(line => ({ top: line.top, bottom: line.bottom }));
                }
              ),
            })
          ),
        };
      });
      await testInfo.attach('recipe-geometry', {
        body: JSON.stringify(geometry, null, 2),
        contentType: 'application/json',
      });
      const tolerance = 1;
      for (const control of geometry.controls) {
        expect
          .soft(control.left, control.name)
          .toBeGreaterThanOrEqual(
            Math.max(0, geometry.dialog.left) - tolerance
          );
        expect
          .soft(control.right, control.name)
          .toBeLessThanOrEqual(
            Math.min(geometry.viewport.width, geometry.dialog.right) + tolerance
          );
        expect
          .soft(control.top, control.name)
          .toBeGreaterThanOrEqual(Math.max(0, geometry.dialog.top) - tolerance);
        expect
          .soft(control.bottom, control.name)
          .toBeLessThanOrEqual(
            Math.min(geometry.viewport.height, geometry.dialog.bottom) +
              tolerance
          );
      }
      expect
        .soft(geometry.scrollWidth)
        .toBeLessThanOrEqual(geometry.clientWidth + tolerance);

      const endpoint = await dialog
        .getByText('Endpoint', { exact: true })
        .locator('..')
        .locator('code')
        .textContent();
      expect(endpoint).toMatch(
        /^https?:\/\/[^\s]+\/repository\/my-repository$/
      );
      const command = dialog.locator('pre');
      await expect(command).toHaveCount(1);
      expect(await command.textContent()).toBe(
        `curl -fsSL -X PUT -H "Authorization: Bearer \${HODEI_TOKEN}" --data-binary @<file> "${endpoint}/<path>"\n` +
          `curl -fsSL -H "Authorization: Bearer \${HODEI_TOKEN}" "${endpoint}/<path>" -o <file>`
      );
      for (const box of geometry.commands) {
        expect(box.overflowX).toMatch(/auto|scroll/);
        expect(box.scrollWidth).toBeGreaterThan(box.clientWidth);
        expect(
          box.scrollHeight,
          'commands have no vertical clipping'
        ).toBeLessThanOrEqual(box.clientHeight + tolerance);
        expect(
          box.lines,
          'both command lines have rendered bounds'
        ).toHaveLength(2);
        for (const line of box.lines) {
          expect(line.top).toBeGreaterThanOrEqual(box.contentTop - tolerance);
          expect(line.bottom).toBeLessThanOrEqual(
            box.contentTop + box.clientHeight + tolerance
          );
        }
        expect
          .soft(box.right)
          .toBeLessThanOrEqual(geometry.dialog.right + tolerance);
      }
      await command.hover();
      await page.mouse.wheel(
        await command.evaluate(element => element.scrollWidth),
        0
      );
      await expect
        .poll(() =>
          command.evaluate(
            element =>
              element.scrollWidth - element.clientWidth - element.scrollLeft
          )
        )
        .toBeLessThanOrEqual(tolerance);
      const scrolledContent = await command.evaluate(element => {
        const box = element.getBoundingClientRect();
        const range = document.createRange();
        range.selectNodeContents(element.querySelector('code')!);
        return {
          left: box.left + element.clientLeft,
          right: box.left + element.clientLeft + element.clientWidth,
          lines: Array.from(range.getClientRects())
            .filter(line => line.width > 0 && line.height > 0)
            .map(line => ({ right: line.right })),
        };
      });
      await testInfo.attach('recipe-horizontal-end', {
        body: JSON.stringify(scrolledContent, null, 2),
        contentType: 'application/json',
      });
      expect(scrolledContent.lines).toHaveLength(2);
      for (const line of scrolledContent.lines) {
        expect(line.right).toBeGreaterThan(scrolledContent.left);
        expect(line.right).toBeLessThanOrEqual(
          scrolledContent.right + tolerance
        );
      }
      await page.keyboard.press('Escape');
      await expect(dialog).toHaveCount(0);
    });

    test('preserves native close actions, exact focus return and keyboard containment', async ({
      page,
    }) => {
      const { opener, dialog } = await openClientExample(page);
      const header = headerClose(dialog);
      const footer = footerClose(dialog);
      await expect(header).toHaveCount(1);
      await expect(footer).toHaveCount(1);
      await expectFocusInside(dialog);

      // The header close is last in DOM order; Tab must wrap to the first Copy.
      await header.focus();
      await page.keyboard.press('Tab');
      const copy = dialog.getByRole('button', {
        name: 'Copy Upload and download artifact (hosted)',
        exact: true,
      });
      await expect(copy).toBeFocused();
      await expectFocusInside(dialog);
      await page.keyboard.press('Shift+Tab');
      await expect(header).toBeFocused();
      await expectFocusInside(dialog);

      await footer.click();
      await expect(dialog).toHaveCount(0);
      await expect(opener).toBeFocused();
      await opener.click();
      await expect(dialog).toBeVisible();
      await header.click();
      await expect(dialog).toHaveCount(0);
      await expect(opener).toBeFocused();
      await opener.click();
      await expect(dialog).toBeVisible();
      await page.keyboard.press('Escape');
      await expect(dialog).toHaveCount(0);
      await expect(opener).toBeFocused();
    });
  });
}
