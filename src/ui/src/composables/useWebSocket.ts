import { type Ref, ref } from "vue"
import { webSocketChannelToString, type WebSocketChannel } from "./core/types"
import { useEventHook } from "./useEventHook"

// The socket is opened again while a session exists; the upgrade itself is authenticated by the session cookie
let globalAuthTokenRef: Ref<string | null> | undefined

// The E2E build sets a short delay so the reconnect tests stay fast
const RECONNECT_BASE_DELAY_MS = Number(import.meta.env.VITE_WS_RECONNECT_BASE_DELAY_MS) || 1000
const RECONNECT_MAX_DELAY_MS = 30000

const ws: Ref<WebSocket | undefined> = ref(undefined)
const openedEvent = useEventHook()
const closedEvent = useEventHook<[number]>()
const errorEvent = useEventHook()

let reconnectTimer: ReturnType<typeof setTimeout> | undefined
let reconnectDelayMs = RECONNECT_BASE_DELAY_MS

const subscriptions = new Map<string, Array<(data: any) => void>>()

const hasSession = () => !!globalAuthTokenRef?.value

function cancelReconnect() {
	clearTimeout(reconnectTimer)
	reconnectTimer = undefined
}

function scheduleReconnect() {
	if (reconnectTimer || !hasSession()) {
		return
	}
	const delay = reconnectDelayMs
	reconnectDelayMs = Math.min(reconnectDelayMs * 2, RECONNECT_MAX_DELAY_MS)
	console.debug(`[WebSocket] reconnecting in ${delay} ms`)
	reconnectTimer = setTimeout(() => {
		reconnectTimer = undefined
		// The session can end while the timer runs
		if (hasSession()) {
			initializeWebSocket()
		}
	}, delay)
}

function initializeWebSocket() {
	if (ws.value && ws.value.readyState !== WebSocket.CLOSED) {
		return
	}

	if (!globalAuthTokenRef) {
		console.error("WebSocket initialization error: authTokenRef not set. Call setAuthToken first.")
		return
	}

	cancelReconnect()

	const protocol = window.location.protocol === "https:" ? "wss:" : "ws:"
	const ws_url = `${protocol}//${window.location.host}/ws`

	const socket = new WebSocket(ws_url)
	ws.value = socket

	// After disconnect() the socket is no longer the current one, and its late events are ignored
	socket.onopen = () => {
		if (ws.value !== socket) return
		reconnectDelayMs = RECONNECT_BASE_DELAY_MS
		console.debug(`[WebSocket] connected to ${ws_url}`)
		openedEvent.trigger()
	}

	socket.onclose = (event) => {
		if (ws.value !== socket) return
		console.debug(`[WebSocket] disconnected: ${event.code}, ${event.reason}`)
		ws.value = undefined
		closedEvent.trigger(event.code)
		scheduleReconnect()
	}

	socket.onerror = (error) => {
		if (ws.value !== socket) return
		console.error("[WebSocket] error:", error)
		errorEvent.trigger()
	}

	socket.onmessage = (event) => {
		try {
			const payload = JSON.parse(event.data)
			if (payload && payload.channel && payload.data) {
				const callbacks = subscriptions.get(payload.channel)
				if (callbacks) {
					for (const cb of callbacks) {
						cb(payload.data)
					}
				}
			}
		} catch (e) {
			console.error("[WebSocket] failed to parse message", e)
		}
	}
}

// A close started here comes with the end of the session and is not reported, because a session
// check would race the logout. The Core clears its connection state on UnsubscribeFromChannels.
function disconnect() {
	cancelReconnect()
	reconnectDelayMs = RECONNECT_BASE_DELAY_MS
	subscriptions.clear()
	const socket = ws.value
	if (socket) {
		ws.value = undefined
		socket.close()
	}
}

export function useWebSocket() {
	const setAuthToken = (tokenRef: Ref<string | null>) => {
		globalAuthTokenRef = tokenRef
	}

	const subscribe = async <T>(callback: (data: T) => void, channel: WebSocketChannel | string) => {
		const channelName = typeof channel === 'string' ? channel : webSocketChannelToString(channel)
		const subs = subscriptions.get(channelName) || []
		subs.push(callback)
		subscriptions.set(channelName, subs)
	}

	const unsubscribeAll = () => {
		subscriptions.clear()
	}

	return {
		subscribe,
		unsubscribeAll,
		initializeWebSocket,
		disconnect,
		onOpened: openedEvent.on,
		onClosed: closedEvent.on,
		onError: errorEvent.on,
		setAuthToken,
	}
}
