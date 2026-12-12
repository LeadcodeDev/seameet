/** What the participant decided for an attached app. */
export type AppDecision = 'pending' | 'accepted' | 'refused'

/**
 * - `waiting`: attached, its signed key has not arrived yet.
 * - `pending`: key known, the participant has not answered.
 * - `mismatch`: its fingerprint is not the one configured for the deployment.
 * - `accepted`: it receives the sender keys and can decrypt the media.
 * - `refused`: it receives nothing.
 */
export type AppKeyStatus = 'waiting' | 'pending' | 'mismatch' | 'accepted' | 'refused'

/** Digits of the fingerprint every app must present, or null when none is configured. */
export function parseExpectedFingerprint(raw: string | undefined): string | null {
  const digits = (raw ?? '').replace(/\D/g, '')
  return digits === '' ? null : digits
}

export function fingerprintMatches(expected: string | null, fingerprint: string): boolean {
  return expected === null || fingerprint.replace(/\D/g, '') === expected
}

export function appKeyStatus(
  decision: AppDecision,
  fingerprint: string | undefined,
  expected: string | null,
): AppKeyStatus {
  if (fingerprint !== undefined && !fingerprintMatches(expected, fingerprint)) return 'mismatch'
  if (decision === 'refused') return 'refused'
  if (fingerprint === undefined) return 'waiting'
  return decision
}
