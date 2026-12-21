import { type Page, test, expect } from '@playwright/test';
import { fillPasswordFields, mockHealthcheck, setupAndLogin } from './fixtures/test-setup';
import { mockPortalAuth, mockSetPasswordSuccess } from './fixtures/mock-api';
import { publishToWebsocket, resetWebsocket } from './fixtures/websocket';

// Time for the Core to apply a response and for a modal to open
const MODAL_SETTLE_MS = 1000;

test.describe('Device Factory Reset', () => {
  test.beforeEach(async ({ page }) => {
    await setupAndLogin(page);
  });

  test('user can initiate factory reset from the device actions menu', async ({ page }) => {
    // Mock the factory-reset endpoint
    let resetCalled = false;
    await page.route('**/factory-reset', async (route) => {
      resetCalled = true;
      const request = route.request();
      const postData = await request.postDataJSON();
      // Verify payload
      expect(postData.mode).toBe(1);
      expect(postData.preserve).toEqual([]);
      await route.fulfill({ status: 200, body: '' });
    });

    // Locate and click the Factory Reset button (it's in DeviceActions)
    const resetBtn = page.getByRole('button', { name: 'Factory Reset' }).first(); 
    await resetBtn.click();

    // Verify dialog appears
    await expect(page.getByText('Factory reset', { exact: true })).toBeVisible();
    
    // Click Reset in the dialog
    const dialog = page.getByRole('dialog');
    const confirmBtn = dialog.getByRole('button', { name: 'Reset' });
    await confirmBtn.click();

    // Verify API call
    await page.waitForTimeout(100);
    expect(resetCalled).toBe(true);

    // Verify UI feedback
    await expect(page.getByText('The device is resetting')).toBeVisible({ timeout: 10000 });
    await expect(page.getByText('Factory reset', { exact: true })).not.toBeVisible();
  });

  test('user can cancel the factory reset dialog', async ({ page }) => {
    // Open dialog
    const resetBtn = page.getByRole('button', { name: 'Factory Reset' }).first(); 
    await resetBtn.click();

    // Verify dialog appears
    await expect(page.getByText('Factory reset', { exact: true })).toBeVisible();

    // Click Cancel
    const cancelBtn = page.getByRole('button', { name: 'Cancel' });
    await cancelBtn.click();

    // Verify dialog disappears
    await expect(page.getByText('Factory reset', { exact: true })).not.toBeVisible();
    
    await expect(page.getByText('The device is resetting')).not.toBeVisible();
  });

  test('displays timeout message when device does not come back online', async ({ page }) => {
    // Mock the factory-reset endpoint
    await page.route('**/factory-reset', async (route) => {
      await route.fulfill({ status: 200, body: '' });
    });

    // Mock healthcheck to ALWAYS fail (simulating offline device)
    await page.route('**/healthcheck', async (route) => {
      await route.abort('failed');
    });

    // Initiate factory reset
    const resetBtn = page.getByRole('button', { name: 'Factory Reset' }).first(); 
    await resetBtn.click();
    
    const confirmBtn = page.getByRole('dialog').getByRole('button', { name: 'Reset' });
    await confirmBtn.click();

    // Verify initial state
    await expect(page.getByText('The device is resetting')).toBeVisible();

    // Wait for Core-driven timeout (capped to 500ms by VITE_RECONNECTION_POLL_INTERVAL_MS TIMER_CAP_MS)
    await expect(page.getByText('Device did not come back online. You may need to re-accept the security certificate.')).toBeVisible({ timeout: 4000 });
  });
});

