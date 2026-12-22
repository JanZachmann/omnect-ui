<script setup lang="ts">
import { type Ref, ref, computed, watch } from "vue"
import { useRoute, useRouter } from "vue-router"
import { useDisplay } from "vuetify"
import BaseSideBar from "./components/BaseSideBar.vue"
import DialogContent from "./components/DialogContent.vue"
import OmnectLogo from "./components/branding/OmnectLogo.vue"
import OverlaySpinner from "./components/feedback/OverlaySpinner.vue"
import UserMenu from "./components/UserMenu.vue"
import { useCore } from "./composables/useCore"
import { isFactoryResetSuccess } from "./composables/core/types"
import { useSnackbar } from "./composables/useSnackbar"
import { useMessageWatchers } from "./composables/useMessageWatchers"

const { snackbarState, showError } = useSnackbar()
const { viewModel, coreLoadError, clearBackgroundError, ackRollback, ackFactoryResetResult, ackUpdateValidation, subscribeToChannels, unsubscribeFromChannels } = useCore()

// Enable automatic message watchers — suppress error toasts on pages that show errors inline
useMessageWatchers({
	suppressErrorToast: () => route.meta.inlineErrors === true
})

// Errors of background work go only to the toast, so they do not end the loading state of an action.
// The Core reports a dropped socket as a background error. One watcher for both values, because
// the error comes in the same update as the change of the connection state. Its toast is out
// of date once the socket is open again.
let connectionLostMessage: string | null = null
watch(
	() => [viewModel.isConnected, viewModel.backgroundErrorMessage] as const,
	([isConnected, message], [wasConnected]) => {
		if (isConnected) {
			if (!wasConnected && snackbarState.snackbar && snackbarState.msg === connectionLostMessage) {
				snackbarState.snackbar = false
			}
			connectionLostMessage = null
		}
		if (message) {
			showError(message)
			if (wasConnected && !isConnected) {
				connectionLostMessage = message
			}
			clearBackgroundError()
		}
	}
)

const { lgAndUp } = useDisplay()
const router = useRouter()
const route = useRoute()
const showSideBar: Ref<boolean> = ref(lgAndUp.value)
const showFactoryResetResultModal: Ref<boolean> = ref(false)
const showUpdateValidationModal: Ref<boolean> = ref(false)

const overlaySpinnerState = computed(() => viewModel.overlaySpinner)

// /ack-rollback needs a session, so the notice waits for login
const showRollbackNotification = computed(
	() => viewModel.isAuthenticated && viewModel.healthcheck?.networkRollbackOccurred === true
)

// Build redirect URL for overlay spinner button
const redirectUrl = computed(() => {
	const networkState = viewModel.networkChangeState

	// Network change: show button for waiting and timeout states (but NOT for DHCP or rollback verification)
	if ((networkState.type === 'waitingForNewIp' || networkState.type === 'newIpTimeout')
		&& 'newIp' in networkState
		&& 'uiPort' in networkState
		&& !('switchingToDhcp' in networkState && networkState.switchingToDhcp)) {
		return `https://${networkState.newIp}:${networkState.uiPort}`
	}

	// Device operations: show button on timeout (same address, for cert re-acceptance)
	if (viewModel.deviceOperationState.type === 'reconnectionFailed') {
		return window.location.href
	}

	return undefined
})

// Countdown label depends on context
const countdownLabel = computed(() => {
	const networkState = viewModel.networkChangeState
	if (networkState.type !== 'idle') {
		return 'Automatic rollback in:'
	}
	const deviceState = viewModel.deviceOperationState
	if (deviceState.type === 'rebooting' || deviceState.type === 'factoryResetting'
		|| deviceState.type === 'updating' || deviceState.type === 'waitingReconnection') {
		return 'Timeout in:'
	}
	return undefined
})

const reloadPage = () => {
	window.location.reload()
}

const toggleSideBar = () => {
	showSideBar.value = !showSideBar.value
}

const updateSidebarVisibility = (visible: boolean) => {
	showSideBar.value = visible
}

const acknowledgeFactoryResetResult = () => {
	// Mark as seen in this session so WebSocket replays don't re-show the modal
	sessionStorage.setItem('factoryResetResultAcked', 'true')
	ackFactoryResetResult()
	showFactoryResetResultModal.value = false
}

const acknowledgeUpdateValidation = () => {
	// Mark as seen in this session so WebSocket replays don't re-show the modal
	sessionStorage.setItem('updateValidationAcked', 'true')
	ackUpdateValidation()
	showUpdateValidationModal.value = false
}

const factoryResetModalSuccess = ref(false)
const factoryResetError = ref<string | null>(null)
const factoryResetContext = ref<string | null>(null)
const factoryResetDataWiped = ref(false)
const factoryResetUnrecognized = ref(false)
const updateValidationIsRollback = ref(false)

