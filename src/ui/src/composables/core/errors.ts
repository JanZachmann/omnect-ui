import { useSnackbar } from '../useSnackbar'

/**
 * Report a failure in the bridge to the Core. The Core may have lost the
 * request, so only a reload brings the UI back into a known state.
 */
export function reportInternalError(context: string, error: unknown): void {
	console.error(`${context}:`, error)
	useSnackbar().showError(`Internal error in the UI: ${error}. Reload the page.`)
}
