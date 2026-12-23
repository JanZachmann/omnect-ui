/**
 * Vue composable for integrating with Crux Core
 *
 * This composable provides the bridge between the Vue UI shell and the
 * Crux Core (Rust compiled to WASM). It handles:
 * - Sending events to the core
 * - Processing effects from the core
 * - Providing reactive access to the view model
 *
 * The generated types from shared_types provide serialization/deserialization
 * for bincode FFI communication with the WASM module.
 */

import { readonly, type DeepReadonly } from 'vue'

// Import state
import {
	viewModel,
	isInitialized,
	coreLoadError,
	isSubscribed,
	authToken,
	wasmModule,
	initializationPromise,
	websocketInstance,
	setWasmModule,
	setInitializationPromise,
} from './state'

// Import effects processing
import { processEffects } from './effects'

import { reportInternalError } from './errors'

// Import WebSocket
import { setEventSender as setWebSocketEventSender } from './websocket'

// Import sync
import { setEventSender as setSyncEventSender } from './sync'

// Import serialization
import { BincodeSerializer } from '../../../../shared_types/generated/typescript/bincode/mod'

// Import event types
import type { Event } from '../../../../shared_types/generated/typescript/types/shared_types'
import {
	EventVariantInitialize,
	EventVariantAuth,
	EventVariantDevice,
	EventVariantWebSocket,
	EventVariantUi,
	EventVariantWifi,
	AuthEventVariantLogin,
	AuthEventVariantLogout,
	AuthEventVariantSetPassword,
	AuthEventVariantUpdatePassword,
	AuthEventVariantCheckRequiresPasswordSet,
	AuthEventVariantRestoreSession,
	DeviceEventVariantReboot,
	DeviceEventVariantFactoryResetRequest,
	DeviceEventVariantSetNetworkConfig,
	DeviceEventVariantLoadUpdate,
	DeviceEventVariantRunUpdate,
	DeviceEventVariantNetworkFormStartEdit,
	DeviceEventVariantNetworkFormUpdate,
	DeviceEventVariantNetworkFormReset,
	DeviceEventVariantFetchInitialHealthcheck,
	DeviceEventVariantAckRollback,
	DeviceEventVariantAckFactoryResetResult,
	DeviceEventVariantAckUpdateValidation,
	WebSocketEventVariantSubscribeToChannels,
	WebSocketEventVariantUnsubscribeFromChannels,
	WebSocketEventVariantOpened,
	WebSocketEventVariantClosed,
	WebSocketEventVariantError,
	UiEventVariantClearError,
	UiEventVariantClearBackgroundError,
	UiEventVariantClearSuccess,
	UiEventVariantSetBrowserHostname,
	UiEventVariantSaveSettings,
	TimeoutSettings,
	WifiEventVariantScan,
	WifiEventVariantConnect,
	WifiEventVariantDisconnect,
	WifiEventVariantGetStatus,
	WifiEventVariantGetSavedNetworks,
	WifiEventVariantForgetNetwork,
} from '../../../../shared_types/generated/typescript/types/shared_types'

// Re-export types for external use
export type {
	ViewModel,
	DeviceOperationStateType,
	NetworkChangeStateType,
	NetworkFormStateType,
	NetworkFormDataType,
	OverlaySpinnerStateType,
	FactoryResetStatusString,
	WifiStateType,
	WifiNetworkType,
	WifiSavedNetworkType,
	WifiConnectionStatusType,
	WifiScanStateType,
	WifiConnectionStateType,
	TimeoutSettingsType,
	SystemInfo,
	NetworkStatus,
	OnlineStatus,
	FactoryReset,
	UpdateValidationStatus,
	Timeouts,
	HealthcheckInfo,
	Event,
	Effect,
	CoreViewModel,
	UpdateManifest,
	NetworkFormData,
	DeviceNetwork,
} from './types'

export { NetworkConfigRequest } from './types'

// ============================================================================
// Event Serialization
// ============================================================================

/**
 * Serialize an Event to bincode bytes for sending to WASM Core
 */
function serializeEvent(event: Event): Uint8Array {
	const serializer = new BincodeSerializer()
	event.serialize(serializer)
	return serializer.getBytes()
}

// ============================================================================
// Core Communication
// ============================================================================

/**
 * Send an event to the Crux Core
 *
 * This serializes the event, sends it to the WASM core, and processes
 * any resulting effects.
 */
async function sendEventToCore(event: Event): Promise<void> {
	if (!isInitialized.value || !wasmModule.value) {
		console.warn('Core not initialized, cannot send event')
		return
	}

	try {
		// Serialize the event using bincode
		const eventBytes = serializeEvent(event)

		// Call process_event() on the WASM module
		const effectsBytes = wasmModule.value.process_event(eventBytes) as Uint8Array

		// Process the resulting effects
		await processEffects(effectsBytes)
	} catch (error) {
		reportInternalError('Failed to send event to core', error)
	}
}