test.describe('Device Factory Reset - Reconnection', () => {
  test('device returns online after factory reset, prompts set-password, and shows success modal', async ({ page }) => {
    // factoryResetResultAcked: false prevents sessionStorage suppression, so the factory reset
    // modal can fire when the WebSocket message arrives after reconnection.
    // mockPortalAuth must be called before setupAndLogin so its addInitScript populates
    // localStorage on page.goto('/'), satisfying the requiresPortalAuth guard on /set-password.
    await mockPortalAuth(page);
    await setupAndLogin(page, { factoryResetResultAcked: false });

    await page.route('**/factory-reset', async (route) => {
      await route.fulfill({ status: 200, body: '' });
    });

    // After factory reset the password is cleared → require-set-password returns true.
    await page.route('**/require-set-password', async (route) => {
      await route.fulfill({ status: 200, contentType: 'application/json', body: 'true' });
    });

    // Stateful healthcheck: first call fails (device offline), subsequent succeed (back online).
    let healthcheckCount = 0;
    await page.route('**/healthcheck', async (route) => {
      if (route.request().method() !== 'GET') { await route.continue(); return; }
      healthcheckCount++;
      if (healthcheckCount <= 1) {
        await route.abort('failed');
      } else {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            versionInfo: { current: '1.0.0', required: '1.0.0', mismatch: false },
            updateValidationStatus: { status: 'NoUpdate' },
            networkRollbackOccurred: false,
            factoryResetResultAcked: false,
          })
        });
      }
    });

    // Mock set-password so the user can authenticate after resetting.
    await mockSetPasswordSuccess(page);

    // Mock ack-factory-reset-result (called when user dismisses the modal).
    await page.route('**/ack-factory-reset-result', async (route) => {
      await route.fulfill({ status: 200 });
    });

    await page.getByRole('button', { name: 'Factory Reset' }).first().click();
    await page.getByRole('dialog').getByRole('button', { name: 'Reset' }).click();

    await expect(page.getByText('The device is resetting')).toBeVisible({ timeout: 10000 });

    // Session invalidated → /login → requiresPasswordSet=true → /set-password.
    await expect(page).toHaveURL(/\/set-password/, { timeout: 15000 });
    await expect(page.getByRole('heading', { name: 'Set Password' })).toBeVisible({ timeout: 5000 });

    // Set new password → authenticate → dashboard.
    await fillPasswordFields(page, ['new-password', 'new-password']);
    await page.getByRole('button', { name: /set password/i }).click();
    await expect(page.getByText('Common Info')).toBeVisible({ timeout: 10000 });

    // ODS publishes the factory reset result via WebSocket after republishing.
    // status=0 is Success; error and context are null when nothing went wrong.
    await publishToWebsocket('FactoryResetV1', {
      keys: ['network'],
      result: { status: 0, error: null, context: null, paths: ['network'], data_wiped: true },
    });

    await expect(page.getByText('Factory Reset Completed', { exact: true })).toBeVisible({ timeout: 5000 });
    await expect(page.getByText('The factory reset completed successfully.')).toBeVisible();

    await page.getByRole('button', { name: 'OK' }).click();
    await expect(page.getByText('Factory Reset Completed', { exact: true })).not.toBeVisible();
  });

  test('success modal title does not flash to error state when dismissed', async ({ page }) => {
    await mockPortalAuth(page);
    await setupAndLogin(page, { factoryResetResultAcked: false });

    await page.route('**/ack-factory-reset-result', async (route) => {
      await route.fulfill({ status: 200 });
    });

    // Trigger the factory reset success modal via WebSocket (status: 0 = Success)
    await publishToWebsocket('FactoryResetV1', {
      keys: ['network'],
      result: { status: 0, error: null, context: null, paths: ['network'], data_wiped: true },
    });

    await expect(page.getByText('Factory Reset Completed', { exact: true })).toBeVisible({ timeout: 5000 });

    // Install mutation observer BEFORE clicking OK to catch the flash during close animation
    await page.evaluate(() => {
      (window as any).__factoryResetErrorFlash = false;
      const observer = new MutationObserver(() => {
        if (document.body.textContent?.includes('Factory Reset Failed')) {
          (window as any).__factoryResetErrorFlash = true;
        }
      });
      observer.observe(document.body, { subtree: true, childList: true, characterData: true });
      (window as any).__factoryResetObserver = observer;
    });

    await page.getByRole('button', { name: 'OK' }).click();
    await expect(page.getByText('Factory Reset Completed', { exact: true })).not.toBeVisible({ timeout: 5000 });

    const flashDetected = await page.evaluate(() => {
      (window as any).__factoryResetObserver?.disconnect();
      return (window as any).__factoryResetErrorFlash;
    });
    expect(flashDetected).toBe(false);
  });

  test('warning status shows the success modal with its context', async ({ page }) => {
    await mockPortalAuth(page);
    await setupAndLogin(page, { factoryResetResultAcked: false });

    // status=4 is Warning: the reset worked, a partition just needed a second
    // format attempt.
    await publishToWebsocket('FactoryResetV1', {
      keys: ['network'],
      result: {
        status: 4,
        error: null,
        context: 'etc reformatted twice',
        paths: ['network'],
        data_wiped: true,
      },
    });

    await expect(page.getByText('Factory Reset Completed', { exact: true })).toBeVisible({ timeout: 5000 });
    await expect(page.getByText('etc reformatted twice')).toBeVisible();
    await expect(page.getByTestId('factory-reset-data-wiped')).not.toBeVisible();
  });

  test('failure after data was wiped warns that preserved data may be lost', async ({ page }) => {
    await mockPortalAuth(page);
    await setupAndLogin(page, { factoryResetResultAcked: false });

    await publishToWebsocket('FactoryResetV1', {
      keys: ['network'],
      result: {
        status: 2,
        error: 'format failed',
        context: 'factory partition',
        paths: [],
        data_wiped: true,
      },
    });

    await expect(page.getByText('Factory Reset Failed', { exact: true })).toBeVisible({ timeout: 5000 });
    await expect(page.getByText('format failed')).toBeVisible();
    await expect(page.getByTestId('factory-reset-data-wiped')).toBeVisible();
    await expect(page.getByText('The device reported an unknown result.')).not.toBeVisible();
  });

  test('failure before any wipe does not warn about wiped data', async ({ page }) => {
    await mockPortalAuth(page);
    await setupAndLogin(page, { factoryResetResultAcked: false });

    // status=1 is Invalid — rejected before the destructive phase started.
    await publishToWebsocket('FactoryResetV1', {
      keys: ['network'],
      result: {
        status: 1,
        error: 'factory reset mode 4 is not supported',
        context: null,
        paths: [],
        data_wiped: false,
      },
    });

    await expect(page.getByText('Factory Reset Failed', { exact: true })).toBeVisible({ timeout: 5000 });
    await expect(page.getByTestId('factory-reset-data-wiped')).not.toBeVisible();
  });

  for (const status of [5, 4294967295]) {
    test(`unknown status code ${status} still shows a result modal`, async ({ page }) => {
      await mockPortalAuth(page);
      await setupAndLogin(page, { factoryResetResultAcked: false });

      await publishToWebsocket('FactoryResetV1', {
        keys: ['network'],
        result: {
          status,
          error: null,
          context: null,
          paths: [],
          data_wiped: false,
        },
      });

      await expect(page.getByText('Factory Reset Failed', { exact: true })).toBeVisible({ timeout: 5000 });
      await expect(page.getByText('The device reported an unknown result.')).toBeVisible();
    });
  }
});

