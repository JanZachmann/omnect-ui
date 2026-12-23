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

async function postToMockServer(path: string, data?: unknown) {
  const context = await request.newContext({
    ignoreHTTPSErrors: true,
  });
  const response = await context.post(`${MOCK_SERVER_URL}${path}`, { data });

  if (!response.ok()) {
    throw new Error(`WebSocket ${path} failed: ${response.status()} ${response.statusText()}`);
  }
}

/** Close all open WebSocket connections, as a lost connection does, or with the given close code. */
export async function closeWebsockets(code?: number) {
  await postToMockServer('/close', code === undefined ? undefined : { code });
}

/** Make the mock server refuse (or accept again) the WebSocket upgrade, as the backend does for an ended session. */
export async function refuseWebsocketUpgrade(refuse: boolean) {
  await postToMockServer('/refuse', { refuse });
}
