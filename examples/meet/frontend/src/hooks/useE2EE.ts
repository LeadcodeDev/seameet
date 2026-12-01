import { useRef, useEffect, useCallback, useState } from 'react'
import type { UseSignalingReturn } from '@/hooks/useSignaling'
import type { SignalingMessage } from '@/types'

// ── Constants ──────────────────────────────────────────────────────────

/** Maximum number of queued e2ee_sender_key messages per peer before we start
 *  dropping the oldest entry (oldest = lowest keyId). This prevents a slow or
 *  misbehaving peer from growing the queue without bound. */
const PENDING_SENDER_KEY_CAP = 20

/** How often (ms) the not-ready recovery watchdog fires to re-broadcast our
 *  public key toward peers stuck without a sender key installed. */
const RECOVERY_INTERVAL_MS = 3000

/** Maximum number of re-broadcast attempts per stuck peer before giving up. */
const MAX_RECOVERY_ATTEMPTS = 5

/** How long after distributing a rotated sender key we start encrypting
 *  media with it, so peers have installed it before the first frame. */
export const KEY_SWITCH_DELAY_MS = 1500

// ── Types ──────────────────────────────────────────────────────────────

export interface E2EEPeerState {
  ready: boolean
  keyId: number
}

export interface UseE2EEOptions {
  enabled: boolean
  participantId: string
  roomId: string
  signaling: UseSignalingReturn
  /** True once the parent has sent its Join message to the SFU. The pubkey
   *  broadcast is gated on this so the SFU has an active session when the
   *  E2eePublicKey arrives — otherwise it is dropped and the e2ee_required
   *  deadline (5s after Join) fires, kicking the participant. */
  joined: boolean
}

export interface UseE2EEReturn {
  /** The shared Web Worker performing encrypt/decrypt transforms */
  worker: Worker | null
  /** Per-peer E2EE state (ready once sender key exchanged) */
  peerStates: Map<string, E2EEPeerState>
  /** Whether E2EE is enabled for this session */
  enabled: boolean
  /** Handle incoming E2EE signaling messages */
  handleMessage: (msg: SignalingMessage) => void
  /** Notify E2EE of a peer departure (triggers key rotation) */
  onPeerLeft: (peerId: string) => void
  /** Notify E2EE of a new peer arrival */
  onPeerJoined: (peerId: string) => void
  /** Current local key ID */
  localKeyId: number
  /** Encrypt a chat message with our sender key. Returns null if E2EE not ready. */
  encryptChat: (content: string) => Promise<{ ciphertext: string; keyId: number } | null>
  /** Decrypt a chat message from a peer. Returns null if key unavailable. */
  decryptChat: (from: string, ciphertext: string, keyId: number) => Promise<string | null>
  /** Per-peer safety numbers for identity verification (hex fingerprints). */
  safetyNumbers: Map<string, string>
  /**
   * Frames the worker had to drop because a key was not yet installed.
   * `local` is true when our own outbound encryption was blocked (handshake
   * not finished). `peers` lists peer IDs whose inbound frames we could not
   * decrypt yet. The UI should render a "waiting for E2EE" overlay accordingly.
   */
  e2eeNotReady: { local: boolean; peers: Set<string> }
}

// ── Helpers ────────────────────────────────────────────────────────────

async function generateSenderKey(): Promise<ArrayBuffer> {
  const key = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, true, ['encrypt', 'decrypt'])
  return crypto.subtle.exportKey('raw', key)
}

async function generateECDHKeyPair(): Promise<CryptoKeyPair> {
  return crypto.subtle.generateKey({ name: 'ECDH', namedCurve: 'P-256' }, false, ['deriveKey', 'deriveBits'])
}

async function deriveSharedSecret(privateKey: CryptoKey, publicKey: CryptoKey): Promise<CryptoKey> {
  return crypto.subtle.deriveKey(
    { name: 'ECDH', public: publicKey },
    privateKey,
    { name: 'AES-GCM', length: 256 },
    false,
    ['encrypt', 'decrypt'],
  )
}

async function exportPublicKey(key: CryptoKey): Promise<string> {
  const raw = await crypto.subtle.exportKey('raw', key)
  return btoa(String.fromCharCode(...new Uint8Array(raw)))
}

async function importPublicKey(base64: string): Promise<CryptoKey> {
  const binary = atob(base64)
  const bytes = new Uint8Array(binary.length)
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i)
  return crypto.subtle.importKey('raw', bytes, { name: 'ECDH', namedCurve: 'P-256' }, true, [])
}