// Watch authentication state to redirect to login if session is lost
// This handles the case where the backend restarts (reboot/factory reset) and the session becomes invalid
watch(
	() => viewModel.isAuthenticated,
	async (isAuthenticated) => {
		if (isAuthenticated) {
			subscribeToChannels()
		} else {
			unsubscribeFromChannels()
			if (route.meta.requiresAuth) {
				await router.push("/login")
			}
		}
	},
    { immediate: true }
)

// Watch for factory reset result (arrives via WebSocket after republish).
// Combined watch like the update validation one below: the device-wide ack from the
// healthcheck wins; sessionStorage is the fallback until the first healthcheck arrives.
watch(
	[
		() => viewModel.factoryReset?.result,
		() => viewModel.healthcheck?.factoryResetResultAcked,
	],
	([result, ackedInHealthcheck]) => {
		const notAcked = ackedInHealthcheck !== undefined
			? !ackedInHealthcheck
			: !sessionStorage.getItem('factoryResetResultAcked')
		if (result && result.status !== 'unknown' && notAcked) {
			// Snapshot once so the template is decoupled from the live ViewModel during close animation
			factoryResetError.value = result.error ?? null
			factoryResetContext.value = result.context ?? null
			factoryResetModalSuccess.value = isFactoryResetSuccess(result.status)
			factoryResetDataWiped.value = result.dataWiped
			factoryResetUnrecognized.value = result.status === 'unrecognized'
			showFactoryResetResultModal.value = true
		}
	}
)

// Watch for update validation status (arrives via WebSocket and healthcheck).
// Uses a combined watch so the condition is re-evaluated whenever either changes:
// - status: set by WebSocket history replay on (re-)login
// - ackedInHealthcheck: live Core value, reset to false by reconnection-polling or by the
//   healthcheck after a login — overrides the stale sessionStorage flag in the same SPA session
watch(
	[
		() => viewModel.updateValidationStatus?.status,
		() => viewModel.healthcheck?.updateValidationAcked,
	],
	([status, ackedInHealthcheck]) => {
		// Prefer live Core healthcheck value; fall back to sessionStorage when Core has not
		// yet received a healthcheck response (undefined means no healthcheck fetched yet).
		const notAcked = ackedInHealthcheck !== undefined
			? !ackedInHealthcheck
			: !sessionStorage.getItem('updateValidationAcked')
		if ((status === 'Succeeded' || status === 'Recovered') && notAcked) {
			// Snapshot once so the template is decoupled from the live ViewModel during close animation
			updateValidationIsRollback.value = status === 'Recovered'
			showUpdateValidationModal.value = true
		}
	}
)

// The healthcheck is fetched during Core initialization (initializeCore) and by the Core
// after each login, not here: App.vue mounts before the router guard finishes loading WASM.
</script>

