/**
 * The console, end to end, against the real service.
 *
 * What is measured here is that the console reads the catalog of the
 * service, that it says what the service says and that it asks before it
 * changes what the service serves.
 */

import { readFileSync } from 'node:fs';

import { expect, test, type Page } from '@playwright/test';

import { theAssetPath, theDigest, theRepository } from './fixture/seed.mjs';
import { theTokenPath } from './fixture/token.mjs';

/**
 * The token that the fixture signed.
 *
 * The secret is in the fixture and not in the repository, so the token is
 * read from the file the fixture leaves, and not signed here.
 */
const theTokenOfTheFixture = () => readFileSync(theTokenPath, 'utf8').trim();

/**
 * Signs the browser in, the way a person does.
 *
 * The credential is typed into the sign-in form and the application
 * verifies it against the service before it opens the session: the lane
 * exercises the path a person walks, and not a shortcut that only the
 * test knows about.
 */
const signIn = async (page: Page) => {
  await page.getByLabel('Access token').fill(theTokenOfTheFixture());
  await page.getByRole('button', { name: 'Sign in' }).click();
};

/**
 * Opens a page of the console, signing in on the way.
 *
 * The session lives in the memory of the page, so the sign-in happens
 * after the last full load of the document.
 */
const openConsole = async (page: Page, path: string) => {
  await page.goto(path);
  await signIn(page);
  await page.waitForURL(url => url.pathname === path);
};

test.describe('the console of the catalog', () => {
  test('names the repositories of the account', async ({ page }) => {
    await openConsole(page, '/console/repositories');

    await expect(
      page.getByRole('link', { name: theRepository, exact: true })
    ).toBeVisible();
    await expect(page.getByText('Raw', { exact: true })).toBeVisible();
    await expect(page.getByText('Hosted', { exact: true })).toBeVisible();
  });

  test('offers only the modalities that the service serves', async ({
    page,
  }) => {
    await openConsole(page, '/console/repositories');
    await page.getByRole('button', { name: 'New repository' }).click();

    // The options of a select are not visible while it is closed: what
    // is measured is that the format is offered.
    await expect(page.getByRole('option', { name: 'Raw' })).toHaveCount(1);
    await expect(page.getByRole('option', { name: 'OCI' })).toHaveCount(1);
    // The release serves the classic Helm index, so the console offers it.
    await expect(page.getByRole('option', { name: 'Helm' })).toHaveCount(1);

    // Cargo is served in three modalities, OCI in three.
    await page.getByRole('combobox').selectOption('cargo');
    await expect(page.getByRole('radio')).toHaveCount(3);
    await page.getByRole('combobox').selectOption('oci');
    await expect(page.getByRole('radio')).toHaveCount(3);

    // Terraform declares a proxy that this deployment does not serve: the
    // console offers the modality that is served and does not offer the
    // other one.
    await page.getByRole('combobox').selectOption('terraform');
    await expect(page.getByRole('radio')).toHaveCount(1);
  });

  test('finds the asset of the catalog', async ({ page }) => {
    await openConsole(page, '/console/browse');

    await expect(
      page.getByRole('link', { name: theAssetPath, exact: true })
    ).toBeVisible();
    await expect(page.getByText('1 result', { exact: false })).toBeVisible();
  });

  test('says what the asset is', async ({ page }) => {
    await openConsole(page, '/console/browse');
    await page.getByRole('link', { name: theAssetPath, exact: true }).click();

    await expect(
      page.getByText(`sha256:${theDigest.split(':')[1]}`).first()
    ).toBeVisible();
    await expect(page.getByText('Identity')).toBeVisible();
    await expect(page.getByText('Trusted', { exact: true })).toBeVisible();

    // The trust of the distribution lives in its own tab.
    await page.getByRole('tab', { name: 'Trust' }).click();
    await expect(
      page.getByRole('heading', { name: 'Distribution trust' })
    ).toBeVisible();
  });

  test('asks for a reason before it revokes a concession', async ({ page }) => {
    await openConsole(
      page,
      `/console/packages/${theRepository}/${theAssetPath}`
    );

    await page.getByRole('button', { name: 'Revoke' }).click();

    await expect(page.getByText('Revoke the concession')).toBeVisible();
    await expect(page.getByRole('button', { name: 'Revoke' })).toBeDisabled();

    await page.getByLabel('Reason').fill('the signature does not hold');
    await expect(page.getByRole('button', { name: 'Revoke' })).toBeEnabled();
  });

  // This explicit product-adapter lane is provisioned by its source-bound seed binary.
  // The ordinary console lane remains independent and does not certify citation UAT.
  if (process.env.HODEI_CITATION_SEED_BIN) {
    test('opens authorized citation content and explains source and document limits', async ({ page }) => {
      await openConsole(page, `/console/packages/${theRepository}/${theAssetPath}`);
      await page.getByRole('tab', { name: 'Evidence' }).click();
      await page.getByRole('button', { name: 'Investigate', exact: true }).click();
      const answer = page.waitForResponse(response => response.url().endsWith('/api/v1/investigations/citations') && response.request().method() === 'POST');
      await page.getByRole('button', { name: 'Open evidence console-citation-document', exact: true }).first().click();
      expect((await answer).status()).toBe(200);
      const viewer = page.getByRole('region', { name: 'Citation evidence' });
      await expect(viewer.getByText('Console citation: recorded SBOM content from the accepted fixture producer.', { exact: true })).toBeVisible();
      await expect(viewer.getByText('connector: console-fixture-producer', { exact: true })).toBeVisible();
      await expect(viewer.getByText('Content: loaded', { exact: true })).toBeVisible();
      await expect(viewer.getByText('Unknown', { exact: true })).toHaveCount(4);
      await expect(page.getByText('Freshness: Unchecked', { exact: true })).toBeVisible();
      await expect(viewer.getByRole('link')).toHaveCount(0);
      await viewer.getByRole('button', { name: 'Close citation' }).click();
      await expect(viewer).toHaveCount(0);
      await page.getByRole('button', { name: 'Open evidence console-relation-without-document', exact: true }).first().click();
      await expect(page.getByRole('region', { name: 'Citation evidence' }).getByText('No evidence document is available. Relations do not establish document support.', { exact: true })).toBeVisible();
    });
  }

  test('downloads the bytes of the asset', async ({ page }) => {
    await openConsole(
      page,
      `/console/packages/${theRepository}/${theAssetPath}`
    );

    const answer = page.waitForResponse(response =>
      response.url().includes('/repository/')
    );
    await page.getByRole('button', { name: 'Download' }).click();

    const response = await answer;
    expect(response.status()).toBe(200);
    expect(await response.text()).toContain('hodei artifacts console fixture');
  });
});
