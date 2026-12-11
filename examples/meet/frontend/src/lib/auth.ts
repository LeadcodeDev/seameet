const TOKEN_KEY = 'seameet-auth-token'

/**
 * Returns the bearer credential the frontend will send to seameet (in the
 * `Authorization` header on `POST /rooms/:room_id/participants`, and as
 * the `token` field of the WebSocket `Join` payload).
 *
 * INTEGRATORS: replace this body with a call to your IAM. Typical patterns:
 *
 *   - silent refresh from an OIDC SDK (Auth0, Keycloak, Clerk, …)
 *   - read a JWT from an HTTP-only cookie set by your backend
 *   - exchange a longer-lived refresh token for a short-lived access token
 *
 * The seameet server's `on_authenticate` hook receives this exact string
 * and is the place where signature/issuer/audience/exp are validated.
 *
 * This stub returns the token given in a `#token=...` URL fragment (see
 * `rememberTokenFromUrl`), which is how the example server's
 * `SEAMEET_AUTH_TOKEN` or `SEAMEET_HOST_TOKEN` reaches it. Without one it
 * returns a random placeholder, enough for a server in open mode.
 */
export async function getAuthToken(): Promise<string> {
  return sessionStorage.getItem(TOKEN_KEY) ?? `seameet-dev-${crypto.randomUUID()}`
}

/**
 * Keeps the token of a `#token=...` URL fragment for this tab and removes
 * the fragment from the address bar. A fragment is not sent to the web
 * server, so the token stays out of its logs.
 */
export function rememberTokenFromUrl(): void {
  const token = new URLSearchParams(window.location.hash.slice(1)).get('token')
  if (!token) return
  sessionStorage.setItem(TOKEN_KEY, token)
  const { pathname, search } = window.location
  window.history.replaceState(window.history.state, '', pathname + search)
}
