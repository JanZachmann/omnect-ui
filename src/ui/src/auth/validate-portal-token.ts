import { ErrorTimeout } from "oidc-client-ts"
import { getUser, removeUser } from "./auth-service"

export type PortalTokenResult =
	| { status: "valid" }
	| { status: "invalid" }
	| { status: "passwordSet" }
	| { status: "unreachable"; reason: string }

/**
 * Validates the OIDC portal token against the backend.
 *
 * On success, the backend sets the `portal_validated` session flag. Once a
 * password exists, the backend answers 409 and validates nothing.
 * Only a rejected token (401) clears the OIDC user from localStorage. Any other
 * failure keeps it, because a new portal login would not help.
 */
export async function validatePortalToken(): Promise<PortalTokenResult> {
	const user = await getUser()
	if (!user || user.expired) {
		return { status: "invalid" }
	}
	try {
		const res = await fetch("/token/validate", {
			method: "POST",
			headers: { "Content-Type": "text/plain" },
			body: user.access_token,
		})
		if (res.status === 401) {
			await removeUser()
			return { status: "invalid" }
		}
		if (res.status === 409) {
			return { status: "passwordSet" }
		}
		if (!res.ok) {
			const body = await res.text().catch(() => "")
			return { status: "unreachable", reason: body || `HTTP ${res.status}` }
		}
		return { status: "valid" }
	} catch (e) {
		return { status: "unreachable", reason: errorText(e) }
	}
}

export function portalUnreachableMessage(reason: string): string {
	return `The portal login cannot be checked: ${reason}`
}

export function portalLoginFailedMessage(e: unknown): string {
	return `The portal login cannot be opened: ${errorText(e)}`
}

export function portalCallbackFailedMessage(e: unknown): string {
	return `The portal login failed: ${errorText(e)}`
}

function errorText(e: unknown): string {
	if (e instanceof ErrorTimeout) return "Keycloak did not answer in time"
	return e instanceof Error ? e.message : String(e)
}
