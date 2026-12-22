import { test, expect, type Page } from '@playwright/test';
import jwt from 'jsonwebtoken';
import {
  mockConfig,
  mockLoginSuccess,
  mockLoginFailure,
  mockRequireSetPassword,
  mockSetPasswordSuccess,
  mockSetPasswordFailure,
  mockUpdatePasswordSuccess,
  mockUpdatePasswordFailure,
  mockPortalAuth,
  mockTokenRefresh
} from './fixtures/mock-api';
import { fillPasswordFields, mockHealthcheck, setupAndLogin } from './fixtures/test-setup';

// requestTimeoutInSeconds in src/auth/oidc.ts
const OIDC_REQUEST_TIMEOUT_MS = 10_000;

const KEYCLOAK_URL = 'http://localhost:8080';

async function mockOidcDiscovery(page: Page) {
  await page.route('**/.well-known/openid-configuration', async (route) => {
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({
        issuer: KEYCLOAK_URL,
        authorization_endpoint: `${KEYCLOAK_URL}/auth`,
        token_endpoint: `${KEYCLOAK_URL}/token`,
        jwks_uri: `${KEYCLOAK_URL}/certs`,
        response_types_supported: ['code'],
        subject_types_supported: ['public'],
        id_token_signing_alg_values_supported: ['RS256'],
      }),
    });
  });
}

// Matches only the redirect to the authorization endpoint: the discovery request goes to the
// same host.
function waitForAuthorizationRequest(page: Page) {
  return page.waitForRequest((req) => {
    const url = new URL(req.url());
    return url.origin === KEYCLOAK_URL && url.pathname === '/auth';
  });
}

