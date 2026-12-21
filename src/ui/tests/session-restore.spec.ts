import { test, expect } from '@playwright/test';
import { mockGetSettings, mockTokenRefresh } from './fixtures/mock-api';
import { setupAndLogin } from './fixtures/test-setup';

test.describe('Session restore on page refresh', () => {
  test('dashboard stays visible after reload when session is valid', async ({ page }) => {
    await setupAndLogin(page);

    // Register the token/refresh mock before reload so initializeCore() can restore the session.
    await mockTokenRefresh(page, 200);

    await page.reload();

    await expect(page.getByText('Common Info')).toBeVisible();
  });

  test('redirects to login after reload when session has expired', async ({ page }) => {
    await setupAndLogin(page);

    // Token refresh returns 401 — simulate an expired or missing server-side session.
    await mockTokenRefresh(page, 401);

    await page.reload();

    await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
  });
});

test.describe('Session expiry', () => {
  test('an action rejected with 401 leads to the login page', async ({ page }) => {
    await mockGetSettings(page);
    await page.route('**/api/settings', async (route) => {
      if (route.request().method() === 'POST') {
        await route.fulfill({ status: 401, contentType: 'text/plain', body: 'Invalid credentials' });
      } else {
        await route.fallback();
      }
    });
    await setupAndLogin(page);

    await page.locator('[data-cy="main-nav"]').getByText('Settings').click();
    await page.getByRole('button', { name: 'Save' }).click();

    await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
    await expect(page.getByText('Session expired. Please log in again.')).toHaveCount(1);
  });
});