<template>
  <v-app>
    <v-dialog :model-value="viewModel.versionMismatch" max-width="50vw" :no-click-animation="true" persistent fullscreen>
      <DialogContent title="omnect-device-service version mismatch" dialog-type="Error" :show-close="false">
        <div class="flex flex-col gap-2 mb-8">
          {{ viewModel.versionMismatchMessage }}
        </div>
      </DialogContent>
    </v-dialog>
    <v-dialog :model-value="showRollbackNotification" max-width="500" persistent>
      <DialogContent title="Network Settings Rolled Back" dialog-type="Warning" :show-close="false">
        <div class="flex flex-col gap-4 mb-4">
          <p>
            The network settings were rolled back to the previous configuration because the new settings could not be confirmed.
          </p>
          <div class="flex justify-end">
            <v-btn color="primary" @click="ackRollback">OK</v-btn>
          </div>
        </div>
      </DialogContent>
    </v-dialog>
    <v-dialog v-model="showFactoryResetResultModal" max-width="500" persistent>
      <DialogContent
        :title="factoryResetModalSuccess ? 'Factory Reset Completed' : 'Factory Reset Failed'"
        :dialog-type="factoryResetModalSuccess ? 'Success' : 'Error'"
        :show-close="false">
        <div class="flex flex-col gap-4 mb-4">
          <template v-if="factoryResetModalSuccess">
            <p>The factory reset completed successfully.</p>
            <p v-if="factoryResetContext">{{ factoryResetContext }}</p>
          </template>
          <template v-else>
            <p v-if="factoryResetUnrecognized">The device reported an unknown result.</p>
            <p v-if="factoryResetError">{{ factoryResetError }}</p>
            <p v-if="factoryResetContext">{{ factoryResetContext }}</p>
            <p v-if="factoryResetDataWiped" data-testid="factory-reset-data-wiped">
              Data on the device was already changed when the reset failed. Preserved data may
              be lost.
            </p>
          </template>
          <div class="flex justify-end">
            <v-btn color="primary" @click="acknowledgeFactoryResetResult">OK</v-btn>
          </div>
        </div>
      </DialogContent>
    </v-dialog>
    <v-dialog v-model="showUpdateValidationModal" max-width="500" persistent>
      <DialogContent
        :title="updateValidationIsRollback ? 'Update Rolled Back' : 'Update Succeeded'"
        :dialog-type="updateValidationIsRollback ? 'Warning' : 'Success'"
        :show-close="false">
        <div class="flex flex-col gap-4 mb-4">
          <template v-if="!updateValidationIsRollback">
            <p>The firmware update was applied and validated successfully.</p>
          </template>
          <template v-else>
            <p>The firmware update could not be validated. The previous version has been restored.</p>
          </template>
          <div class="flex justify-end">
            <v-btn color="primary" @click="acknowledgeUpdateValidation">OK</v-btn>
          </div>
        </div>
      </DialogContent>
    </v-dialog>
    <v-app-bar flat :style="{ borderBottomWidth: '1px', borderColor: '#677680' }">
      <template #prepend>
        <v-icon class="hidden-lg-and-up mr-4 cursor-pointer text-primary" @click.stop="toggleSideBar">mdi-menu</v-icon>
        <OmnectLogo class="h-12"></OmnectLogo>
      </template>
      <template v-if="route.meta.showMenu" #append>
        <div class="flex gap-x-4 mr-4 items-center">
          <UserMenu />
        </div>
      </template>
    </v-app-bar>
    <BaseSideBar v-if="route.meta.showMenu" :showSideBar="showSideBar"
      @drawerVisibiltyChanged="updateSidebarVisibility">
    </BaseSideBar>
    <v-main>
      <v-sheet v-if="coreLoadError" :border="true" rounded class="ma-4 pa-4" data-testid="core-load-error">
        <div class="text-headline-large text-secondary border-b pb-2 mb-4">The UI could not be loaded</div>
        <p>{{ coreLoadError }}</p>
        <v-btn variant="flat" color="primary" class="mt-4" @click="reloadPage">Reload</v-btn>
      </v-sheet>
      <RouterView v-else></RouterView>
      <v-snackbar v-model="snackbarState.snackbar" :color="snackbarState.color" :timeout="snackbarState.timeout">
        {{ snackbarState.msg }}
        <template #actions>
          <v-btn icon=" mdi-close" @click="snackbarState.snackbar = false"></v-btn>
        </template>
      </v-snackbar>
      <OverlaySpinner :overlay="overlaySpinnerState.overlay" :title="overlaySpinnerState.title"
        :text="overlaySpinnerState.text || undefined" :timed-out="overlaySpinnerState.timedOut"
        :progress="overlaySpinnerState.progress || undefined"
        :countdown-seconds="overlaySpinnerState.countdownSeconds || undefined"
        :countdown-label="countdownLabel"
        :redirect-url="redirectUrl" />
    </v-main>
  </v-app>
</template>

<style>
:root {
  --color-primary: #677680;
  --color-background: #f4f5f7;
  --color-header: #dee2e6;
  --color-primary-rgb: 103, 118, 128;
  --color-secondary: #0094b1;
  --color-grey-30: #afb1b3;
  --color-grey-10: #e1e4e6;
  --color-grey-5: #f2f2f2;
  --color-white-dimmed: #d9d9d9;
  --color-notification-success-fill: #6ca425;
  --color-notification-setup-fill: #de5c14;
  --color-notification-setup-text: #f2d3c2;
  --color-notification-update-fill: #008a96;
  --color-notification-update-text: #c2eef2;
  --color-notification-general-fill: #388bc7;
  --color-notification-common-fill: #005d86;
  --color-notification-general-text: #c2e4f2;
  --color-notification-cancelled-fill: #ffb100;
  --color-notification-pending-fill: #bd5ec0;
  --color-text-primary: #292f33;
  --color-fail: #b3101d;
  font-size: 16px;
}

body {
  color: var(--color-text-primary);
  border-color: var(--color-grey-30);
}

p,
ul,
ol,
pre {
  margin: '1em 0';
  line-height: 1.75;
}

blockquote {
  margin: '1em 0';
  padding-left: '1em';
  font-style: 'italic';
  border-left: '.25em solid var(--un-prose-borders)';
}

img,
video {
  max-width: 100%;
}

figure,
picture {
  margin: 1em 0;
}

figcaption {
  color: var(--un-prose-captions);
  font-size: .875em;
}

table {
  margin: 1em 0;
  border-collapse: collapse;
  overflow-x: auto;
}

td,
th {
  padding: .625em 1em;
}

th {
  font-weight: 600;
}

abbr {
  cursor: help;
}

kbd {
  color: var(--un-prose-code);
  border: 1px solid;
  padding: .25rem .5rem;
  font-size: .875em;
  border-radius: .25rem;
}

details {
  margin: 1em 0;
  padding: 1.25rem 1.5rem;
  background: var(--un-prose-bg-soft);
}

summary {
  cursor: pointer;
  font-weight: 600;
}

.v-data-table-header__content {
  font-weight: 600;
}

.v-table__wrapper {
  overflow: visible !important;
}

.white_30 {
  background-color: rgb(255 255 255 / 0.3)
}
</style>