test.describe('Device Factory Reset - Result Acknowledgement', () => {
  const ackedResult = {
    keys: ['network', 'acked-result'],
    result: { status: 0, error: null, context: null, paths: ['network'], data_wiped: true },
  };

  // The open factory reset dialog lists the preserve options of the message, so once they
  // show, the result is in the Core too
  async function publishResult(page: Page) {
    await page.getByRole('button', { name: 'Factory Reset' }).first().click();
    await publishToWebsocket('FactoryResetV1', ackedResult);
    await expect(page.getByText('acked-result')).toBeVisible({ timeout: 5000 });
  }

  test('a result acked on the device does not show the modal', async ({ page }) => {
    await setupAndLogin(page);
    // Only the healthcheck knows about the ack, as for a result acked in another browser
    await page.evaluate(() => sessionStorage.removeItem('factoryResetResultAcked'));

    await publishResult(page);

    await expect(page.getByText('Factory Reset Completed', { exact: true })).not.toBeVisible();
  });

  test('an acked result does not show again after a reboot', async ({ page }) => {
    await setupAndLogin(page);
    await publishResult(page);
    await page.getByRole('dialog').getByRole('button', { name: 'Cancel' }).click();

    await page.route('**/reboot', async (route) => {
      await route.fulfill({ status: 200, body: '' });
    });

    // First call fails (device offline), then the device is back in a new boot,
    // where the ack of the earlier boot no longer counts.
    let healthcheckCount = 0;
    await page.route('**/healthcheck', async (route) => {
      healthcheckCount++;
      if (healthcheckCount <= 1) {
        await route.abort('failed');
      } else {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            versionInfo: { current: '1.0.0', required: '1.0.0', mismatch: false },
            updateValidationStatus: { status: 'NoUpdate' },
            networkRollbackOccurred: false,
            factoryResetResultAcked: false,
            updateValidationAcked: true,
          }),
        });
      }
    });

    await page.getByRole('button', { name: 'Reboot' }).first().click();
    await page.getByRole('dialog').getByRole('button', { name: 'Reboot' }).click();

    await expect(page).toHaveURL(/\/login/, { timeout: 15000 });
    await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
    await expect(page.getByText('Factory Reset Completed', { exact: true })).not.toBeVisible();
  });

  // Logs out without a page reload, as the session ends when the device reboots
  async function logout(page: Page) {
    await page.route('**/logout', (route) => route.fulfill({ status: 200, body: '' }));
    await page.locator('[data-cy="user-menu"]').click();
    await page.getByRole('button', { name: /logout/i }).click();
    await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
  }

  async function login(page: Page) {
    const healthcheck = page.waitForResponse('**/healthcheck');
    await page.getByPlaceholder(/enter your password/i).fill('password');
    await page.getByRole('button', { name: /log in/i }).click();
    await expect(page.getByText('Common Info')).toBeVisible();
    await healthcheck;
  }

  test('a login without a page reload takes the ack state of the current boot', async ({ page }) => {
    await setupAndLogin(page);
    await publishResult(page);
    await page.getByRole('dialog').getByRole('button', { name: 'Cancel' }).click();
    await expect(page.getByText('Factory Reset Completed', { exact: true })).not.toBeVisible();
    await logout(page);

    // The device rebooted while this page stayed open, so the ack of the earlier boot is gone
    await mockHealthcheck(page, { factoryResetResultAcked: false });
    await login(page);

    await expect(page.getByText('Factory Reset Completed', { exact: true })).toBeVisible({ timeout: 5000 });
  });

  test('a login without a page reload does not show a result of an earlier boot', async ({ page }) => {
    await setupAndLogin(page);
    await publishResult(page);
    await page.getByRole('dialog').getByRole('button', { name: 'Cancel' }).click();
    await logout(page);

    // The new boot has no result and its acked flag is false
    await resetWebsocket();
    await mockHealthcheck(page, { factoryResetResultAcked: false });
    await login(page);
    await page.waitForTimeout(MODAL_SETTLE_MS);

    await expect(page.getByText('Factory Reset Completed', { exact: true })).not.toBeVisible();
  });
});
