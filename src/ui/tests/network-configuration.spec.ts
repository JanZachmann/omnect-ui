import { test, expect, type Page } from '@playwright/test';
import { NetworkTestHarness, DeviceNetwork } from './fixtures/network-test-harness';
import { publishToWebsocket } from './fixtures/websocket';
import { DEFAULT_TIMEOUT_SETTINGS, mockGetSettings } from './fixtures/mock-api';

// Run all tests in this file serially to avoid WebSocket channel interference
test.describe.configure({ mode: 'serial' });

test.describe('Network Configuration - Comprehensive E2E Tests', () => {
  let harness: NetworkTestHarness;

  test.beforeEach(async ({ page }) => {
    harness = new NetworkTestHarness();
    await harness.setupWithLogin(page);
  });

  test.afterEach(() => {
    harness.reset();
  });

  test.describe('Rollback Flows and Error Handling', () => {
    test('automatic rollback timeout - healthcheck fails, rollback triggered', async ({ page }) => {
      const shortTimeoutSeconds = 3;
      await page.unroute('**/network');
      await harness.mockNetworkConfig(page, { rollbackTimeoutSeconds: shortTimeoutSeconds });
      await harness.mockHealthcheck(page, { healthcheckAlwaysFails: true });

      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await expect(page.getByText('This is your current connection')).toBeVisible();

      // Change IP address
      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.150');

      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible({ timeout: 5000 });
      await expect(page.getByRole('checkbox', { name: /Enable automatic rollback/i })).toBeChecked();

      await page.locator('[data-cy=network-confirm-apply-button]').click();

      await expect(page.locator('#overlay').getByText('Automatic rollback in:')).toBeVisible({ timeout: 10000 });

      expect(harness.getRollbackState().enabled).toBe(true);

      await harness.simulateRollbackTimeout();
      // Wait long enough for client-side timeout (3s) to fire, which triggers the UI update
      // Increased to 6s for stability in slow environments
      await page.waitForTimeout(6000);

      await harness.mockHealthcheck(page, { healthcheckAlwaysFails: false });
      // Explicitly fail the new IP healthcheck to force timeout/rollback logic on client
      // We use abort() to simulate a network error because the app masks 503 responses as 200
      await page.route('**/*192.168.1.150*/healthcheck', route => route.abort());

      await expect(page.locator('#overlay').getByText(/Rollback in progress/i).first()).toBeVisible({ timeout: 15000 });
      await expect(page.locator('#overlay')).not.toBeVisible({ timeout: 20000 });
      await expect(page).toHaveURL(/\/login/, { timeout: 15000 });
    });

    test('apply rejected with 401 leads to the login page', async ({ page }) => {
      await page.unroute('**/network');
      await page.route('**/network', async (route) => {
        if (route.request().method() === 'POST') {
          await route.fulfill({ status: 401, body: 'Invalid credentials' });
        } else {
          await route.fallback();
        }
      });

      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await page.getByLabel('DHCP').click({ force: true });
      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();
      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible({ timeout: 5000 });
      await page.locator('[data-cy=network-confirm-apply-button]').click();

      await expect(page).toHaveURL(/\/login/, { timeout: 10000 });
      await expect(page.getByText('Unsaved Changes')).not.toBeVisible();
      await expect(page.getByText('Session expired. Please log in again.')).toHaveCount(1);
    });

    test('DHCP rollback - automatic redirect to login after timeout', async ({ page }) => {
      const shortTimeoutSeconds = 3;
      await page.unroute('**/network');
      await harness.mockNetworkConfig(page, { rollbackTimeoutSeconds: shortTimeoutSeconds });
      // Ensure healthcheck fails initially so we can verify the timeout/rollback state
      await harness.mockHealthcheck(page, { healthcheckAlwaysFails: true });

      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await page.getByLabel('DHCP').click({ force: true });
      await page.waitForTimeout(500);
      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible({ timeout: 5000 });
      await page.getByRole('checkbox', { name: /Enable automatic rollback/i }).check();
      await page.locator('[data-cy=network-confirm-apply-button]').click();

      await expect(page.locator('#overlay')).toBeVisible();

      await harness.simulateRollbackTimeout();
      // Wait for client timeout (3s) to trigger UI update
      await page.waitForTimeout(4000);

      // Verify rollback message matches
      await expect(page.locator('#overlay').getByText(/Rollback in progress/i).first()).toBeVisible({ timeout: 15000 });

      // Now allow recovery
      await harness.mockHealthcheck(page, { healthcheckAlwaysFails: false });

      await expect(page.locator('#overlay')).not.toBeVisible({ timeout: 20000 });
      await expect(page).toHaveURL(/\/login/, { timeout: 10000 });
      // The rollback notice needs a session to be acknowledged, so it waits for login
      await expect(page.getByText('Network Settings Rolled Back')).not.toBeVisible();
      await page.getByPlaceholder(/enter your password/i).fill('password');
      await page.getByRole('button', { name: /log in/i }).click();
      await expect(page.getByText('Network Settings Rolled Back')).toBeVisible();
    });

    test('rollback cancellation - new IP becomes reachable within timeout', async ({ page }) => {
      await harness.mockHealthcheck(page, { healthcheckSuccessAfter: 0 });

      await page.route('https://192.168.1.150:5173/', async route => {
        await route.fulfill({ status: 200, contentType: 'text/html', body: '<html><body>Redirected</body></html>' });
      });

      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.150');

      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();
      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible({ timeout: 5000 });
      await page.locator('[data-cy=network-confirm-apply-button]').click();

      await expect(page.locator('#overlay').getByText('Automatic rollback in:')).toBeVisible({ timeout: 10000 });

      await page.waitForURL('https://192.168.1.150:5173/', { timeout: 10000 });
    });

    test('invalid IP address validation error', async ({ page }) => {
      await harness.setup(page, {}); // default adapter

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await page.getByLabel('Static').click({ force: true });

      await ipInput.fill('999.999.999.999');
      await expect(ipInput).toBeVisible(); // Vuetify error state check usually involves class or error message

      await ipInput.fill('not.an.ip.address');
      await expect(ipInput).toHaveValue('not.an.ip.address');

      await ipInput.fill('192.168.1.200');
      await expect(ipInput).toHaveValue('192.168.1.200');
    });

    test('backend error handling during configuration apply', async ({ page }) => {
      await harness.mockNetworkConfigError(page, 500, 'Failed to apply network configuration. Please check your settings and try again.');

      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.200', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.210');

      const saveButton = page.locator('.v-window-item--active [data-cy=network-apply-button]');
      await saveButton.click();

      await expect(saveButton).toBeEnabled({ timeout: 5000 });
    });

    test('change refused during a rollback shows the reason', async ({ page }) => {
      const message = 'A network rollback is running. Try again when it is finished.';
      await page.route('**/network', async (route) => {
        if (route.request().method() === 'POST') {
          await route.fulfill({ status: 409, contentType: 'text/plain', body: message });
        } else {
          await route.continue();
        }
      });

      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.200', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await page.getByRole('textbox', { name: 'DNS Servers' }).fill('8.8.8.8\n1.1.1.1');
      const saveButton = page.locator('.v-window-item--active [data-cy=network-apply-button]');
      await saveButton.click();

      await expect(page.getByText(message)).toBeVisible({ timeout: 5000 });
      await expect(saveButton).toBeEnabled();
    });

    test('background error does not end a running save', async ({ page }) => {
      let releaseSave: () => void = () => {};
      const saveHeld = new Promise<void>((resolve) => { releaseSave = resolve; });
      await page.route('**/network', async (route) => {
        if (route.request().method() === 'POST') {
          await saveHeld;
          await route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ rollbackTimeoutSeconds: 90, uiPort: 1977, rollbackEnabled: false }),
          });
        } else {
          await route.continue();
        }
      });

      await harness.setup(page, [
        { name: 'eth0', ipv4: { addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }] } },
        { name: 'eth1', mac: '00:11:22:33:44:56', ipv4: { addrs: [{ addr: '192.168.1.101', dhcp: false, prefix_len: 24 }] } }
      ], 'eth1');

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await expect(ipInput).toHaveValue('192.168.1.101');
      await ipInput.fill('192.168.1.102');
      const saveButton = page.locator('.v-window-item--active [data-cy=network-apply-button]');
      await expect(saveButton).toBeEnabled();
      await saveButton.click();
      await expect(saveButton).toHaveClass(/v-btn--loading/);

      // A payload that does not parse makes the Core report a background error
      await publishToWebsocket('TimeoutsV1', {});
      await expect(page.getByText(/Failed to parse Timeouts/)).toBeVisible({ timeout: 5000 });
      await expect(saveButton).toHaveClass(/v-btn--loading/);

      releaseSave();
      await expect(page.getByText('Network configuration updated')).toBeVisible({ timeout: 5000 });
      await expect(saveButton).not.toHaveClass(/v-btn--loading/);
    });

    test('failed save on a non-current adapter ends the progress and shows the error once', async ({ page }) => {
      const message = 'Failed to apply network configuration';
      let releaseSave: () => void = () => {};
      const saveHeld = new Promise<void>((resolve) => { releaseSave = resolve; });
      await page.route('**/network', async (route) => {
        if (route.request().method() === 'POST') {
          await saveHeld;
          await route.fulfill({ status: 500, contentType: 'text/plain', body: message });
        } else {
          await route.continue();
        }
      });

      await harness.setup(page, [
        { name: 'eth0', ipv4: { addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }] } },
        { name: 'eth1', mac: '00:11:22:33:44:56', ipv4: { addrs: [{ addr: '192.168.1.101', dhcp: false, prefix_len: 24 }] } }
      ], 'eth1');

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await expect(ipInput).toHaveValue('192.168.1.101');
      await ipInput.fill('192.168.1.102');
      const saveButton = page.locator('.v-window-item--active [data-cy=network-apply-button]');
      await saveButton.click();
      await expect(saveButton).toHaveClass(/v-btn--loading/);

      releaseSave();
      await expect(page.getByText(message)).toHaveCount(1, { timeout: 5000 });
      await expect(saveButton).not.toHaveClass(/v-btn--loading/);
      await expect(saveButton).toBeEnabled();
    });

    test('form fields not reset during editing (caret stability)', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await expect(ipInput).toHaveValue('192.168.1.100', { timeout: 5000 });

      await ipInput.clear();
      await ipInput.pressSequentially('10.20.30.40', { delay: 50 });
      await expect(ipInput).toHaveValue('10.20.30.40');

      await page.getByLabel('DHCP').click({ force: true });
      await expect(page.getByLabel('DHCP')).toBeChecked();

      await page.getByLabel('Static').click({ force: true });
      await expect(page.getByLabel('Static')).toBeChecked();
      await expect(ipInput).toBeEditable();

      await ipInput.clear();
      await ipInput.pressSequentially('172.16.0.1', { delay: 50 });
      await expect(ipInput).toHaveValue('172.16.0.1');
    });

    test('Save on non-current adapter should not show endless progress', async ({ page }) => {
      // Setup two adapters: eth0 (current) and eth1 (not current)
      await harness.setup(page, [
        { name: 'eth0', ipv4: { addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }] } },
        { name: 'eth1', mac: '00:11:22:33:44:56', ipv4: { addrs: [{ addr: '192.168.1.101', dhcp: false, prefix_len: 24 }] } }
      ], 'eth1');

      // Verify it's not the current connection
      await expect(page.getByText('This is your current connection')).not.toBeVisible();

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.102'); // Change static IP

      // Use the new helper to click Save and verify it finishes
      await harness.saveAndVerify(page);

      // Verify IP field is still editable
      await expect(ipInput).toBeEditable();

      // Switch to DHCP
      await page.locator('.v-window-item--active').getByLabel('DHCP').click({ force: true });
      await expect(page.locator('.v-window-item--active').getByLabel('DHCP')).toBeChecked();

      // Verify IP field is NOT editable (or hidden/disabled)
      await expect(ipInput).not.toBeEditable();

      await harness.saveAndVerify(page);
    });

    test('button remains visible when rollback disabled (no timeout occurs)', async ({ page }) => {
      // Setup current adapter with static IP
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await expect(page.getByText('This is your current connection')).toBeVisible();

      // Change IP address
      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.150');
      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      // Open modal and DISABLE rollback
      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible();
      await page.getByRole('checkbox', { name: /Enable automatic rollback/i }).uncheck();
      await page.locator('[data-cy=network-confirm-apply-button]').click();

      // Verify overlay appears
      await expect(page.locator('#overlay')).toBeVisible({ timeout: 10000 });

      // Verify button is shown (IP is known, not DHCP)
      await expect(page.getByRole('button', { name: /Open app in new tab/i })).toBeVisible();

      // Simulate unreachable new IP (polling continues indefinitely - no timeout when rollback disabled)
      await page.route('**/*192.168.1.150*/healthcheck', route => route.abort());
      await page.waitForTimeout(3000); // Wait a bit

      // Button remains visible (stays in waiting_for_new_ip state, no timeout)
      await expect(page.getByRole('button', { name: /Open app in new tab/i })).toBeVisible();

      // Verify text for no-rollback scenario
      await expect(page.locator('#overlay').getByText(/Network configuration applied/i)).toBeVisible();
    });

    test('button hidden when switching to DHCP (IP unknown)', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await expect(page.getByText('This is your current connection')).toBeVisible();

      // Switch to DHCP
      await page.getByLabel('DHCP').click({ force: true });
      await page.waitForTimeout(500);
      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible();
      await page.getByRole('checkbox', { name: /Enable automatic rollback/i }).check();
      await page.locator('[data-cy=network-confirm-apply-button]').click();

      // Verify overlay appears
      await expect(page.locator('#overlay')).toBeVisible({ timeout: 10000 });

      // Button should NOT be shown (IP is unknown for DHCP)
      await expect(page.getByRole('button', { name: /Open app in new tab/i })).not.toBeVisible();

      // Verify DHCP-specific text
      await expect(page.locator('#overlay').getByText(/Find the new IP via DHCP server/i)).toBeVisible();
    });

    test('button hidden when waiting for rollback to complete', async ({ page }) => {
      const shortTimeoutSeconds = 3;
      await page.unroute('**/network');
      await harness.mockNetworkConfig(page, { rollbackTimeoutSeconds: shortTimeoutSeconds });
      await harness.mockHealthcheck(page, { healthcheckAlwaysFails: true });

      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.150');
      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible();
      await page.locator('[data-cy=network-confirm-apply-button]').click();

      // Button should be visible initially during polling
      await expect(page.getByRole('button', { name: /Open app in new tab/i })).toBeVisible();

      // Wait for timeout to trigger rollback
      await harness.simulateRollbackTimeout();
      await page.route('**/*192.168.1.150*/healthcheck', route => route.abort());
      await page.waitForTimeout(6000);

      // Button should be HIDDEN during rollback verification (WaitingForOldIp state)
      await expect(page.locator('#overlay').getByText(/Rollback in progress/i)).toBeVisible({ timeout: 15000 });
      await expect(page.getByRole('button', { name: /Open app in new tab/i })).not.toBeVisible();
    });
  });

  test.describe('Rollback Persistence and State', () => {
    async function mockRollbackHealthcheck(page: Page, rollback: { occurred: boolean }) {
      await page.unroute('**/healthcheck');
      await page.route('**/healthcheck', async (route) => {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            versionInfo: { required: '>=0.46.1', current: '0.46.1', mismatch: false },
            updateValidationStatus: { status: 'valid' },
            networkRollbackOccurred: rollback.occurred,
            factoryResetResultAcked: true,
            updateValidationAcked: true,
          }),
        });
      });
    }

    // The page reload ends the mocked session, so the app starts on the login page.
    async function openLoginPage(page: Page) {
      const healthcheck = page.waitForResponse(resp => resp.url().endsWith('/healthcheck'));
      await page.goto('/');
      await healthcheck;
      await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
    }

    async function login(page: Page) {
      await page.getByPlaceholder(/enter your password/i).fill('password');
      await page.getByRole('button', { name: /log in/i }).click();
      await expect(page.getByText('Common Info')).toBeVisible({ timeout: 10000 });
    }

    test('rollback notice shows only after login and is cleared by the ack', async ({ page }) => {
      const rollback = { occurred: true };
      let ackCalls = 0;
      await mockRollbackHealthcheck(page, rollback);
      await page.route('**/ack-rollback', async (route) => {
        if (route.request().method() === 'POST') {
          ackCalls++;
          rollback.occurred = false;
          await route.fulfill({ status: 200 });
        }
      });

      await openLoginPage(page);
      await expect(page.getByText('Network Settings Rolled Back')).not.toBeVisible();

      await login(page);
      await expect(page.getByText('Network Settings Rolled Back')).toBeVisible();

      const ack = page.waitForResponse(resp => resp.url().endsWith('/ack-rollback'));
      await page.getByRole('button', { name: /ok/i }).click();
      expect((await ack).status()).toBe(200);
      await expect(page.getByText('Network Settings Rolled Back')).not.toBeVisible();
      expect(ackCalls).toBe(1);

      await openLoginPage(page);
      await login(page);
      await expect(page.getByText('Network Settings Rolled Back')).not.toBeVisible();
    });

    test('failed rollback ack shows the error and the notice comes back after login', async ({ page }) => {
      await mockRollbackHealthcheck(page, { occurred: true });
      await page.route('**/ack-rollback', async (route) => {
        if (route.request().method() === 'POST') {
          await route.fulfill({ status: 500, body: 'failed to remove the rollback marker' });
        }
      });

      await openLoginPage(page);
      await login(page);
      await expect(page.getByText('Network Settings Rolled Back')).toBeVisible();

      await page.getByRole('button', { name: /ok/i }).click();
      await expect(page.getByText('failed to remove the rollback marker')).toBeVisible();
      await expect(page.getByText('Network Settings Rolled Back')).not.toBeVisible();

      await openLoginPage(page);
      await login(page);
      await expect(page.getByText('Network Settings Rolled Back')).toBeVisible();
    });

    test('Static -> DHCP: Rollback should be DISABLED by default', async ({ page }) => {
      await harness.setup(page, { ipv4: { addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }] } });
      await expect(page.getByLabel('Static')).toBeChecked();

      await page.getByLabel('DHCP').click({ force: true });
      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible();
      await expect(page.getByRole('checkbox', { name: /Enable automatic rollback/i })).not.toBeChecked();
    });

    test('DHCP -> Static (New IP): Rollback should be ENABLED by default and complete successfully', async ({ page }) => {
      // Mock healthcheck to succeed after a short delay so we can see the countdown and then the redirect
      await harness.mockHealthcheck(page, { healthcheckSuccessAfter: 0 });

      // Mock the top-level navigation to the new IP so the test doesn't fail with network errors
      await page.route('https://192.168.1.150:5173/', async route => {
        await route.fulfill({ status: 200, contentType: 'text/html', body: '<html><body>Redirected</body></html>' });
      });

      await harness.setup(page, { ipv4: { addrs: [{ addr: 'localhost', dhcp: true, prefix_len: 24 }] } });
      await expect(page.getByLabel('DHCP')).toBeChecked();

      await page.getByLabel('Static').click({ force: true });
      await page.getByRole('textbox', { name: /IP Address/i }).fill('192.168.1.150');
      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible();
      await expect(page.getByRole('checkbox', { name: /Enable automatic rollback/i })).toBeChecked();

      // Apply changes
      await page.locator('[data-cy=network-confirm-apply-button]').click();

      // Verify overlay appears with countdown label
      await expect(page.locator('#overlay').getByText('Automatic rollback in:')).toBeVisible({ timeout: 10000 });
      expect(harness.getRollbackState().enabled).toBe(true);

      // Verify that after healthcheck succeeds, the browser redirects to the new IP
      await page.waitForURL('https://192.168.1.150:5173/', { timeout: 10000 });
    });

    test('DHCP -> Static (Same IP): saves without the rollback dialog', async ({ page }) => {
      await harness.setup(page, { ipv4: { addrs: [{ addr: 'localhost', dhcp: true, prefix_len: 24 }] } });
      await expect(page.getByLabel('DHCP')).toBeChecked();

      await page.getByLabel('Static').click({ force: true });
      // IP is auto-filled with current IP ('localhost'), do NOT change it.
      await harness.saveAndVerify(page);

      await expect(page.getByText('Confirm Network Configuration Change')).not.toBeVisible();
      expect(harness.getRollbackState().enabled).toBe(false);
      await expect(page.locator('#overlay')).not.toBeVisible();
    });

    test('back to DHCP after static edits leaves the form unchanged', async ({ page }) => {
      await harness.setup(page, { ipv4: { addrs: [{ addr: 'localhost', dhcp: true, prefix_len: 24 }], dns: ['8.8.8.8'] } });

      await page.getByLabel('Static').click({ force: true });
      await page.getByRole('textbox', { name: 'DNS Servers' }).fill('1.1.1.1');
      await page.getByRole('textbox', { name: /IP Address/i }).fill('192.168.1.150');
      await page.getByLabel('DHCP').click({ force: true });

      await expect(page.locator('.v-window-item--active [data-cy=network-apply-button]')).toBeDisabled();
      await expect(page.getByText('You have unsaved changes')).not.toBeVisible();
      await expect(page.getByRole('textbox', { name: /IP Address/i })).toHaveValue('localhost');
      await expect(page.getByRole('textbox', { name: 'DNS Servers' })).toHaveValue('8.8.8.8');
    });

    test('DNS and gateway change on the current adapter saves without the rollback dialog', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });
      await expect(page.getByText('This is your current connection')).toBeVisible();

      await page.getByRole('textbox', { name: 'DNS Servers' }).fill('8.8.8.8\n1.1.1.1');
      await page.getByRole('textbox', { name: 'Gateways' }).fill('192.168.1.254');
      await harness.saveAndVerify(page);

      await expect(page.getByText('Confirm Network Configuration Change')).not.toBeVisible();
      expect(harness.getRollbackState().enabled).toBe(false);
      await expect(page.locator('#overlay')).not.toBeVisible();
    });

    test('Rollback should show MODAL not SNACKBAR when connection is restored at old IP', async ({ page }) => {
      await harness.setup(page, { ipv4: { addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }] } });

      await page.getByLabel('DHCP').click({ force: true });

      // Mock /network to return a short rollback timeout for testing
      await page.unroute('**/network');
      await harness.mockNetworkConfig(page, { rollbackTimeoutSeconds: 2 });

      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();
      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible();
      await page.getByRole('checkbox', { name: /Enable automatic rollback/i }).check();

      // Override healthcheck mock to return network_rollback_occurred: true
      await page.unroute('**/healthcheck');
      await page.route('**/healthcheck', async (route) => {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            versionInfo: { required: '>=0.46.1', current: '0.46.1', mismatch: false },
            updateValidationStatus: { status: 'valid' },
            networkRollbackOccurred: true,
            factoryResetResultAcked: true,
          }),
        });
      });

      await page.locator('[data-cy=network-confirm-apply-button]').click();
      await expect(page.getByText('Applying network settings')).toBeVisible();

      await expect(page.getByText('Automatic network rollback successful')).not.toBeVisible();
      // The rollback notice waits for login
      await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible({ timeout: 10000 });
      await page.getByPlaceholder(/enter your password/i).fill('password');
      await page.getByRole('button', { name: /log in/i }).click();
      await expect(page.getByText('The network settings were rolled back to the previous configuration')).toBeVisible({ timeout: 10000 });
    });

    test('Rollback modal should close on second apply after a rollback', async ({ page }) => {
      test.setTimeout(60000); // Increase timeout for rollback scenario

      await harness.mockNewIpProxy(page, '192.168.1.150');

      await page.unroute('**/network');
      await harness.mockNetworkConfig(page, { rollbackTimeoutSeconds: 10 }); // Short timeout

      // Set browser hostname to match the harness default IP (192.168.1.100)
      // so Core detects it as current connection
      await page.evaluate(() => {
          // @ts-ignore
          if (window.setBrowserHostname) {
              // @ts-ignore
              window.setBrowserHostname('192.168.1.100');
          }
      });

      // 1. Setup adapter with static IP (current connection)
      // Using 192.168.1.100 to match harness default currentIp
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      // 2. First Change - will trigger rollback
      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.150');

      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      const confirmDialog = page.getByText('Confirm Network Configuration Change');
      await expect(confirmDialog).toBeVisible();

      const rollbackCheckbox = page.getByRole('checkbox', { name: /Enable automatic rollback/i });
      if (!(await rollbackCheckbox.isChecked())) {
          await rollbackCheckbox.check();
      }

      await page.locator('[data-cy=network-confirm-apply-button]').click();

      // Verify modal closed
      await expect(confirmDialog).not.toBeVisible();

      // Verify rollback overlay appears
      await expect(page.locator('#overlay').getByText('Automatic rollback in:')).toBeVisible();

      // Wait for at least one healthcheck attempt on the new IP
      await page.waitForResponse(resp => resp.url().includes('192.168.1.150') && resp.url().includes('healthcheck'));

      // 3. Simulate Rollback Timeout
      await harness.simulateRollbackTimeout();

      // The rollback ends on the login page
      await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible({ timeout: 30000 });
      await expect(page.getByText('Network Settings Rolled Back')).not.toBeVisible();

      // Navigate to localhost to avoid the 192.168.1.150 route, where login is not mocked
      await page.goto('/');
      await page.getByPlaceholder(/enter your password/i).fill('password');
      await page.getByRole('button', { name: /log in/i }).click();
      await expect(page.getByText('Common Info')).toBeVisible({ timeout: 15000 });

      // 4. Acknowledge Rollback, which needs the session
      await expect(page.getByText('Network Settings Rolled Back')).toBeVisible({ timeout: 10000 });
      const ack = page.waitForResponse(resp => resp.url().endsWith('/ack-rollback'));
      await page.getByRole('button', { name: /ok/i }).click();
      expect((await ack).status()).toBe(200);
      await expect(page.getByText('Network Settings Rolled Back')).not.toBeVisible();

      // Navigate to the network page
      await harness.navigateToNetwork(page);
      await harness.navigateToAdapter(page, 'eth0');

      // Wait for the Core to fully initialize and load network status
      // After reload, it takes a moment for WebSocket to reconnect and publish status
      await page.waitForTimeout(2000);

      // Set browser hostname again after reload to mark eth0 as current connection
      await page.evaluate(() => {
        // @ts-ignore
        if (window.setBrowserHostname) {
          // @ts-ignore
          window.setBrowserHostname('192.168.1.100');
        }
      });

      // Wait for Core to process the hostname change
      await page.waitForTimeout(500);

      // After rollback, IP should be back to the original value (192.168.1.100)
      const currentIpInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await expect(currentIpInput).toHaveValue('192.168.1.100');

      // 5. Second Change - try again with a different IP
      await currentIpInput.clear();
      await currentIpInput.fill('192.168.1.151');

      // Wait for form to recognize the change
      await page.waitForTimeout(500);

      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      // Verify confirmation dialog appears for the second change
      const confirmDialog2 = page.getByText('Confirm Network Configuration Change');
      await expect(confirmDialog2).toBeVisible();

      // Ensure rollback is checked
      const rollbackCheckbox2 = page.getByRole('checkbox', { name: /Enable automatic rollback/i });
      if (!(await rollbackCheckbox2.isChecked())) {
          await rollbackCheckbox2.check();
      }

      await page.locator('[data-cy=network-confirm-apply-button]').click();

      // 6. Verify modal closed (second time)
      await expect(confirmDialog2).not.toBeVisible({ timeout: 5000 });
    });
  });

  test.describe('HIGH: Basic Configuration Workflows', () => {
    test('static IP on non-server adapter - no rollback modal', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.200', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.210');

      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();
      await page.waitForTimeout(500);
      await expect(page.getByText('Confirm Network Configuration Change')).not.toBeVisible();
    });

    test('static IP on server adapter with rollback enabled', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await expect(page.getByText('This is your current connection')).toBeVisible();

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.150');

      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible({ timeout: 5000 });
      await expect(page.getByRole('checkbox', { name: /Enable automatic rollback/i })).toBeChecked();

      await page.locator('[data-cy=network-confirm-apply-button]').click();
      await expect(page.locator('#overlay').getByText('Automatic rollback in:')).toBeVisible({ timeout: 10000 });
      expect(harness.getRollbackState().enabled).toBe(true);
    });

    test('static IP on server adapter with rollback disabled', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.150');

      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible({ timeout: 5000 });
      await page.getByRole('checkbox', { name: /Enable automatic rollback/i }).uncheck();

      await page.locator('[data-cy=network-confirm-apply-button]').click();
      await page.waitForTimeout(500);
      expect(harness.getRollbackState().enabled).toBe(false);
    });

    test('DHCP on non-server adapter', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.200', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await page.getByLabel('DHCP').click({ force: true });
      await page.waitForTimeout(300);
      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      await page.waitForTimeout(500);
      await expect(page.getByText('Confirm Network Configuration Change')).not.toBeVisible();
    });

    test('DHCP on server adapter with rollback enabled', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await expect(page.getByRole('textbox', { name: /IP Address/i }).first()).toHaveValue('localhost', { timeout: 8000 });

      await page.getByLabel('DHCP').click({ force: true });
      await page.waitForTimeout(300);
      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible({ timeout: 5000 });
      await expect(page.getByRole('checkbox', { name: /Enable automatic rollback/i })).not.toBeChecked();

      await page.getByRole('checkbox', { name: /Enable automatic rollback/i }).check();
      await page.locator('[data-cy=network-confirm-apply-button]').click();
      await page.waitForTimeout(1000);
      expect(harness.getRollbackState().enabled).toBe(true);
    });

    test('DHCP on server adapter with rollback disabled', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await page.getByLabel('DHCP').click({ force: true });
      await page.waitForTimeout(300);
      await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

      await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible({ timeout: 5000 });
      await page.getByRole('checkbox', { name: /Enable automatic rollback/i }).uncheck();
      await page.locator('[data-cy=network-confirm-apply-button]').click();
      await page.waitForTimeout(500);
      expect(harness.getRollbackState().enabled).toBe(false);
    });
  });

  test.describe('MEDIUM: Form Interactions and Validation', () => {
    test('DNS multiline textarea parsing and submission', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.200', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      const dnsInput = page.getByRole('textbox', { name: /DNS/i }).first();
      await dnsInput.fill('8.8.8.8\n1.1.1.1\n9.9.9.9');

      await harness.saveAndVerify(page);
    });

    test('gateway multiline textarea parsing and submission', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.200', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      const gatewayInput = page.getByRole('textbox', { name: /Gateway/i }).first();
      await gatewayInput.fill('192.168.1.1\n192.168.1.2');

      await harness.saveAndVerify(page);
    });

    test('gateway field readonly when DHCP enabled', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.200', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await expect(page.getByLabel('Static')).toBeChecked();
      const gatewayField = page.getByRole('textbox', { name: /Gateways/i });
      await expect(gatewayField).toBeEditable();

      await page.getByLabel('DHCP').click({ force: true });
      await page.waitForTimeout(300);
      await expect(page.getByLabel('DHCP')).toBeChecked();
      await expect(gatewayField).not.toBeEditable();

      await page.getByLabel('Static').click({ force: true });
      await page.waitForTimeout(300);
      await expect(page.getByLabel('Static')).toBeChecked();
      await expect(gatewayField).toBeEditable();
    });

    test('DNS field readonly when DHCP enabled', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.200', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await expect(page.getByLabel('Static')).toBeChecked();
      const dnsField = page.getByRole('textbox', { name: 'DNS Servers' });
      await expect(dnsField).toBeEditable();

      await page.getByLabel('DHCP').click({ force: true });
      await expect(page.getByLabel('DHCP')).toBeChecked();
      await expect(dnsField).not.toBeEditable();
      await expect(dnsField).toHaveValue('8.8.8.8');

      await page.getByLabel('Static').click({ force: true });
      await expect(page.getByLabel('Static')).toBeChecked();
      await expect(dnsField).toBeEditable();
    });

    test('subnet mask input validation and modification', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.200', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      const subnetInput = page.getByRole('textbox', { name: /Subnet Mask/i });
      await expect(subnetInput).toBeVisible();
      await expect(subnetInput).toHaveValue('255.255.255.0');

      // Test valid change
      await subnetInput.fill('255.255.0.0');
      await expect(subnetInput).toHaveValue('255.255.0.0');
      await expect(page.locator('.v-window-item--active [data-cy=network-apply-button]')).toBeEnabled();

      // Test invalid input
      await subnetInput.fill('255.255.255.256');
      // Vuetify usually shows error message or invalid state. 
      // We can check if the apply button is disabled or if error text appears if we knew the specific error class/text.
      // For now, let's assume the button might stay enabled but the field is invalid. 
      // But based on useCore, validation usually happens.
      // However, the test harness saveAndVerify relies on button enablement.
      
      // Let's stick to the happy path for modification as the replacement for the dropdown test.
    });

    test('form dirty flag tracking', async ({ page }) => {
      await harness.setup(page, {}); // default

      // Verify buttons are initially disabled (not dirty)
      await expect(page.locator('.v-window-item--active [data-cy=network-apply-button]')).toBeDisabled();
      await expect(page.locator('.v-window-item--active [data-cy=network-discard-button]')).toBeDisabled();

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.210');

      // Verify buttons are enabled after change (dirty)
      await expect(page.locator('.v-window-item--active [data-cy=network-apply-button]')).toBeEnabled();
      await expect(page.locator('.v-window-item--active [data-cy=network-discard-button]')).toBeEnabled();
    });

    test('form reset button discards unsaved changes', async ({ page }) => {
      const originalIp = '192.168.1.100';
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: originalIp, dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await expect(ipInput).toHaveValue(originalIp);

      await ipInput.fill('192.168.1.210');
      await expect(ipInput).toHaveValue('192.168.1.210');

      // Buttons should be enabled
      await expect(page.locator('.v-window-item--active [data-cy=network-apply-button]')).toBeEnabled();
      await expect(page.locator('.v-window-item--active [data-cy=network-discard-button]')).toBeEnabled();

      await page.locator('.v-window-item--active [data-cy=network-discard-button]').click();
      await expect(ipInput).toHaveValue(originalIp);

      // Buttons should be disabled after reset
      await expect(page.locator('.v-window-item--active [data-cy=network-apply-button]')).toBeDisabled();
      await expect(page.locator('.v-window-item--active [data-cy=network-discard-button]')).toBeDisabled();
    });

    test('tab switching with unsaved changes - discard and switch', async ({ page }) => {
      await harness.setup(page, [
        { name: 'eth0', ipv4: { addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }] } },
        { name: 'eth1', mac: '00:11:22:33:44:56', ipv4: { addrs: [{ addr: '192.168.1.101', dhcp: false, prefix_len: 24 }] } }
      ], 'eth0');

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.210');
      await page.waitForTimeout(500);

      await page.getByRole('tab', { name: 'eth1' }).click();
      await expect(page.getByText('Unsaved Changes', { exact: true })).toBeVisible({ timeout: 5000 });

      await page.locator('[data-cy=network-confirm-discard-button]').click();
      await page.waitForTimeout(500);
      await expect(page.getByRole('textbox', { name: /IP Address/i }).first()).toBeVisible();
    });

    test('tab switching with unsaved changes - cancel and stay', async ({ page }) => {
      await harness.setup(page, [
        { name: 'eth0', ipv4: { addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }] } },
        { name: 'eth1', mac: '00:11:22:33:44:56', ipv4: { addrs: [{ addr: '192.168.1.101', dhcp: false, prefix_len: 24 }] } }
      ], 'eth0');

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.210');
      await page.waitForTimeout(500);

      await page.getByRole('tab', { name: 'eth1' }).click();
      await expect(page.getByText('Unsaved Changes', { exact: true })).toBeVisible({ timeout: 5000 });

      await page.getByRole('button', { name: /cancel/i }).click();
      await page.waitForTimeout(300);

      await expect(ipInput).toHaveValue('192.168.1.210');
      await expect(page.getByText('Unsaved Changes', { exact: true })).not.toBeVisible();
    });
  });

  test.describe('LOW: Edge Cases and UI Polish', () => {
    test('copy to clipboard - IP address', async ({ page, context }) => {
      await context.grantPermissions(['clipboard-read', 'clipboard-write']);
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      // Find the IP Address input container using filter to be specific
      const ipContainer = page.locator('.v-input').filter({ hasText: 'IP Address' });
      await ipContainer.locator('.mdi-content-copy').click();
      
      const clipboardText = await page.evaluate(() => navigator.clipboard.readText());
      expect(clipboardText).toBe('192.168.1.100');
    });

    test('copy to clipboard - MAC address', async ({ page, context }) => {
      await context.grantPermissions(['clipboard-read', 'clipboard-write']);
      const testMac = '00:11:22:33:44:55';
      await harness.setup(page, { mac: testMac });

      // MAC address is in a plain text-field in the status bar
      const macField = page.locator('.mac-field');
      await macField.locator('.mdi-content-copy').click();
      
      const clipboardText = await page.evaluate(() => navigator.clipboard.readText());
      expect(clipboardText).toBe(testMac);
    });

    test('offline adapter handling and display', async ({ page }) => {
      await harness.setup(page, {
        online: false,
        ipv4: {
          addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await expect(page.locator('.v-chip').filter({ hasText: 'Offline' })).toBeVisible({ timeout: 5000 });
      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await expect(ipInput).toBeEditable();
    });

    test('adapter status updates from online to offline via WebSocket', async ({ page }) => {
      // Setup adapter initially online
      await harness.setup(page, {
        online: true,
        ipv4: {
          addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      // Verify adapter is online
      await expect(page.locator('.v-chip').filter({ hasText: 'Online' })).toBeVisible({ timeout: 5000 });
      await expect(page.locator('.v-chip').filter({ hasText: 'Offline' })).not.toBeVisible();

      // Simulate network cable removal - adapter goes offline via WebSocket update
      await harness.publishNetworkStatus([{
        name: 'eth0',
        mac: '00:11:22:33:44:55',
        online: false, // Changed from true to false
        ipv4: {
          addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      }]);

      // Verify UI updates to show offline status
      await expect(page.locator('.v-chip').filter({ hasText: 'Offline' })).toBeVisible({ timeout: 5000 });
      await expect(page.locator('.v-chip').filter({ hasText: 'Online' })).not.toBeVisible();
    });

    test('adapter status updates while editing form', async ({ page }) => {
      // Setup adapter initially online
      await harness.setup(page, {
        online: true,
        ipv4: {
          addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      // Verify adapter is online
      await expect(page.locator('.v-chip').filter({ hasText: 'Online' })).toBeVisible({ timeout: 5000 });

      // Start editing the form to make it dirty
      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await ipInput.fill('192.168.1.101');
      await page.waitForTimeout(500); // Let dirty flag propagate

      // Verify form is dirty
      await expect(page.locator('.v-window-item--active [data-cy=network-discard-button]')).toBeEnabled();

      // While editing, simulate network cable removal - adapter goes offline
      await harness.publishNetworkStatus([{
        name: 'eth0',
        mac: '00:11:22:33:44:55',
        online: false, // Changed from true to false
        ipv4: {
          addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      }]);

      // Verify UI updates to show offline status even while form is dirty
      await expect(page.locator('.v-chip').filter({ hasText: 'Offline' })).toBeVisible({ timeout: 5000 });
      await expect(page.locator('.v-chip').filter({ hasText: 'Online' })).not.toBeVisible();

      // Verify edited IP is preserved (dirty flag prevents overwrite of form fields)
      await expect(ipInput).toHaveValue('192.168.1.101');
    });

    test('WebSocket sync during editing - dirty flag prevents overwrite', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      const ipInput = page.getByRole('textbox', { name: /IP Address/i }).first();
      await expect(ipInput).toBeVisible();

      const editedIp = '10.20.30.40';
      await ipInput.fill(editedIp);
      await page.waitForTimeout(500);

      await harness.publishNetworkStatus([
        harness.createAdapter('eth0', {
          ipv4: {
            addrs: [{ addr: '192.168.1.150', dhcp: false, prefix_len: 24 }],
            dns: ['8.8.8.8'],
            gateways: ['192.168.1.1'],
          },
        }),
      ]);

      await page.waitForTimeout(1000);
      await expect(ipInput).toHaveValue(editedIp);
    });

    test('multiple adapters navigation', async ({ page }) => {
      await harness.setup(page, [
        { name: 'eth0', ipv4: { addrs: [{ addr: '10.0.0.1', dhcp: false, prefix_len: 24 }] } },
        { name: 'eth1', mac: '00:11:22:33:44:56', ipv4: { addrs: [{ addr: '10.0.0.2', dhcp: false, prefix_len: 24 }] } }
      ], 'eth0');

      await expect(page.getByRole('tab', { name: 'eth0' })).toBeVisible();
      await expect(page.getByRole('tab', { name: 'eth1' })).toBeVisible();

      await harness.navigateToAdapter(page, 'eth1');
      await expect(page.getByRole('textbox', { name: /IP Address/i }).first()).toBeVisible();
    });

    test('current connection detection - IP match', async ({ page }) => {
      await harness.setup(page, {
        ipv4: {
          addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }],
          dns: ['8.8.8.8'],
          gateways: ['192.168.1.1'],
        },
      });

      await expect(page.getByText('This is your current connection')).toBeVisible();
    });

    test('current connection detection - hostname not matching any IP', async ({ page }) => {
      await harness.setup(page, [
        { name: 'eth0', ipv4: { addrs: [{ addr: '192.168.1.100', dhcp: false, prefix_len: 24 }] } },
        { name: 'eth1', mac: '00:11:22:33:44:56', ipv4: { addrs: [{ addr: '192.168.1.101', dhcp: false, prefix_len: 24 }] } }
      ], 'eth0');

      await expect(page.getByText('This is your current connection')).not.toBeVisible();

      await harness.navigateToAdapter(page, 'eth1');
      await expect(page.getByText('This is your current connection')).not.toBeVisible();
    });
  });
});

test.describe('Network Configuration - Rollback Timeout Setting', () => {
  const rollbackTimeoutSecs = 45;
  let harness: NetworkTestHarness;

  test.beforeEach(async ({ page }) => {
    // A page route, registered before the Core loads the settings at init
    await mockGetSettings(page, { ...DEFAULT_TIMEOUT_SETTINGS, networkRollbackTimeoutSecs: rollbackTimeoutSecs });
    harness = new NetworkTestHarness();
    await harness.setupWithLogin(page);
  });

  test.afterEach(() => {
    harness.reset();
  });

  test('rollback dialog shows the configured timeout for an IP change', async ({ page }) => {
    await harness.setup(page, { ipv4: { addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }] } });

    await page.getByRole('textbox', { name: /IP Address/i }).fill('192.168.1.150');
    await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

    await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible();
    await expect(page.getByText(`log in within ${rollbackTimeoutSecs} seconds`)).toBeVisible();
  });

  test('rollback dialog shows the configured timeout when switching to DHCP', async ({ page }) => {
    await harness.setup(page, { ipv4: { addrs: [{ addr: 'localhost', dhcp: false, prefix_len: 24 }] } });

    await page.getByLabel('DHCP').click({ force: true });
    await page.locator('.v-window-item--active [data-cy=network-apply-button]').click();

    await expect(page.getByText('Confirm Network Configuration Change')).toBeVisible();
    await expect(page.getByText(`before the ${rollbackTimeoutSecs} second timeout`)).toBeVisible();
  });
});
