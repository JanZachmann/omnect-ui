import { test, expect } from '@playwright/test';
import { mockLoginSuccess, mockRequireSetPassword, mockConfig } from './fixtures/mock-api';

test('has title', async ({ page }) => {
  await mockConfig(page);
  await page.goto('/');

  // Expect a title "to contain" a substring.
  await expect(page).toHaveTitle(/omnect/i);
});

test('login flow', async ({ page }) => {
  await mockConfig(page);
  await mockLoginSuccess(page);
  await mockRequireSetPassword(page);
  
  await page.goto('/');
  
  // Wait for the form to appear (it's hidden while checking password set requirement)
  // Using placeholder as Vuetify labels can be tricky with getByLabel
  await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible({ timeout: 10000 });
  
  // Check for the login button
  await expect(page.getByRole('button', { name: /log in/i })).toBeVisible();
});

test('shows an error when the Core cannot be loaded', async ({ page }) => {
  await mockConfig(page);
  await page.route('**/*.wasm', (route) => route.abort());

  await page.goto('/');

  const error = page.getByTestId('core-load-error');
  await expect(error).toBeVisible({ timeout: 10000 });
  await expect(error.getByRole('button', { name: 'Reload' })).toBeVisible();
  await expect(page.getByPlaceholder(/enter your password/i)).not.toBeVisible();
});
