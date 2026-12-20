import { Page, expect } from '@playwright/test';
import { mockConfig, mockLoginSuccess, mockRequireSetPassword } from './mock-api';

interface SetupOptions {
  // When false, the factory-reset result modal is not suppressed.
  // Defaults to true so that most tests never accidentally show the modal.
  factoryResetResultAcked?: boolean;
  // When false, App.vue will not suppress the update validation modal watcher.
  // Defaults to true.
  updateValidationAcked?: boolean;
}

/**
 * Mock the /healthcheck endpoint with a basic successful response.
 * Suitable for tests that don't exercise version-mismatch or rollback logic.
 *
 * The acked flags default to true so that the combined watchers in App.vue suppress
 * the factory reset and update validation modals in tests that don't exercise those
 * flows. Without this, Core defaults the fields to false which would override the
 * sessionStorage flags and show a modal when WebSocket replays a result from a prior test.
 */
export async function mockHealthcheck(
  page: Page,
  options: { factoryResetResultAcked?: boolean; updateValidationAcked?: boolean } = {},
): Promise<void> {
  const { factoryResetResultAcked = true, updateValidationAcked = true } = options;
  await page.route('**/healthcheck', async (route) => {
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({
        versionInfo: { current: '1.0.0', required: '1.0.0', mismatch: false },
        updateValidationStatus: { status: 'NoUpdate' },
        networkRollbackOccurred: false,
        factoryResetResultAcked,
        updateValidationAcked,
      }),
    });
  });
}

export async function setupAndLogin(page: Page, options: SetupOptions = {}) {
  const { factoryResetResultAcked = true, updateValidationAcked = true } = options;

  // Set sessionStorage flags before navigation to suppress modals in tests that don't
  // test the factory reset / update validation flow.
  await page.addInitScript((flags) => {
    if (flags.factoryResetResultAcked) sessionStorage.setItem('factoryResetResultAcked', 'true')
    if (flags.updateValidationAcked) sessionStorage.setItem('updateValidationAcked', 'true')
  }, { factoryResetResultAcked, updateValidationAcked })

  await mockConfig(page);
  await mockLoginSuccess(page);
  await mockRequireSetPassword(page);
  await mockHealthcheck(page, { factoryResetResultAcked, updateValidationAcked });
  await page.route('**/version', route => route.fulfill({ status: 200, body: '0.0.0-test' }));

  // Mock initial network config to avoid errors
  await page.route('**/network', async (route) => {
      if (route.request().method() === 'GET') {
          await route.fulfill({
              status: 200,
              body: JSON.stringify({ interfaces: [] })
          });
      } else {
          await route.continue();
      }
  });

  await page.goto('/');

  // Perform login
  await page.getByPlaceholder(/enter your password/i).fill('password');
  await page.getByRole('button', { name: /log in/i }).click();

  // Wait for dashboard
  await expect(page.getByText('Common Info')).toBeVisible();
}

const FILL_PASSWORD_FIELDS_TIMEOUT_MS = 5000;

/**
 * Fill the password fields of a form in order, and fill them again until each field
 * holds its value.
 *
 * Vuetify's `autofocus` moves the focus to the first field after a timer. When the timer
 * fires during the fill of a later field, that text lands in the first field.
 */
export async function fillPasswordFields(page: Page, values: string[]): Promise<void> {
  const fields = page.locator('input[type="password"]');
  await expect(async () => {
    for (const [i, value] of values.entries()) {
      await fields.nth(i).fill(value);
    }
    for (const [i, value] of values.entries()) {
      expect(await fields.nth(i).inputValue()).toBe(value);
    }
  }).toPass({ timeout: FILL_PASSWORD_FIELDS_TIMEOUT_MS });
}