// Wire up event sender callbacks to break circular dependencies
setWebSocketEventSender(sendEventToCore)
setSyncEventSender(sendEventToCore)

// The Core owns the connection state; the shell reports each change of the socket.
// On every open, also after a reconnect, ODS republishes its state, because the socket
// has no history and the updates sent while it was closed are lost.
websocketInstance.onOpened(() => {
	sendEventToCore(new EventVariantWebSocket(new WebSocketEventVariantOpened()))
	fetch('/republish', { method: 'POST' }).catch((e) => console.error('[useCore] Failed to trigger republish:', e))
})
websocketInstance.onClosed((code: number) => {
	sendEventToCore(new EventVariantWebSocket(new WebSocketEventVariantClosed(code)))
})
websocketInstance.onError(() => {
	sendEventToCore(new EventVariantWebSocket(new WebSocketEventVariantError()))
})

// ============================================================================
// Initialization
// ============================================================================

/**
 * Initialize the Crux Core
 *
 * This loads the WASM module and sets up the core state.
 * Uses a promise-based guard to prevent both race conditions and premature event sending.
 */
async function initializeCore(): Promise<void> {
	// If initialization is already in progress or complete, wait for/return that promise
	if (initializationPromise) {
		return initializationPromise
	}

	// Create and store the initialization promise
	const promise = (async () => {
		console.log('Initializing Crux Core...')

		try {
			// Dynamically import the WASM module
			const wasm = await import('../../core/pkg/omnect_ui_core')
			await wasm.default()
			setWasmModule(wasm)

			console.log('Crux Core WASM module loaded successfully')

			// Only set initialized flag after WASM is fully loaded
			isInitialized.value = true

			// Attempt to restore session from server-side cookie before sending Initialize.
			// The /token/refresh endpoint verifies the existing session cookie and issues a
			// fresh JWT, avoiding a forced re-login on every page refresh.
			// The content-type guard prevents accidentally treating SPA-fallback HTML (served
			// by Vite for unmatched routes) as a valid token.
			let sessionRestored = false
			try {
				const refreshRes = await fetch('token/refresh', { credentials: 'include' })
				if (refreshRes.ok && refreshRes.headers.get('content-type')?.startsWith('text/plain')) {
					const token = await refreshRes.text()
					await sendEventToCore(new EventVariantAuth(new AuthEventVariantRestoreSession(token)))
					sessionRestored = true
				}
			} catch {
				// Network error during restore — proceed without session; user will be prompted to log in.
			}

			// Send initial event
			await sendEventToCore(new EventVariantInitialize())

			// Send browser hostname for network connection detection
			const hostname = window.location.hostname
			await sendEventToCore(new EventVariantUi(new UiEventVariantSetBrowserHostname(hostname)))

			// Without a session the login page still needs the healthcheck (version mismatch).
			// A restored session fetches it in the Core.
			if (!sessionRestored) {
				await sendEventToCore(new EventVariantDevice(new DeviceEventVariantFetchInitialHealthcheck()))
			}

			// Expose for E2E tests to spoof hostname
			;(window as any).setBrowserHostname = (h: string) => {
				console.log(`[useCore] Spoofing browser hostname: ${h}`)
				return sendEventToCore(new EventVariantUi(new UiEventVariantSetBrowserHostname(h)))
			}
		} catch (error) {
			console.error('Failed to load Crux Core WASM module:', error)
			coreLoadError.value = String(error)
			// Set initialized flag even on error to prevent retry loops
			isInitialized.value = true
		}
	})()

	setInitializationPromise(promise)
	return promise
}

// ============================================================================
// Public API
// ============================================================================

/**
 * Vue composable for Crux Core integration
 *
 * Provides the main interface for Vue components to interact with the Rust
 * Crux Core compiled to WASM.
 *
 * @example
 * ```typescript
 * const { viewModel, sendEvent, initialize } = useCore()
 *
 * onMounted(async () => {
 *   await initialize()
 * })
 *
 * // Access reactive view model
 * const isOnline = computed(() => viewModel.onlineStatus?.iothub ?? false)
 *
 * // Send events using convenience methods
 * login('password')
 * reboot()
 * ```
 */
