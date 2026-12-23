import { test, expect, type Page } from '@playwright/test';
import { closeWebsockets, publishToWebsocket, refuseWebsocketUpgrade } from './fixtures/websocket';
import { setupAndLogin } from './fixtures/test-setup';

const CONNECTION_LOST = 'Connection to the device lost';
// Close code of the backend when the signing key changed
const SESSION_ENDED_CLOSE_CODE = 1008;
// Long enough for several reconnect attempts with the short delay of the E2E build
const RECONNECT_ATTEMPTS_WAIT_MS = 2000;

function systemInfo(hostname: string) {
  return {
    os: { name: 'Omnect OS', version: '1.2.3' },
    azure_sdk_version: '0.1.0',
    omnect_device_service_version: '4.5.6',
    boot_time: new Date().toISOString(),
    hostname,
  };
}

async function mockSessionCheck(page: Page, status: number) {
  await page.route('**/session', (route) => route.fulfill({ status }));
}

function countWebsocketAttempts(page: Page) {
  const counter = { attempts: 0 };
  page.on('websocket', () => {
    counter.attempts++;
  });
  return counter;
}

test.describe('WebSocket reconnect', () => {
  test.afterEach(async () => {
    await refuseWebsocketUpgrade(false);
  });

  test('gets live updates again after the connection drops', async ({ page }) => {
    await mockSessionCheck(page, 204);
    let republishCount = 0;
    await page.route('**/republish', (route) => {
      republishCount++;
      return route.fulfill({ status: 200 });
    });
    await setupAndLogin(page);
    await expect.poll(() => republishCount).toBe(1);

    await closeWebsockets();

    await expect(page.getByText(CONNECTION_LOST)).toBeVisible();
    // ODS sends its state again, because the updates sent while the socket was closed are lost
    await expect.poll(() => republishCount).toBe(2);
    await expect(page.getByText(CONNECTION_LOST)).toBeHidden();
    await publishToWebsocket('SystemInfoV1', systemInfo('reconnected-device'));
    await expect(page.getByText('reconnected-device')).toBeVisible();
  });

  test('keeps trying while the session is valid', async ({ page }) => {
    await mockSessionCheck(page, 204);
    await setupAndLogin(page);
    const counter = countWebsocketAttempts(page);

    await refuseWebsocketUpgrade(true);
    await closeWebsockets();

    await expect(page.getByText(CONNECTION_LOST)).toBeVisible();
    await expect.poll(() => counter.attempts).toBeGreaterThan(1);
    await expect(page.getByText('Common Info')).toBeVisible();

    await refuseWebsocketUpgrade(false);
    await expect(page.getByText(CONNECTION_LOST)).toBeHidden();
    await publishToWebsocket('SystemInfoV1', systemInfo('reconnected-device'));
    await expect(page.getByText('reconnected-device')).toBeVisible();
  });

  test('ends the session and stops trying when the session has ended', async ({ page }) => {
    await mockSessionCheck(page, 401);
    await setupAndLogin(page);
    const counter = countWebsocketAttempts(page);

    await refuseWebsocketUpgrade(true);
    await closeWebsockets();

    await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
    await expect(page.getByText('Session expired. Please log in again.')).toBeVisible();
    const attemptsAfterLogout = counter.attempts;
    await page.waitForTimeout(RECONNECT_ATTEMPTS_WAIT_MS);
    expect(counter.attempts).toBe(attemptsAfterLogout);
  });

  test('a session ended in another browser goes to the login page without a lost connection', async ({ page }) => {
    await mockSessionCheck(page, 401);
    // The session message replaces the toast, so record whether the other one was shown before
    await page.addInitScript((text) => {
      new MutationObserver(() => {
        if (document.body?.textContent?.includes(text)) {
          (window as unknown as { connectionLostShown: boolean }).connectionLostShown = true;
        }
      }).observe(document, { childList: true, subtree: true, characterData: true });
    }, CONNECTION_LOST);
    await setupAndLogin(page);

    await refuseWebsocketUpgrade(true);
    await closeWebsockets(SESSION_ENDED_CLOSE_CODE);

    await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
    await expect(page.getByText('Session expired. Please log in again.')).toBeVisible();
    expect(await page.evaluate(() => (window as unknown as { connectionLostShown?: boolean }).connectionLostShown)).toBeUndefined();
  });

  test('a logout does not report a lost connection', async ({ page }) => {
    let sessionChecks = 0;
    await page.route('**/session', (route) => {
      sessionChecks++;
      return route.fulfill({ status: 204 });
    });
    let republishCount = 0;
    await page.route('**/republish', (route) => {
      republishCount++;
      return route.fulfill({ status: 200 });
    });
    await page.route('**/logout', (route) => route.fulfill({ status: 200 }));
    await setupAndLogin(page);
    // The socket is open
    await expect.poll(() => republishCount).toBe(1);

    await page.locator('[data-cy="user-menu"]').click();
    await page.getByRole('button', { name: /logout/i }).click();

    await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
    await page.waitForTimeout(RECONNECT_ATTEMPTS_WAIT_MS);
    await expect(page.getByText(CONNECTION_LOST)).toHaveCount(0);
    expect(sessionChecks).toBe(0);
  });
});