async function encryptSenderKey(sharedSecret: CryptoKey, senderKeyRaw: ArrayBuffer): Promise<string> {
  const iv = crypto.getRandomValues(new Uint8Array(12))
  const ciphertext = await crypto.subtle.encrypt({ name: 'AES-GCM', iv, tagLength: 128 }, sharedSecret, senderKeyRaw)
  // Pack: [iv 12 bytes] [ciphertext]
  const packed = new Uint8Array(12 + ciphertext.byteLength)
  packed.set(iv, 0)
  packed.set(new Uint8Array(ciphertext), 12)
  return btoa(String.fromCharCode(...packed))
}

async function decryptSenderKey(sharedSecret: CryptoKey, encryptedBase64: string): Promise<ArrayBuffer> {
  const binary = atob(encryptedBase64)
  const packed = new Uint8Array(binary.length)
  for (let i = 0; i < binary.length; i++) packed[i] = binary.charCodeAt(i)
  const iv = packed.slice(0, 12)
  const ciphertext = packed.slice(12)
  return crypto.subtle.decrypt({ name: 'AES-GCM', iv, tagLength: 128 }, sharedSecret, ciphertext)
}

const IDENTITY_KEY_PARAMS = { name: 'ECDSA', namedCurve: 'P-256' } as const
const IDENTITY_SIGN_PARAMS = { name: 'ECDSA', hash: 'SHA-256' } as const

function toBase64(bytes: ArrayBuffer | Uint8Array): string {
  return btoa(String.fromCharCode(...new Uint8Array(bytes)))
}