test.describe('Authentication', () => {
  test.beforeEach(async ({ page }) => {
    await mockConfig(page);
    await mockLoginSuccess(page);

    // Mock logout endpoint
    await page.route('**/logout', async (route) => {
        await route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({}),
        });
    });
  });

  test('can login successfully', async ({ page }) => {
    await mockRequireSetPassword(page);
    await page.goto('/');

    // Login
    await page.getByPlaceholder(/enter your password/i).fill('password');
    await page.getByRole('button', { name: /log in/i }).click();

    // Wait for dashboard
    await expect(page.getByText('Common Info')).toBeVisible();
  });

  test('can logout successfully', async ({ page }) => {
    await mockRequireSetPassword(page);
    await page.goto('/');

    // Login
    await page.getByPlaceholder(/enter your password/i).fill('password');
    await page.getByRole('button', { name: /log in/i }).click();

    // Wait for dashboard
    await expect(page.getByText('Common Info')).toBeVisible();

    // Open user menu
    await page.locator('[data-cy="user-menu"]').click();

    // Click logout button
    await page.getByRole('button', { name: /logout/i }).click();

    // Assert redirect to login page
    await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
  });

  test('redirects to set-password if required', async ({ page }) => {
    await mockPortalAuth(page);
    // Mock require-set-password returning true
    await page.route('**/require-set-password', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: 'true',
      });
    });

    await page.goto('/');

    // Should be on set-password page
    await expect(page).toHaveURL(/\/set-password/);
    await expect(page.getByText(/set password/i).first()).toBeVisible();
  });

  test('can set initial password successfully', async ({ page }) => {
    await mockPortalAuth(page);
    // Mock require-set-password returning true
    await page.route('**/require-set-password', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: 'true',
      });
    });
    await mockSetPasswordSuccess(page);

    await page.goto('/');

    // Wait for redirect chain (/ → /login → /set-password) to complete
    await expect(page.getByRole('heading', { name: /set password/i })).toBeVisible();

    // Fill set-password form
    await fillPasswordFields(page, ['new-password', 'new-password']);
    await page.getByRole('button', { name: /set password/i }).click();

    // SetPasswordResponse now authenticates directly (token in response body),
    // so useAuthNavigation redirects to dashboard immediately.
    await expect(page.getByText('Common Info')).toBeVisible({ timeout: 10000 });

    // The Keycloak user is no longer needed once the password is set
    const oidcKeys = await page.evaluate(() =>
      Object.keys(window.localStorage).filter((key) => key.startsWith('oidc.user:')),
    );
    expect(oidcKeys).toEqual([]);
  });

  test('auto-authenticates after setting password via direct navigation', async ({ page }) => {
    // Simulates the real Keycloak flow: after OIDC redirect, the user lands
    // directly on /set-password without going through Login.vue.
    // This means CheckRequiresPasswordSet is never called, so
    // requires_password_set is never set to true in the Core model.
    await mockPortalAuth(page);
    await page.route('**/require-set-password', async (route) => {
      await route.fulfill({ status: 200, contentType: 'application/json', body: 'true' });
    });
    await mockSetPasswordSuccess(page);

    // Navigate directly to /set-password (bypasses Login.vue entirely)
    await page.goto('/set-password');

    await expect(page.getByRole('heading', { name: /set password/i })).toBeVisible();

    // Fill and submit
    await fillPasswordFields(page, ['new-password', 'new-password']);
    await page.getByRole('button', { name: /set password/i }).click();

    // Should auto-authenticate via token in response and redirect to dashboard
    await expect(page.getByText('Common Info')).toBeVisible({ timeout: 10000 });
  });

  test('re-triggers OIDC login when backend session is stale', async ({ page }) => {
    // Simulate: OIDC user exists in localStorage but token/validate fails because
    // the backend session was wiped (e.g. after factory reset). The router guard
    // now detects this before showing the form and redirects to Keycloak.
    await mockPortalAuth(page);
    await page.route('**/require-set-password', async (route) => {
      await route.fulfill({ status: 200, contentType: 'application/json', body: 'true' });
    });
    // Override the 200 mock from mockPortalAuth to simulate a stale session.
    await page.route('**/token/validate', async (route) => {
      await route.fulfill({ status: 401 });
    });

    await mockOidcDiscovery(page);
    const authorizationRequest = waitForAuthorizationRequest(page);

    await page.goto('/set-password');

    await authorizationRequest;
  });

  test('re-triggers OIDC login when session expires during submission', async ({ page }) => {
    // Simulate: OIDC user exists in localStorage (router guard passes)
    // but backend rejects because portal_validated session flag is missing.
    // The frontend should clear the stale OIDC user and redirect to Keycloak.
    await mockPortalAuth(page);
    await page.route('**/set-password', async (route) => {
      if (route.request().method() === 'POST') {
        await route.fulfill({
          status: 401,
          contentType: 'text/plain',
          body: 'portal authentication required',
        });
      } else {
        await route.continue();
      }
    });

    await mockOidcDiscovery(page);

    await page.goto('/set-password');
    await expect(page.getByRole('heading', { name: /set password/i })).toBeVisible();

    const authorizationRequest = waitForAuthorizationRequest(page);

    await fillPasswordFields(page, ['new-password', 'new-password']);
    await page.getByRole('button', { name: /set password/i }).click();

    await authorizationRequest;
  });

  test('shows an inline error when the portal login cannot be opened during submission', async ({ page }) => {
    await mockPortalAuth(page);
    await page.route('**/set-password', async (route) => {
      if (route.request().method() === 'POST') {
        await route.fulfill({
          status: 401,
          contentType: 'text/plain',
          body: 'portal authentication required',
        });
      } else {
        await route.continue();
      }
    });
    await page.route('**/.well-known/openid-configuration', async (route) => {
      await route.abort();
    });

    await page.goto('/set-password');
    await expect(page.getByRole('heading', { name: /set password/i })).toBeVisible();

    await fillPasswordFields(page, ['new-password', 'new-password']);
    await page.getByRole('button', { name: /set password/i }).click();

    await expect(page.getByText(/The portal login cannot be opened/)).toBeVisible();
    await expect(page).toHaveURL(/\/set-password/);
  });

  test('no auth errors on set-password page when WiFi is available', async ({ page }) => {
    await mockPortalAuth(page);
    await page.route('**/require-set-password', async (route) => {
      await route.fulfill({ status: 200, contentType: 'application/json', body: 'true' });
    });

    // WiFi hardware is available — CheckAvailability (unauthenticated) succeeds
    await page.route('**/wifi/available', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ available: true, interfaceName: 'wlan0' }),
      });
    });

    // Authenticated WiFi endpoints should NOT be called before login.
    // If they are, they return 401 which would surface as an error.
    await page.route('**/wifi/status', async (route) => {
      if (route.request().method() === 'GET') {
        await route.fulfill({ status: 401, contentType: 'text/plain', body: 'Not authenticated' });
      } else {
        await route.continue();
      }
    });
    await page.route('**/wifi/networks', async (route) => {
      if (route.request().method() === 'GET') {
        await route.fulfill({ status: 401, contentType: 'text/plain', body: 'Not authenticated' });
      } else {
        await route.continue();
      }
    });

    await page.goto('/');
    await expect(page.getByRole('heading', { name: /set password/i })).toBeVisible();

    // No auth error should be displayed
    await expect(page.getByText(/not authenticated/i)).not.toBeVisible();
  });

  test('can update password successfully', async ({ page }) => {
    await mockRequireSetPassword(page);
    await mockUpdatePasswordSuccess(page);
    await page.goto('/');

    // Login first
    await page.getByPlaceholder(/enter your password/i).fill('password');
    await page.getByRole('button', { name: /log in/i }).click();
    await expect(page.getByText('Common Info')).toBeVisible();

    // Navigate to update-password via user menu
    await page.locator('[data-cy="user-menu"]').click();
    await page.getByRole('button', { name: /change password/i }).click();

    // Fill update-password form
    await expect(page.getByText(/update password/i).first()).toBeVisible();

    await fillPasswordFields(page, ['password', 'new-password', 'new-password']);

    await page.getByRole('button', { name: /set new password/i }).click();

    // The password change ends the session, so the user logs in again
    await expect(page.getByText(/password updated successfully/i)).toBeVisible();
    await expect(page).toHaveURL(/\/login/);
    await expect(page.getByRole('button', { name: /log in/i })).toBeVisible();
  });

  test.describe('set-password route guard', () => {
    test('redirects to /login when password already set and no Keycloak session', async ({ page }) => {
      // Scenario 4: password exists, not authenticated, no Keycloak session.
      // Guard must skip Keycloak entirely and send the user to the normal login page.
      await mockRequireSetPassword(page); // returns false = password already set

      await page.goto('/set-password');

      await expect(page).toHaveURL(/\/login/);
      await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
    });

    test('redirects to /login when password already set even with valid Keycloak session', async ({ page }) => {
      // Scenario 5: password exists, Keycloak session is valid, not authenticated.
      // The presence of a Keycloak token must not allow re-entering the set-password flow.
      await mockPortalAuth(page);         // valid OIDC user in localStorage
      await mockRequireSetPassword(page); // returns false = password already set

      await page.goto('/set-password');

      await expect(page).toHaveURL(/\/login/);
      await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
    });

    test('shows the reason when the backend cannot reach Keycloak', async ({ page }) => {
      await mockPortalAuth(page);
      await page.route('**/require-set-password', async (route) => {
        await route.fulfill({ status: 200, contentType: 'application/json', body: 'true' });
      });
      let validateCalls = 0;
      await page.route('**/token/validate', async (route) => {
        validateCalls++;
        await route.fulfill({
          status: 503,
          contentType: 'text/plain',
          body: 'Keycloak did not answer in time',
        });
      });
      let discoveryRequested = false;
      await page.route('**/.well-known/openid-configuration', async (route) => {
        discoveryRequested = true;
        await route.abort();
      });

      await page.goto('/set-password');

      await expect(page.getByText(
        'The portal login cannot be checked: Keycloak did not answer in time'
      )).toBeVisible();
      await expect(page.getByPlaceholder(/enter your password/i)).not.toBeVisible();
      expect(validateCalls).toBe(1);
      // A new portal login would not help, so the OIDC user stays and Keycloak is not contacted.
      const oidcUser = await page.evaluate(() => localStorage.getItem('oidc.user:http://localhost:8080:omnect-ui'));
      expect(oidcUser).not.toBeNull();
      expect(discoveryRequested).toBe(false);
    });

    test('shows an error when the portal login cannot be opened', async ({ page }) => {
      await page.route('**/require-set-password', async (route) => {
        await route.fulfill({ status: 200, contentType: 'application/json', body: 'true' });
      });
      await page.route('**/.well-known/openid-configuration', async (route) => {
        await route.abort();
      });

      await page.goto('/');

      await expect(page.getByText(/The portal login cannot be opened/)).toBeVisible();
      await expect(page).toHaveURL(/\/login/);
    });

    test('shows an error when Keycloak does not answer the discovery request', async ({ page }) => {
      await page.clock.install();
      await page.route('**/require-set-password', async (route) => {
        await route.fulfill({ status: 200, contentType: 'application/json', body: 'true' });
      });
      // Never answer, so only the request timeout can end the request.
      await page.route('**/.well-known/openid-configuration', () => {});
      const discovery = page.waitForRequest('**/.well-known/openid-configuration');

      await page.goto('/');
      await discovery;
      await page.clock.fastForward(OIDC_REQUEST_TIMEOUT_MS);

      await expect(page.getByText(
        'The portal login cannot be opened: Keycloak did not answer in time'
      )).toBeVisible();
    });

    test('shows the reason when the portal login callback fails', async ({ page }) => {
      let discoveryRequested = false;
      await page.route('**/.well-known/openid-configuration', async (route) => {
        discoveryRequested = true;
        await route.abort();
      });

      // No login was started in this browser, so no stored state matches.
      await page.goto('/auth-callback?code=test-code&state=unknown-state');

      await expect(page.getByText(
        'The portal login failed: No matching state found in storage'
      )).toBeVisible();
      await expect(page.getByText('Loading...')).not.toBeVisible();
      expect(discoveryRequested).toBe(false);
    });

    test('goes to /login when the password was set during the portal login', async ({ page }) => {
      // The guard sees no password, but it is set before the callback validates the token.
      let passwordRequired = true;
      await page.route('**/require-set-password', async (route) => {
        await route.fulfill({ status: 200, contentType: 'application/json', body: String(passwordRequired) });
      });
      await mockOidcDiscovery(page);
      await page.route(`${KEYCLOAK_URL}/auth?*`, async (route) => {
        const url = new URL(route.request().url());
        const callback = new URL(url.searchParams.get('redirect_uri') ?? '');
        callback.searchParams.set('code', 'test-code');
        callback.searchParams.set('state', url.searchParams.get('state') ?? '');
        passwordRequired = false;
        await route.fulfill({
          status: 200,
          contentType: 'text/html',
          body: `<script>location.replace(${JSON.stringify(callback.href)})</script>`,
        });
      });
      await page.route(`${KEYCLOAK_URL}/token`, async (route) => {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          headers: { 'Access-Control-Allow-Origin': '*' },
          body: JSON.stringify({
            access_token: 'mock-access-token',
            id_token: jwt.sign({ sub: 'mock-user-id' }, 'secret'),
            token_type: 'Bearer',
            expires_in: 3600,
          }),
        });
      });
      let validateCalls = 0;
      await page.route('**/token/validate', async (route) => {
        validateCalls++;
        await route.fulfill({ status: 409, contentType: 'text/plain', body: 'password already set' });
      });

      await page.goto('/set-password');

      await expect(page).toHaveURL(/\/login/);
      await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
      await expect(page.getByText(/not authorized|cannot be checked/)).not.toBeVisible();
      expect(validateCalls).toBe(1);
    });

    test('goes to /login when the backend reports a set password during the guard check', async ({ page }) => {
      await mockPortalAuth(page);
      // The guard falls back to the token check when this request fails
      await page.route('**/require-set-password', async (route) => {
        await route.abort();
      });
      await page.route('**/token/validate', async (route) => {
        await route.fulfill({ status: 409, contentType: 'text/plain', body: 'password already set' });
      });
      let discoveryRequested = false;
      await page.route('**/.well-known/openid-configuration', async (route) => {
        discoveryRequested = true;
        await route.abort();
      });

      await page.goto('/set-password');

      await expect(page).toHaveURL(/\/login/);
      await expect(page.getByText(/cannot be checked/)).not.toBeVisible();
      expect(discoveryRequested).toBe(false);
    });

    test('redirects to / when navigating to /set-password while already authenticated', async ({ page }) => {
      // Scenarios 6 & 7: session cookie restores authentication on load.
      // Guard must short-circuit before the Keycloak check and redirect home.
      await mockTokenRefresh(page, 200);  // valid session cookie → isAuthenticated = true
      await mockRequireSetPassword(page);
      await mockHealthcheck(page);

      await page.addInitScript(() => {
        sessionStorage.setItem('factoryResetResultAcked', 'true');
        sessionStorage.setItem('updateValidationAcked', 'true');
      });

      // Pre-seed the session cookie to simulate a user who already logged in during
      // a prior session. mockTokenRefresh validates cookie presence, so this is
      // required for the 200 response to be issued.
      await page.context().addCookies([{
        name: 'omnect-ui-session',
        value: 'mock-session-value',
        domain: 'localhost',
        path: '/',
        httpOnly: true,
        sameSite: 'Strict',
      }]);

      await page.goto('/set-password');

      await expect(page).toHaveURL('/');
    });
  });

  test.describe('route guards', () => {
    const protectedRoutes = ['/', '/network', '/update', '/settings', '/update-password'];

    for (const route of protectedRoutes) {
      test(`redirects to /login when accessing ${route} without authentication`, async ({ page }) => {
        await mockRequireSetPassword(page);
        await mockTokenRefresh(page, 401);

        await page.goto(route);

        await expect(page).toHaveURL(/\/login(\?.*)?$/);
        await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
      });
    }

    test('redirects to /login when accessing invalid route without authentication', async ({ page }) => {
      await mockRequireSetPassword(page);
      await mockTokenRefresh(page, 401);

      await page.goto('/this-route-does-not-exist');

      await expect(page).toHaveURL(/\/login$/);
      await expect(page.getByPlaceholder(/enter your password/i)).toBeVisible();
    });

    test('redirects to / when accessing invalid route as authenticated user', async ({ page }) => {
      await setupAndLogin(page);

      // Register token refresh mock after login so session is restored when the
      // second full navigation reinitialises the Core
      await mockTokenRefresh(page, 200);

      await page.goto('/this-route-does-not-exist');

      await expect(page).toHaveURL(/\/$/);
      await expect(page.getByText('Common Info')).toBeVisible();
    });
  });

  test.describe('inline error display', () => {
    test('shows inline error on login failure without toast', async ({ page }) => {
      await mockRequireSetPassword(page);
      await mockLoginFailure(page);

      await page.goto('/');
      await page.getByPlaceholder(/enter your password/i).fill('wrong-password');
      await page.getByRole('button', { name: /log in/i }).click();

      await expect(page.getByText('invalid credentials')).toBeVisible();
      await expect(page.locator('.v-snackbar--active')).not.toBeVisible();
    });

    test('shows inline error for password mismatch on set-password', async ({ page }) => {
      await mockPortalAuth(page);
      await page.route('**/require-set-password', async (route) => {
        await route.fulfill({ status: 200, contentType: 'application/json', body: 'true' });
      });

      await page.goto('/');
      await expect(page.getByRole('heading', { name: /set password/i })).toBeVisible();

      await fillPasswordFields(page, ['password1', 'password2']);
      await page.getByRole('button', { name: /set password/i }).click();

      await expect(page.getByText('Passwords do not match.')).toBeVisible();
      await expect(page.locator('.v-snackbar--active')).not.toBeVisible();
    });

    test('shows inline error on set-password API failure without toast', async ({ page }) => {
      await mockPortalAuth(page);
      await mockSetPasswordFailure(page);
      await page.route('**/require-set-password', async (route) => {
        await route.fulfill({ status: 200, contentType: 'application/json', body: 'true' });
      });

      await page.goto('/');
      await expect(page.getByRole('heading', { name: /set password/i })).toBeVisible();

      await fillPasswordFields(page, ['new-password', 'new-password']);
      await page.getByRole('button', { name: /set password/i }).click();

      await expect(page.getByText('failed to set password')).toBeVisible();
      await expect(page.locator('.v-snackbar--active')).not.toBeVisible();
    });

    test('shows inline error for password mismatch on update-password', async ({ page }) => {
      await mockRequireSetPassword(page);
      await page.goto('/');

      await page.getByPlaceholder(/enter your password/i).fill('password');
      await page.getByRole('button', { name: /log in/i }).click();
      await expect(page.getByText('Common Info')).toBeVisible();

      await page.locator('[data-cy="user-menu"]').click();
      await page.getByRole('button', { name: /change password/i }).click();
      await expect(page.getByText(/update password/i).first()).toBeVisible();

      await fillPasswordFields(page, ['current', 'new-pass1', 'new-pass2']);
      await page.getByRole('button', { name: /set new password/i }).click();

      await expect(page.getByText('Passwords do not match.')).toBeVisible();
      await expect(page.locator('.v-snackbar--active')).not.toBeVisible();
    });

    test('shows inline error on update-password with wrong current password without toast', async ({ page }) => {
      await mockRequireSetPassword(page);
      await mockUpdatePasswordFailure(page);
      await page.goto('/');

      await page.getByPlaceholder(/enter your password/i).fill('password');
      await page.getByRole('button', { name: /log in/i }).click();
      await expect(page.getByText('Common Info')).toBeVisible();

      await page.locator('[data-cy="user-menu"]').click();
      await page.getByRole('button', { name: /change password/i }).click();
      await expect(page.getByText(/update password/i).first()).toBeVisible();

      await fillPasswordFields(page, ['wrong-current', 'new-password', 'new-password']);
      await page.getByRole('button', { name: /set new password/i }).click();

      await expect(page.getByText('current password is not correct')).toBeVisible();
      await expect(page.locator('.v-snackbar--active')).not.toBeVisible();
    });
  });
});