export function useCore() {
	return {
		// Provide readonly access to the view model
		viewModel: readonly(viewModel) as DeepReadonly<typeof viewModel>,

		// Event sending (using Event type from shared_types)
		sendEvent: sendEventToCore,
		// Provide authToken for direct use
		authToken: readonly(authToken),

		// Initialization
		initialize: initializeCore,
		isInitialized: readonly(isInitialized),
		coreLoadError: readonly(coreLoadError),

		// Convenience methods for common events
		login: (password: string) => sendEventToCore(new EventVariantAuth(new AuthEventVariantLogin(password))),
		logout: () => sendEventToCore(new EventVariantAuth(new AuthEventVariantLogout())),
		setPassword: (password: string) =>
			sendEventToCore(new EventVariantAuth(new AuthEventVariantSetPassword(password))),
		updatePassword: (currentPassword: string, password: string) =>
			sendEventToCore(new EventVariantAuth(new AuthEventVariantUpdatePassword(currentPassword, password))),
		checkRequiresPasswordSet: () =>
			sendEventToCore(new EventVariantAuth(new AuthEventVariantCheckRequiresPasswordSet())),
		reboot: () => sendEventToCore(new EventVariantDevice(new DeviceEventVariantReboot())),
		factoryReset: (mode: string, preserve: string[]) =>
			sendEventToCore(new EventVariantDevice(new DeviceEventVariantFactoryResetRequest(mode, preserve))),
		setNetworkConfig: (config: string) =>
			sendEventToCore(new EventVariantDevice(new DeviceEventVariantSetNetworkConfig(config))),
		loadUpdate: (filePath: string) =>
			sendEventToCore(new EventVariantDevice(new DeviceEventVariantLoadUpdate(filePath))),
		runUpdate: (validateIothub: boolean) =>
			sendEventToCore(new EventVariantDevice(new DeviceEventVariantRunUpdate(validateIothub))),
		subscribeToChannels: () => {
			if (isSubscribed.value) {
				return
			}
			if (!authToken.value) {
				console.warn('[useCore] Skipping subscription: no auth token')
				return
			}
			isSubscribed.value = true
			sendEventToCore(new EventVariantWebSocket(new WebSocketEventVariantSubscribeToChannels()))
		},
		unsubscribeFromChannels: () => {
			isSubscribed.value = false
			sendEventToCore(new EventVariantWebSocket(new WebSocketEventVariantUnsubscribeFromChannels()))
		},
		clearError: () => sendEventToCore(new EventVariantUi(new UiEventVariantClearError())),
		clearBackgroundError: () => sendEventToCore(new EventVariantUi(new UiEventVariantClearBackgroundError())),
		clearSuccess: () => sendEventToCore(new EventVariantUi(new UiEventVariantClearSuccess())),

		// Network form state management
		networkFormStartEdit: (adapterName: string) =>
			sendEventToCore(new EventVariantDevice(new DeviceEventVariantNetworkFormStartEdit(adapterName))),
		networkFormUpdate: (formDataJson: string) =>
			sendEventToCore(new EventVariantDevice(new DeviceEventVariantNetworkFormUpdate(formDataJson))),
		networkFormReset: (adapterName: string) =>
			sendEventToCore(new EventVariantDevice(new DeviceEventVariantNetworkFormReset(adapterName))),
		fetchInitialHealthcheck: () =>
			sendEventToCore(new EventVariantDevice(new DeviceEventVariantFetchInitialHealthcheck())),
		ackRollback: () =>
			sendEventToCore(new EventVariantDevice(new DeviceEventVariantAckRollback())),
		ackFactoryResetResult: () =>
			sendEventToCore(new EventVariantDevice(new DeviceEventVariantAckFactoryResetResult())),
		ackUpdateValidation: () =>
			sendEventToCore(new EventVariantDevice(new DeviceEventVariantAckUpdateValidation())),

		// Settings management
		saveSettings: (settings: { rebootTimeoutSecs: number; factoryResetTimeoutSecs: number; firmwareUpdateTimeoutSecs: number; networkRollbackTimeoutSecs: number }) =>
			sendEventToCore(new EventVariantUi(new UiEventVariantSaveSettings(
				new TimeoutSettings(settings.rebootTimeoutSecs, settings.factoryResetTimeoutSecs, settings.firmwareUpdateTimeoutSecs, settings.networkRollbackTimeoutSecs)
			))),

		// WiFi management
		wifiScan: () => sendEventToCore(new EventVariantWifi(new WifiEventVariantScan())),
		wifiConnect: (ssid: string, password: string) =>
			sendEventToCore(new EventVariantWifi(new WifiEventVariantConnect(ssid, password))),
		wifiDisconnect: () => sendEventToCore(new EventVariantWifi(new WifiEventVariantDisconnect())),
		wifiGetStatus: () => sendEventToCore(new EventVariantWifi(new WifiEventVariantGetStatus())),
		wifiGetSavedNetworks: () =>
			sendEventToCore(new EventVariantWifi(new WifiEventVariantGetSavedNetworks())),
		wifiForgetNetwork: (ssid: string) =>
			sendEventToCore(new EventVariantWifi(new WifiEventVariantForgetNetwork(ssid))),
	}
}
