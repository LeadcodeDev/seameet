export async function generateSenderKey(): Promise<ArrayBuffer> {
  const key = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, true, ['encrypt', 'decrypt'])
  return crypto.subtle.exportKey('raw', key)
}

export async function generateECDHKeyPair(): Promise<CryptoKeyPair> {
  return crypto.subtle.generateKey({ name: 'ECDH', namedCurve: 'P-256' }, false, ['deriveKey', 'deriveBits'])
}

export async function deriveSharedSecret(privateKey: CryptoKey, publicKey: CryptoKey): Promise<CryptoKey> {
  return crypto.subtle.deriveKey(
    { name: 'ECDH', public: publicKey },
    privateKey,
    { name: 'AES-GCM', length: 256 },
    false,
    ['encrypt', 'decrypt'],
  )
}

export async function exportPublicKey(key: CryptoKey): Promise<string> {
  const raw = await crypto.subtle.exportKey('raw', key)
  return btoa(String.fromCharCode(...new Uint8Array(raw)))
}

export async function importPublicKey(base64: string): Promise<CryptoKey> {
  const binary = atob(base64)
  const bytes = new Uint8Array(binary.length)
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i)
  return crypto.subtle.importKey('raw', bytes, { name: 'ECDH', namedCurve: 'P-256' }, true, [])
}

export async function encryptSenderKey(sharedSecret: CryptoKey, senderKeyRaw: ArrayBuffer): Promise<string> {
  const iv = crypto.getRandomValues(new Uint8Array(12))
  const ciphertext = await crypto.subtle.encrypt({ name: 'AES-GCM', iv, tagLength: 128 }, sharedSecret, senderKeyRaw)
  // Pack: [iv 12 bytes] [ciphertext]
  const packed = new Uint8Array(12 + ciphertext.byteLength)
  packed.set(iv, 0)
  packed.set(new Uint8Array(ciphertext), 12)
  return btoa(String.fromCharCode(...packed))
}

export async function decryptSenderKey(sharedSecret: CryptoKey, encryptedBase64: string): Promise<ArrayBuffer> {
  const binary = atob(encryptedBase64)
  const packed = new Uint8Array(binary.length)
  for (let i = 0; i < binary.length; i++) packed[i] = binary.charCodeAt(i)
  const iv = packed.slice(0, 12)
  const ciphertext = packed.slice(12)
  return crypto.subtle.decrypt({ name: 'AES-GCM', iv, tagLength: 128 }, sharedSecret, ciphertext)
}

export const IDENTITY_KEY_PARAMS = { name: 'ECDSA', namedCurve: 'P-256' } as const
export const IDENTITY_SIGN_PARAMS = { name: 'ECDSA', hash: 'SHA-256' } as const

const IDENTITY_STORAGE_KEY = 'seameet-e2ee-identity'

interface StoredIdentity {
  participantId: string
  privateKey: JsonWebKey
  publicKey: JsonWebKey
}

async function storedIdentityKeyPair(participantId: string): Promise<CryptoKeyPair | null> {
  try {
    const raw = sessionStorage.getItem(IDENTITY_STORAGE_KEY)
    if (!raw) return null
    const stored = JSON.parse(raw) as StoredIdentity
    if (stored.participantId !== participantId) return null
    const [privateKey, publicKey] = await Promise.all([
      crypto.subtle.importKey('jwk', stored.privateKey, IDENTITY_KEY_PARAMS, true, ['sign']),
      crypto.subtle.importKey('jwk', stored.publicKey, IDENTITY_KEY_PARAMS, true, ['verify']),
    ])
    return { privateKey, publicKey }
  } catch {
    return null
  }
}

/**
 * Identity key pair of `participantId` for this tab. It is kept in
 * sessionStorage, like the participant id, so that a page reload presents
 * the identity the other participants already pinned. A new tab, or another
 * participant id, gets a new identity.
 */