function fromBase64(value: string): Uint8Array<ArrayBuffer> {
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

async function verifySignedPublicKey(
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
async function computeSafetyNumber(localRaw: Uint8Array<ArrayBuffer>, remoteRaw: Uint8Array<ArrayBuffer>): Promise<string> {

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

  // Format as groups of 5 digits (12 groups = 60 digits, from 32 bytes)
  let digits = ''
  for (let i = 0; i < hash.length; i++) {
    digits += hash[i].toString(10).padStart(3, '0')
  }
  // Take 60 digits, format as 12 groups of 5
  const groups: string[] = []
  for (let i = 0; i < 60; i += 5) {
    groups.push(digits.slice(i, i + 5))
  }
  return groups.join(' ')
}

function compareBytes(a: Uint8Array, b: Uint8Array): number {
  const len = Math.min(a.length, b.length)
  for (let i = 0; i < len; i++) {
    if (a[i] !== b[i]) return a[i] - b[i]
  }
  return a.length - b.length
}

// ── Hook ───────────────────────────────────────────────────────────────

export function useE2EE({ enabled, participantId, roomId, signaling, joined }: UseE2EEOptions): UseE2EEReturn {
  const workerRef = useRef<Worker | null>(null)
  // Bumping this triggers the worker-lifecycle effect to tear down the dead
  // worker and create a fresh one. Each crash increments by 1; there is no
  // elaborate backoff here — if the worker crashes immediately on every
  // creation the counter will increment on each crash event (risk of rapid
  // re-creation loop), but in practice a persistently crashing worker signals
  // a code bug that must be fixed rather than suppressed with backoff.
  const [workerGeneration, setWorkerGeneration] = useState(0)
  // The live worker as state, so consumers re-render when a crashed worker
  // is replaced and can re-bind their transforms to the new one.
  const [currentWorker, setCurrentWorker] = useState<Worker | null>(null)
  const ecdhKeyPairRef = useRef<CryptoKeyPair | null>(null)
  const senderKeyRawRef = useRef<ArrayBuffer | null>(null)
  const localKeyIdRef = useRef(0)
  const [localKeyId, setLocalKeyId] = useState(0)

  // Per-peer ECDH public keys (received, not yet used for sender key exchange)
  const peerPublicKeysRef = useRef<Map<string, CryptoKey>>(new Map())
  // Per-peer shared secrets
  const sharedSecretsRef = useRef<Map<string, CryptoKey>>(new Map())
  // Peer E2EE states
  const peerStatesRef = useRef<Map<string, E2EEPeerState>>(new Map())
  const [peerStates, setPeerStates] = useState<Map<string, E2EEPeerState>>(new Map())
  // Per-peer decrypted sender keys for chat encryption
  const peerSenderKeysRef = useRef<Map<string, { raw: ArrayBuffer; keyId: number }>>(new Map())
  // Safety numbers per peer
  const safetyNumbersRef = useRef<Map<string, string>>(new Map())
  // Per-session identity key: signs every ephemeral ECDH public key we send.
  const identityKeyPairRef = useRef<CryptoKeyPair | null>(null)
  const identityPublicRawRef = useRef<Uint8Array<ArrayBuffer> | null>(null)
  // Identity key (base64) pinned per peer from its first valid public key.
  const peerIdentitiesRef = useRef<Map<string, string>>(new Map())
  const [safetyNumbers, setSafetyNumbers] = useState<Map<string, string>>(new Map())
  // Sender-key messages received before our shared secret with the peer was
  // derived — either out-of-order arrival, or because handleMessage is async
  // and an e2ee_sender_key handler can interleave between awaits of an
  // in-flight e2ee_public_key handler from the same peer.
  const pendingSenderKeysRef = useRef<Map<string, Array<{ encrypted_key: string; key_id: number }>>>(new Map())

  // Fail-closed reporting: tiles whose video frames the worker had to drop
  // because no key is installed yet.
  const [e2eeNotReady, setE2eeNotReady] = useState<{ local: boolean; peers: Set<string> }>(
    () => ({ local: false, peers: new Set() }),
  )

  const signalingRef = useRef(signaling)
  signalingRef.current = signaling

  // Mirror of e2eeNotReady kept fresh on every render so interval closures
  // don't capture a stale value.
  const e2eeNotReadyRef = useRef(e2eeNotReady)
  e2eeNotReadyRef.current = e2eeNotReady

  // Per-peer attempt counters for the recovery watchdog.
  const recoveryAttemptsRef = useRef<Map<string, number>>(new Map())

  // Forward reference to drainPendingSenderKeys (defined below) so the
  // broadcast effect can call it without a circular declaration.
  const drainPendingSenderKeysRef = useRef<((peerId: string) => Promise<void>) | null>(null)

  const updatePeerStates = useCallback(() => {
    setPeerStates(new Map(peerStatesRef.current))
  }, [])

  const updateSafetyNumbers = useCallback(() => {
    setSafetyNumbers(new Map(safetyNumbersRef.current))
  }, [])

  // ── Worker Lifecycle ───────────────────────────────────────────────

  useEffect(() => {
    if (!enabled) return

    const worker = new Worker(new URL('../workers/e2ee-worker.ts', import.meta.url), { type: 'module' })
    workerRef.current = worker
    setCurrentWorker(worker)

    // Re-install current key state into the fresh worker. On first mount
    // senderKeyRawRef is still null (genKeys hasn't run yet), so these are
    // no-ops. On a post-crash recreate they restore all known keys so the
    // worker is immediately usable without waiting for a new key exchange.
    if (senderKeyRawRef.current) {
      worker.postMessage({ type: 'setKey', participantId, keyId: localKeyIdRef.current, rawKey: senderKeyRawRef.current })
    }
    for (const [peerId, { raw, keyId }] of peerSenderKeysRef.current) {
      worker.postMessage({ type: 'setKey', participantId: peerId, keyId, rawKey: raw })
    }

    const onWorkerMessage = (event: MessageEvent) => {
      const data = event.data as { type?: string; operation?: 'encrypt' | 'decrypt'; participantId?: string }
      if (data?.type !== 'e2ee_not_ready') return
      const op = data.operation
      const pid = data.participantId
      if (!op || !pid) return
      setE2eeNotReady(prev => {
        if (op === 'encrypt' && pid === participantId) {
          if (prev.local) return prev
          return { ...prev, local: true }
        }
        if (op === 'decrypt') {
          if (prev.peers.has(pid)) return prev
          const peers = new Set(prev.peers)
          peers.add(pid)
          return { ...prev, peers }
        }
        return prev
      })
    }
    worker.addEventListener('message', onWorkerMessage)

    const onWorkerError = (e: ErrorEvent | Event) => {
      console.error('[E2EE] worker crashed — recreating', e)
      setWorkerGeneration(g => g + 1)
    }
    worker.addEventListener('error', onWorkerError)

    return () => {
      worker.removeEventListener('message', onWorkerMessage)
      worker.removeEventListener('error', onWorkerError)
      worker.terminate()
      workerRef.current = null
      setCurrentWorker(null)
    }
  }, [enabled, participantId, workerGeneration])

  // ── Key Generation on Mount ────────────────────────────────────────
  //
  // Split into two effects: key generation runs once on mount (no network),
  // public-key broadcast runs only when the WebSocket reaches `open`. The
  // server enforces e2ee_required with a 5s timer after Join — if we send
  // e2ee_public_key before the WS is OPEN, useSignaling.send() drops the
  // message silently (readyState gate), the server times out and kicks the
  // client with a 403 e2ee_required.

  const signedPublicKeyMessage = useCallback(async (): Promise<SignalingMessage> => {
    const publicKey = await exportPublicKey(ecdhKeyPairRef.current!.publicKey)
    const signature = await crypto.subtle.sign(
      IDENTITY_SIGN_PARAMS, identityKeyPairRef.current!.privateKey,
      publicKeySigningPayload(publicKey, participantId),
    )
    return {
      type: 'e2ee_public_key',
      from: participantId,
      room_id: roomId,
      public_key: publicKey,
      identity_key: toBase64(identityPublicRawRef.current!),
      signature: toBase64(signature),
    }
  }, [participantId, roomId])

  const keysReadyRef = useRef(false)
  const [keysReady, setKeysReady] = useState(false)
  const broadcastedRef = useRef(false)

  useEffect(() => {
    if (!enabled) return

    async function genKeys() {
      if (!identityKeyPairRef.current) {
        identityKeyPairRef.current = await crypto.subtle.generateKey(IDENTITY_KEY_PARAMS, true, ['sign', 'verify'])
        identityPublicRawRef.current = new Uint8Array(
          await crypto.subtle.exportKey('raw', identityKeyPairRef.current.publicKey),
        )
      }
      ecdhKeyPairRef.current = await generateECDHKeyPair()
      senderKeyRawRef.current = await generateSenderKey()
      localKeyIdRef.current = 0
      setLocalKeyId(0)

      // Set our own sender key in the worker
      workerRef.current?.postMessage({
        type: 'setKey',
        participantId,
        keyId: 0,
        rawKey: senderKeyRawRef.current,
      })

      // Local sender key is now installed — clear the fail-closed local flag
      // so the UI removes any "E2EE not ready" overlay on our own tile.
      setE2eeNotReady(prev => (prev.local ? { ...prev, local: false } : prev))

      keysReadyRef.current = true
      setKeysReady(true)
    }

    genKeys()
  }, [enabled, participantId])

  // Reset the broadcast latch on disconnect so a reconnected WS gets a fresh
  // pubkey broadcast (the server's view of who's E2EE-capable is per-session).
  useEffect(() => {
    if (signaling.state === 'closed') {
      broadcastedRef.current = false
    }
  }, [signaling.state])

  useEffect(() => {
    if (!enabled || !keysReady) return
    if (signaling.state !== 'open') return
    if (!joined) return
    if (broadcastedRef.current) return
    broadcastedRef.current = true

    async function broadcast() {
      // Derive shared secrets for any pubkeys received before keys were ready.
      // The handleMessage callback stored them in peerPublicKeysRef but couldn't
      // derive shared secrets because ecdhKeyPairRef was null at that point.
      const pendingPeers: string[] = []
      for (const [peerId, peerPubKey] of peerPublicKeysRef.current) {
        if (sharedSecretsRef.current.has(peerId)) continue
        const shared = await deriveSharedSecret(ecdhKeyPairRef.current!.privateKey, peerPubKey)
        sharedSecretsRef.current.set(peerId, shared)
        const identity = peerIdentitiesRef.current.get(peerId)
        if (identity && identityPublicRawRef.current) {
          const sn = await computeSafetyNumber(identityPublicRawRef.current, fromBase64(identity))
          safetyNumbersRef.current.set(peerId, sn)
        }
        pendingPeers.push(peerId)
      }
      updateSafetyNumbers()

      console.log(`[E2EE][diag] broadcasting pubkey, pendingPeers=${pendingPeers.length}`)
      signalingRef.current.send(await signedPublicKeyMessage())

      // Replay any sender_keys queued before our keys were ready (the peer's
      // sender_key arrived before we had an ECDH keypair to derive a shared
      // secret with).
      for (const peerId of pendingPeers) {
        await drainPendingSenderKeysRef.current?.(peerId)
      }

      // Send our sender key to peers whose pubkeys arrived before keys were
      // ready. Without this, the remote peer has our pubkey (and can send us
      // their sender key) but never receives ours — asymmetric decrypt fail.
      for (const peerId of pendingPeers) {
        const sharedSecret = sharedSecretsRef.current.get(peerId)
        if (!sharedSecret || !senderKeyRawRef.current) continue
        const encrypted = await encryptSenderKey(sharedSecret, senderKeyRawRef.current)
        signalingRef.current.send({
          type: 'e2ee_sender_key',
          from: participantId,
          to: peerId,
          room_id: roomId,
          encrypted_key: encrypted,
          key_id: localKeyIdRef.current,
        } as SignalingMessage)
      }
    }

    broadcast()
  }, [enabled, keysReady, signaling.state, joined, participantId, roomId, updateSafetyNumbers])

  // ── Send public key to room ────────────────────────────────────────

  const broadcastPublicKey = useCallback(async () => {
    if (!enabled || !ecdhKeyPairRef.current || !identityKeyPairRef.current) return
    console.log(`[E2EE][diag] broadcastPublicKey from=${participantId.slice(0, 8)}`)
    signalingRef.current.send(await signedPublicKeyMessage())
  }, [enabled, participantId, signedPublicKeyMessage])

  // ── Exchange sender key with a specific peer ───────────────────────

  // Participants listed in the last room_status. A sender key only goes to
  // them; a public key from anyone else waits until they appear there.
  const roomMembersRef = useRef<Set<string>>(new Set())
  const awaitingMembershipRef = useRef<Set<string>>(new Set())

  const sendSenderKeyTo = useCallback(async (peerId: string) => {
    if (!roomMembersRef.current.has(peerId)) {
      awaitingMembershipRef.current.add(peerId)
      console.warn(`[E2EE] sender key for ${peerId.slice(0, 8)} held until it is listed in room_status`)
      return
    }
    const sharedSecret = sharedSecretsRef.current.get(peerId)
    const senderKeyRaw = senderKeyRawRef.current
    if (!sharedSecret || !senderKeyRaw) {
      console.warn(`[E2EE][diag] sendSenderKeyTo(${peerId.slice(0, 8)}) skipped — sharedSecret=${!!sharedSecret} senderKeyRaw=${!!senderKeyRaw}`)
      return
    }

    const encrypted = await encryptSenderKey(sharedSecret, senderKeyRaw)
    console.log(`[E2EE][diag] sending sender key → ${peerId.slice(0, 8)}, keyId=${localKeyIdRef.current}, from=${participantId.slice(0, 8)}`)
    signalingRef.current.send({
      type: 'e2ee_sender_key',
      from: participantId,
      to: peerId,
      room_id: roomId,
      encrypted_key: encrypted,
      key_id: localKeyIdRef.current,
    } as SignalingMessage)
  }, [participantId, roomId])

  // ── DH Ratchet (every 2 minutes) ─────────────────────────────────
  //
  // Provides Post-Compromise Security (PCS) by injecting fresh entropy.
  // Unlike the old HKDF ratchet (which derived from the previous key),
  // this generates a new ECDH keypair and fresh random sender key.
  // An attacker who compromised the old key cannot derive future keys
  // because the new shared secrets include fresh DH entropy.

  useEffect(() => {
    if (!enabled) return
    const interval = setInterval(async () => {
      if (!senderKeyRawRef.current) return

      // 1. Fresh ECDH keypair and fresh random sender key (PCS).
      const newKeyPair = await generateECDHKeyPair()
      const newSenderKey = await generateSenderKey()
      const newKeyId = localKeyIdRef.current + 1

      // 2. Re-derive the shared secrets from the peer public keys we already
      //    hold, so the new sender key can be sent without waiting for peers.
      const newSecrets = new Map<string, CryptoKey>()
      for (const [peerId, peerPubKey] of peerPublicKeysRef.current) {
        newSecrets.set(peerId, await deriveSharedSecret(newKeyPair.privateKey, peerPubKey))
      }
      ecdhKeyPairRef.current = newKeyPair
      sharedSecretsRef.current = newSecrets
      senderKeyRawRef.current = newSenderKey
      localKeyIdRef.current = newKeyId
      setLocalKeyId(newKeyId)

      signalingRef.current.send({
        type: 'e2ee_key_rotation',
        from: participantId,
        room_id: roomId,
        key_id: newKeyId,
      } as SignalingMessage)

      // 3. Peers derive the same secrets from our new public key, then
      //    install the new sender key next to the one we still encrypt with.
      await broadcastPublicKey()
      for (const peerId of roomMembersRef.current) {
        await sendSenderKeyTo(peerId)
      }

      // 4. Switch media encryption once peers had time to install the key,
      //    then drop the previous key.
      setTimeout(() => {
        if (localKeyIdRef.current !== newKeyId) return
        workerRef.current?.postMessage({
          type: 'setKey',
          participantId,
          keyId: newKeyId,
          rawKey: newSenderKey,
        })
        setTimeout(() => {
          workerRef.current?.postMessage({
            type: 'purgeOldKeys',
            participantId,
            keepKeyId: newKeyId,
          })
        }, 5000)
      }, KEY_SWITCH_DELAY_MS)

      console.log(`[E2EE] DH ratchet completed, new keyId=${newKeyId}`)
    }, 2 * 60 * 1000)

    return () => clearInterval(interval)
  }, [enabled, participantId, roomId, broadcastPublicKey, sendSenderKeyTo])

  // ── Not-ready recovery watchdog ───────────────────────────────────
  //
  // While a peer is stuck in e2eeNotReady (the worker couldn't decrypt their
  // frames because no sender key is installed yet), periodically re-broadcast
  // our own public key. Re-broadcasting triggers the peer's e2ee_public_key
  // handler, which calls sendSenderKeyTo(us), re-delivering their sender key so
  // processSenderKey can install it and clear the overlay.
  // Bounded to MAX_RECOVERY_ATTEMPTS per peer to avoid infinite churn.

  useEffect(() => {
    if (!enabled) return

    const interval = setInterval(() => {
      const stuck = [...e2eeNotReadyRef.current.peers]

      // Drop attempt counters for peers that are no longer stuck.
      for (const peerId of recoveryAttemptsRef.current.keys()) {
        if (!stuck.includes(peerId)) {
          recoveryAttemptsRef.current.delete(peerId)
        }
      }

      // Peers that still have attempts remaining.
      const needy = stuck.filter(
        p => (recoveryAttemptsRef.current.get(p) ?? 0) < MAX_RECOVERY_ATTEMPTS,
      )

      if (needy.length > 0) {
        void broadcastPublicKey()
        for (const p of needy) {
          recoveryAttemptsRef.current.set(p, (recoveryAttemptsRef.current.get(p) ?? 0) + 1)
        }
      }
    }, RECOVERY_INTERVAL_MS)

    return () => clearInterval(interval)
  }, [enabled, broadcastPublicKey])

  // ── Handle E2EE signaling messages ─────────────────────────────────

  const processSenderKeyRef = useRef<(senderId: string, encryptedKey: string, keyId: number) => Promise<void>>(async () => {})
  const processSenderKey = useCallback(async (
    senderId: string,
    encryptedKey: string,
    keyId: number,
  ) => {
    const sharedSecret = sharedSecretsRef.current.get(senderId)
    if (!sharedSecret) {
      console.warn(`[E2EE] processSenderKey called without shared secret for ${senderId.slice(0, 8)}`)
      return
    }

    try {
      const senderKeyRaw = await decryptSenderKey(sharedSecret, encryptedKey)

      peerSenderKeysRef.current.set(senderId, { raw: senderKeyRaw, keyId })

      workerRef.current?.postMessage({
        type: 'setKey',
        participantId: senderId,
        keyId,
        rawKey: senderKeyRaw,
      })

      peerStatesRef.current.set(senderId, { ready: true, keyId })
      updatePeerStates()
      // Sender key for this peer is now in the worker — clear the
      // fail-closed overlay flag for this peer.
      setE2eeNotReady(prev => {
        if (!prev.peers.has(senderId)) return prev
        const peers = new Set(prev.peers)
        peers.delete(senderId)
        return { ...prev, peers }
      })
      console.log(`[E2EE] sender key received from ${senderId.slice(0, 8)}, keyId=${keyId}`)

      // Ask the SFU to PLI this peer's encoder. Until the worker had this
      // key, every encrypted frame from the peer was dropped — including any
      // keyframe — which left a black tile until the SFU's 30s safety-net
      // PLI. A fresh keyframe now decodes immediately because the key is
      // present.
      console.log(`[E2EE][diag] sending request_keyframe → ${senderId.slice(0, 8)}`)
      signalingRef.current.send({
        type: 'request_keyframe',
        from: participantId,
        target: senderId,
        room_id: roomId,
      } as SignalingMessage)
    } catch (e) {
      // The sender may have rotated its ECDH key: this key was sealed with a
      // secret we derive only once its new public key is processed. Retry
      // with a secret that changed meanwhile, otherwise hold it for the next
      // public key.
      const latest = sharedSecretsRef.current.get(senderId)
      if (latest && latest !== sharedSecret) {
        await processSenderKeyRef.current(senderId, encryptedKey, keyId)
        return
      }
      const queue = pendingSenderKeysRef.current.get(senderId) ?? []
      if (queue.length < PENDING_SENDER_KEY_CAP) {
        queue.push({ encrypted_key: encryptedKey, key_id: keyId })
        pendingSenderKeysRef.current.set(senderId, queue)
      }
      console.warn(`[E2EE] sender key from ${senderId.slice(0, 8)} not decryptable yet, held for the next public key:`, e)
    }
  }, [participantId, roomId, updatePeerStates])
  processSenderKeyRef.current = processSenderKey

  const drainPendingSenderKeys = useCallback(async (senderId: string) => {
    const queue = pendingSenderKeysRef.current.get(senderId)
    if (!queue || queue.length === 0) return
    pendingSenderKeysRef.current.delete(senderId)
    for (const item of queue) {
      await processSenderKey(senderId, item.encrypted_key, item.key_id)
    }
  }, [processSenderKey])
  drainPendingSenderKeysRef.current = drainPendingSenderKeys

  const handleMessage = useCallback(async (msg: SignalingMessage) => {
    if (!enabled) return

    if (msg.type === 'e2ee_public_key') {
      const senderId = msg.from
      if (senderId === participantId) return

      if (!msg.identity_key || !msg.signature
        || !(await verifySignedPublicKey(msg.identity_key, msg.signature, msg.public_key, senderId))) {
        console.warn(`[E2EE] ignoring unsigned or badly signed public key from ${senderId.slice(0, 8)}`)
        return
      }
      if (peerIdentitiesRef.current.get(senderId) !== msg.identity_key) {
        peerIdentitiesRef.current.set(senderId, msg.identity_key)
        if (identityPublicRawRef.current) {
          const safetyNumber = await computeSafetyNumber(identityPublicRawRef.current, fromBase64(msg.identity_key))
          safetyNumbersRef.current.set(senderId, safetyNumber)
          updateSafetyNumbers()
        }
      }

      // Import their public key
      const peerPubKey = await importPublicKey(msg.public_key)
      peerPublicKeysRef.current.set(senderId, peerPubKey)

      // Derive shared secret
      if (ecdhKeyPairRef.current) {
        const sharedSecret = await deriveSharedSecret(ecdhKeyPairRef.current.privateKey, peerPubKey)
        sharedSecretsRef.current.set(senderId, sharedSecret)

        // Drain any sender_key messages that arrived before the shared secret
        // was ready (e.g. interleaved between the awaits above, or simply
        // out-of-order on the wire).
        await drainPendingSenderKeys(senderId)

        // Do NOT broadcast our pubkey here. Our pubkey is broadcast on three
        // explicit triggers: WS-open (broadcast effect), peer_joined
        // (onPeerJoined), and DH ratchet. Auto-replying here creates an
        // unbounded ping-pong: peer receives our reply → replies → we receive
        // → reply → ... flooding signaling and tripping the SFU's
        // e2ee_required deadline on Alice's side as the loop saturates.

        // Send our current sender key immediately — no rotation here.
        // Forward secrecy is already ensured: the new peer never had
        // our previous sender key so they cannot decrypt historical
        // frames. Rotating here would cause a race condition where one
        // peer starts encrypting with the new key before the other has
        // received it, leading to an asymmetric video freeze.
        // Key rotation is handled by the DH ratchet (every 2 min) and
        // on peer departure.
        await sendSenderKeyTo(senderId)
      }
    }

    if (msg.type === 'e2ee_sender_key') {
      if (msg.to !== participantId) return
      const senderId = msg.from

      const sharedSecret = sharedSecretsRef.current.get(senderId)
      if (!sharedSecret) {
        // Shared secret not yet derived — queue for replay once
        // e2ee_public_key handling completes.
        const queue = pendingSenderKeysRef.current.get(senderId) ?? []
        queue.push({ encrypted_key: msg.encrypted_key, key_id: msg.key_id })
        if (queue.length > PENDING_SENDER_KEY_CAP) {
          queue.shift() // drop oldest to enforce the cap
          console.warn(`[E2EE] pending sender-key queue for ${senderId.slice(0, 8)} exceeded cap (${PENDING_SENDER_KEY_CAP}), dropping oldest`)
        }
        pendingSenderKeysRef.current.set(senderId, queue)
        console.log(`[E2EE] queued sender key from ${senderId.slice(0, 8)} pending shared secret`)
        return
      }

      await processSenderKey(senderId, msg.encrypted_key, msg.key_id)
    }

    if (msg.type === 'e2ee_key_rotation') {
      const senderId = msg.from
      if (senderId === participantId) return

      // The sender ratcheted — we need their new sender key via e2ee_sender_key.
      // The sender will re-send it after rotation. Mark as pending.
      const currentState = peerStatesRef.current.get(senderId)
      if (currentState) {
        peerStatesRef.current.set(senderId, { ...currentState, keyId: msg.key_id })
        updatePeerStates()
      }
    }
  }, [enabled, participantId, sendSenderKeyTo, processSenderKey, drainPendingSenderKeys, updatePeerStates, updateSafetyNumbers])

  // ── Peer lifecycle callbacks ───────────────────────────────────────

  const onPeerJoined = useCallback(async (peerId: string) => {
    if (!enabled) return
    roomMembersRef.current.add(peerId)
    peerStatesRef.current.set(peerId, { ready: false, keyId: -1 })
    updatePeerStates()
    if (awaitingMembershipRef.current.delete(peerId)) {
      await sendSenderKeyTo(peerId)
    }
    // Broadcast public key so the new peer can derive shared secret.
    // Sender key rotation is deferred to when we receive their e2ee_public_key,
    // which confirms they actually use E2EE. Rotating here would cause a
    // temporary video freeze for existing peers when a non-E2EE peer joins.
    await broadcastPublicKey()
  }, [enabled, broadcastPublicKey, updatePeerStates, sendSenderKeyTo])

  const onPeerLeft = useCallback(async (peerId: string) => {
    if (!enabled) return
    roomMembersRef.current.delete(peerId)
    awaitingMembershipRef.current.delete(peerId)
    peerStatesRef.current.delete(peerId)
    peerPublicKeysRef.current.delete(peerId)
    sharedSecretsRef.current.delete(peerId)
    peerSenderKeysRef.current.delete(peerId)
    safetyNumbersRef.current.delete(peerId)
    peerIdentitiesRef.current.delete(peerId)
    pendingSenderKeysRef.current.delete(peerId)
    updatePeerStates()
    updateSafetyNumbers()
    setE2eeNotReady(prev => {
      if (!prev.peers.has(peerId)) return prev
      const peers = new Set(prev.peers)
      peers.delete(peerId)
      return { ...prev, peers }
    })

    // Remove departed peer's keys from worker
    workerRef.current?.postMessage({ type: 'removeKeys', participantId: peerId })

    // No sender-key rotation on departure: the periodic DH ratchet (every 2
    // minutes) provides forward secrecy without the per-departure freeze that
    // hit existing peers when a tile left mid-call. See M2 in the spec.
  }, [enabled, updatePeerStates, updateSafetyNumbers])

  // ── Chat encryption / decryption ──────────────────────────────────

  const encryptChat = useCallback(async (content: string): Promise<{ ciphertext: string; keyId: number } | null> => {
    if (!enabled || !senderKeyRawRef.current) return null
    try {
      const key = await crypto.subtle.importKey('raw', senderKeyRawRef.current, { name: 'AES-GCM' }, false, ['encrypt'])
      const iv = crypto.getRandomValues(new Uint8Array(12))
      const encoded = new TextEncoder().encode(content)
      const ciphertext = await crypto.subtle.encrypt({ name: 'AES-GCM', iv, tagLength: 128 }, key, encoded)
      const packed = new Uint8Array(12 + ciphertext.byteLength)
      packed.set(iv, 0)
      packed.set(new Uint8Array(ciphertext), 12)
      return { ciphertext: btoa(String.fromCharCode(...packed)), keyId: localKeyIdRef.current }
    } catch (e) {
      console.error('[E2EE] encryptChat failed:', e)
      return null
    }
  }, [enabled])

  const decryptChat = useCallback(async (from: string, ciphertext: string, keyId: number): Promise<string | null> => {
    if (!enabled) return null
    // Use own sender key if the message is from ourselves (echo)
    let rawKey: ArrayBuffer | undefined
    if (from === participantId) {
      rawKey = senderKeyRawRef.current ?? undefined
    } else {
      const peerKey = peerSenderKeysRef.current.get(from)
      if (peerKey) rawKey = peerKey.raw
    }
    if (!rawKey) return null
    try {
      const key = await crypto.subtle.importKey('raw', rawKey, { name: 'AES-GCM' }, false, ['decrypt'])
      const binary = atob(ciphertext)
      const packed = new Uint8Array(binary.length)
      for (let i = 0; i < binary.length; i++) packed[i] = binary.charCodeAt(i)
      const iv = packed.slice(0, 12)
      const data = packed.slice(12)
      const decrypted = await crypto.subtle.decrypt({ name: 'AES-GCM', iv, tagLength: 128 }, key, data)
      return new TextDecoder().decode(decrypted)
    } catch (e) {
      console.warn(`[E2EE] decryptChat failed for ${from.slice(0, 8)}, keyId=${keyId}:`, e)
      return null
    }
  }, [enabled, participantId])

  return {
    worker: currentWorker,
    peerStates,
    enabled,
    handleMessage,
    onPeerLeft,
    onPeerJoined,
    localKeyId,
    encryptChat,
    decryptChat,
    safetyNumbers,
    e2eeNotReady,
  }
}
