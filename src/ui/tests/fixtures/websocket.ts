import { APIRequestContext, request } from '@playwright/test';

const MOCK_SERVER_URL = 'https://localhost:8000/api/internal';

export async function publishToWebsocket(channel: string, data: any) {
  const context = await request.newContext({
    ignoreHTTPSErrors: true,
  });
  const response = await context.post(`${MOCK_SERVER_URL}/publish`, {
    headers: {
      'Content-Type': 'application/json',
    },
    data: {
      channel,
      data,
    },
  });

  if (!response.ok()) {
    console.error(`Failed to publish to WebSocket: ${response.status()} ${response.statusText()}`);
    console.error(await response.text());
    throw new Error('WebSocket publish failed');
  }
}

/**
 * Clear the last message of each channel, which the mock server sends to every new
 * WebSocket connection. Without this, a message of an earlier test reaches the next one.
 */
export async function resetWebsocket() {
  const context = await request.newContext({
    ignoreHTTPSErrors: true,
  });
  const response = await context.post(`${MOCK_SERVER_URL}/reset`);

  if (!response.ok()) {
    throw new Error(`WebSocket reset failed: ${response.status()} ${response.statusText()}`);
  }
}