export async function loadOrCreateIdentityKeyPair(participantId: string): Promise<CryptoKeyPair> {
  const stored = await storedIdentityKeyPair(participantId)
  if (stored) return stored
  const keyPair = await crypto.subtle.generateKey(IDENTITY_KEY_PARAMS, true, ['sign', 'verify'])
  try {
    const [privateKey, publicKey] = await Promise.all([
      crypto.subtle.exportKey('jwk', keyPair.privateKey),
      crypto.subtle.exportKey('jwk', keyPair.publicKey),
    ])
    const identity: StoredIdentity = { participantId, privateKey, publicKey }
    sessionStorage.setItem(IDENTITY_STORAGE_KEY, JSON.stringify(identity))
  } catch {
    // Storage is unavailable: the identity lasts for this page load only.
  }
  return keyPair
}

export function toBase64(bytes: ArrayBuffer | Uint8Array): string {
  return btoa(String.fromCharCode(...new Uint8Array(bytes)))
}

export function fromBase64(value: string): Uint8Array<ArrayBuffer> {
  const binary = atob(value)
  const bytes = new Uint8Array(binary.length)
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i)
  return bytes
}

/** Bytes an identity key signs: the ephemeral ECDH public key, then the sender id. */
export function publicKeySigningPayload(publicKeyBase64: string, from: string): Uint8Array<ArrayBuffer> {
  const key = fromBase64(publicKeyBase64)
  const id = new TextEncoder().encode(from)
  const payload = new Uint8Array(key.length + id.length)
  payload.set(key, 0)
  payload.set(id, key.length)
  return payload
}

export async function verifySignedPublicKey(
  identityKeyBase64: string,
  signatureBase64: string,
  publicKeyBase64: string,
  from: string,
): Promise<boolean> {
  try {
    const identityKey = await crypto.subtle.importKey(
      'raw', fromBase64(identityKeyBase64), IDENTITY_KEY_PARAMS, false, ['verify'],
    )
    return await crypto.subtle.verify(
      IDENTITY_SIGN_PARAMS, identityKey, fromBase64(signatureBase64),
      publicKeySigningPayload(publicKeyBase64, from),
    )
  } catch {
    return false
  }
}

/**
 * Compute a safety number from two per-session identity keys.
 * The fingerprint is a SHA-256 hash of the sorted concatenation of both raw keys,
 * displayed as groups of 5 digits (similar to Signal's Safety Numbers). It does
 * not change when the ephemeral ECDH keys rotate.
 */
export async function computeSafetyNumber(localRaw: Uint8Array<ArrayBuffer>, remoteRaw: Uint8Array<ArrayBuffer>): Promise<string> {

  // Sort keys lexicographically so both sides compute the same fingerprint
  let first: Uint8Array, second: Uint8Array
  const cmp = compareBytes(localRaw, remoteRaw)
  if (cmp <= 0) {
    first = localRaw; second = remoteRaw
  } else {
    first = remoteRaw; second = localRaw
  }

  const combined = new Uint8Array(first.length + second.length)
  combined.set(first, 0)
  combined.set(second, first.length)

  const hash = new Uint8Array(await crypto.subtle.digest('SHA-256', combined))

  return formatFingerprintDigits(hash)
}

export function formatFingerprintDigits(hash: Uint8Array): string {
  let digits = ''
  for (let i = 0; i < hash.length; i++) {
    digits += hash[i].toString(10).padStart(3, '0')
  }
  const groups: string[] = []
  for (let i = 0; i < 60; i += 5) {
    groups.push(digits.slice(i, i + 5))
  }
  return groups.join(' ')
}

export async function computeIdentityFingerprint(identityRaw: Uint8Array): Promise<string> {
  const hash = new Uint8Array(await crypto.subtle.digest('SHA-256', identityRaw as Uint8Array<ArrayBuffer>))
  return formatFingerprintDigits(hash)
}

function compareBytes(a: Uint8Array, b: Uint8Array): number {
  const len = Math.min(a.length, b.length)
  for (let i = 0; i < len; i++) {
    if (a[i] !== b[i]) return a[i] - b[i]
  }
  return a.length - b.length
}
