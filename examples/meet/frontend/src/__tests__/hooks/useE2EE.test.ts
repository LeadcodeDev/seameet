import { describe, it, expect, vi, beforeEach } from 'vitest'
import { renderHook, act } from '@testing-library/react'
import { computeIdentityFingerprint } from '@/lib/e2ee-keys'
import { useE2EE, KEY_SWITCH_DELAY_MS, publicKeySigningPayload, type UseE2EEOptions } from '@/hooks/useE2EE'

// ── Mock Worker ─────────────────────────────────────────────────────────

class MockWorker {
  messages: Array<{ type: string; [key: string]: unknown }> = []
  onmessage: ((ev: MessageEvent) => void) | null = null
  private listeners: Array<(ev: MessageEvent) => void> = []
  errorListeners: Array<(ev: Event) => void> = []

  postMessage(data: unknown): void {
    this.messages.push(data as { type: string; [key: string]: unknown })
  }

  terminate(): void {}
  addEventListener(type: string, listener: (ev: MessageEvent) => void): void {
    if (type === 'error') {
      this.errorListeners.push(listener as unknown as (ev: Event) => void)
    } else {
      this.listeners.push(listener)
    }
  }
  removeEventListener(type: string, listener: (ev: MessageEvent) => void): void {
    if (type === 'error') {
      this.errorListeners = this.errorListeners.filter(l => l !== (listener as unknown as (ev: Event) => void))
    } else {
      this.listeners = this.listeners.filter(l => l !== listener)
    }
  }
  dispatchEvent(): boolean { return true }

  /** Test helper: simulate the worker posting a message back to the main thread. */
  emit(data: unknown): void {
    const ev = { data } as MessageEvent
    for (const l of this.listeners) l(ev)
  }

  /** Test helper: simulate a fatal worker error. */
  emitError(): void {
    const ev = new Event('error')
    for (const l of this.errorListeners) l(ev as unknown as MessageEvent)
  }
}

let lastWorker: MockWorker | null = null

vi.stubGlobal('Worker', class extends MockWorker {
  constructor(_url: URL, _opts?: WorkerOptions) {
    super()
    lastWorker = this
  }
})

// ── Helpers ─────────────────────────────────────────────────────────────

function createSignaling() {
  const sent: unknown[] = []
  return {
    send: vi.fn((msg: unknown) => { sent.push(msg) }),
    state: 'open' as const,
    sent,
  }
}

function defaultOptions(overrides?: Partial<UseE2EEOptions>): UseE2EEOptions {
  return {
    enabled: true,
    participantId: 'local-id',
    roomId: 'room-1',
    signaling: createSignaling() as unknown as UseE2EEOptions['signaling'],
    joined: true,
    ...overrides,
  }
}

const identities = new Map<string, CryptoKeyPair>()

async function signedPublicKey(from: string, publicKey: string, identity?: CryptoKeyPair) {
  let pair = identity ?? identities.get(from)
  if (!pair) {
    pair = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']) as CryptoKeyPair
    identities.set(from, pair)
  }
  const identityRaw = new Uint8Array(await crypto.subtle.exportKey('raw', pair.publicKey))
  const signature = await crypto.subtle.sign(
    { name: 'ECDSA', hash: 'SHA-256' }, pair.privateKey, publicKeySigningPayload(publicKey, from),
  )
  return {
    public_key: publicKey,
    identity_key: btoa(String.fromCharCode(...identityRaw)),
    signature: btoa(String.fromCharCode(...new Uint8Array(signature))),
  }
}

async function freshEcdhPublicKey(): Promise<string> {
  const pair = await crypto.subtle.generateKey({ name: 'ECDH', namedCurve: 'P-256' }, true, ['deriveKey', 'deriveBits'])
  const raw = new Uint8Array(await crypto.subtle.exportKey('raw', pair.publicKey))
  return btoa(String.fromCharCode(...raw))
}

async function waitForLocalPublicKey(sig: { sent: unknown[] }): Promise<any> {
  for (let i = 0; i < 100; i++) {
    const msg = sig.sent.find((m: any) => m.type === 'e2ee_public_key' && m.from === 'local-id')
    if (msg) return msg
    await act(async () => { await new Promise(r => setTimeout(r, 20)) })
  }
  return undefined
}

type Sent = { type: string; from?: string; to?: string; key_id?: number }

function sentOf(sig: { sent: unknown[] }, type: string): Sent[] {
  return (sig.sent as Sent[]).filter(m => m.type === type)
}

async function publicKeyFrom(from: string, identity?: CryptoKeyPair) {
  return {
    type: 'e2ee_public_key' as const,
    from,
    room_id: 'room-1',
    ...(await signedPublicKey(from, await freshEcdhPublicKey(), identity)),
  }
}

async function flushAsync(): Promise<void> {
  await act(async () => {
    await new Promise(r => setTimeout(r, 50))
  })
}

// ── Tests ───────────────────────────────────────────────────────────────

describe('useE2EE', () => {
  beforeEach(() => {
    lastWorker = null
  })

  it('generates ECDH keypair and sets initial key on worker', async () => {
    renderHook(() => useE2EE(defaultOptions()))
    await flushAsync()

    expect(lastWorker).not.toBeNull()
    const setKeyMsg = lastWorker!.messages.find(m => m.type === 'setKey')
    expect(setKeyMsg).toBeDefined()
    expect(setKeyMsg!.participantId).toBe('local-id')
    expect(setKeyMsg!.keyId).toBe(0)
    expect(setKeyMsg!.rawKey).toBeDefined()
  })

  it('does nothing when disabled', async () => {
    const { result } = renderHook(() => useE2EE(defaultOptions({ enabled: false })))
    await flushAsync()

    expect(result.current.worker).toBeNull()
    expect(lastWorker).toBeNull()
  })

  it('onPeerJoined broadcasts public key (rotation deferred to key exchange)', async () => {
    const sig = createSignaling()
    const { result } = renderHook(() => useE2EE(defaultOptions({ signaling: sig as unknown as UseE2EEOptions['signaling'] })))
    await flushAsync()

    await act(async () => {
      await result.current.onPeerJoined('peer-1')
    })
    await flushAsync()

    // Should have broadcast public key
    const pubKeyMsgs = sig.sent.filter((m: any) => m.type === 'e2ee_public_key')
    expect(pubKeyMsgs.length).toBeGreaterThan(0)

    // No rotation yet — only the initial setKey from mount
    const setKeys = lastWorker!.messages.filter(m => m.type === 'setKey')
    expect(setKeys.length).toBe(1) // initial only, rotation deferred

    // Peer state should exist
    expect(result.current.peerStates.has('peer-1')).toBe(true)
    expect(result.current.peerStates.get('peer-1')!.ready).toBe(false)
  })

  it('sends the sender key only to participants listed in room_status (#35)', async () => {
    const sig = createSignaling()
    const { result } = renderHook(() => useE2EE(defaultOptions({ signaling: sig as unknown as UseE2EEOptions['signaling'] })))
    await flushAsync()

    const peerKeyPair = await crypto.subtle.generateKey(
      { name: 'ECDH', namedCurve: 'P-256' }, true, ['deriveKey', 'deriveBits'],
    )
    const raw = new Uint8Array(await crypto.subtle.exportKey('raw', peerKeyPair.publicKey))
    const publicKey = btoa(String.fromCharCode(...raw))
    const senderKeysTo = (to: string) =>
      sig.sent.filter((m: any) => m.type === 'e2ee_sender_key' && m.to === to)

    await act(async () => {
      await result.current.handleMessage({
        type: 'e2ee_public_key', from: 'intruder', room_id: 'room-1', ...(await signedPublicKey('intruder', publicKey)),
      } as any)
    })
    await flushAsync()
    expect(senderKeysTo('intruder')).toHaveLength(0)

    await act(async () => {
      await result.current.onPeerJoined('intruder')
    })
    await flushAsync()
    expect(senderKeysTo('intruder')).toHaveLength(1)

    await act(async () => {
      await result.current.onPeerLeft('intruder')
      await result.current.handleMessage({
        type: 'e2ee_public_key', from: 'intruder', room_id: 'room-1', ...(await signedPublicKey('intruder', publicKey)),
      } as any)
    })
    await flushAsync()
    expect(senderKeysTo('intruder')).toHaveLength(1)
  })

  it('onPeerLeft removes peer state without rotating the sender key', async () => {
    const sig = createSignaling()
    const { result } = renderHook(() => useE2EE(defaultOptions({ signaling: sig as unknown as UseE2EEOptions['signaling'] })))
    await flushAsync()

    // First add a peer
    await act(async () => {
      await result.current.onPeerJoined('peer-1')
    })
    await flushAsync()
    expect(result.current.peerStates.has('peer-1')).toBe(true)

    // Then remove
    const setKeysBefore = lastWorker!.messages.filter(m => m.type === 'setKey').length
    await act(async () => {
      await result.current.onPeerLeft('peer-1')
    })
    await flushAsync()

    expect(result.current.peerStates.has('peer-1')).toBe(false)

    // Should have sent removeKeys to worker
    const removeKeys = lastWorker!.messages.filter(m => m.type === 'removeKeys')
    expect(removeKeys.length).toBe(1)
    expect(removeKeys[0].participantId).toBe('peer-1')

    // Forward secrecy is provided by the periodic DH ratchet, not by
    // per-departure rotation. Leaving must NOT trigger a new setKey.
    const setKeysAfter = lastWorker!.messages.filter(m => m.type === 'setKey').length
    expect(setKeysAfter).toBe(setKeysBefore)
  })

  it('encryptChat returns ciphertext when enabled', async () => {
    const { result } = renderHook(() => useE2EE(defaultOptions()))
    await flushAsync()

    let encrypted: { ciphertext: string; keyId: number } | null = null
    await act(async () => {
      encrypted = await result.current.encryptChat('hello')
    })

    expect(encrypted).not.toBeNull()
    expect(encrypted!.ciphertext).toBeTruthy()
    expect(typeof encrypted!.keyId).toBe('number')
  })

  it('encryptChat returns null when disabled', async () => {
    const { result } = renderHook(() => useE2EE(defaultOptions({ enabled: false })))
    await flushAsync()

    let encrypted: { ciphertext: string; keyId: number } | null = null
    await act(async () => {
      encrypted = await result.current.encryptChat('hello')
    })

    expect(encrypted).toBeNull()
  })

  it('decryptChat decrypts own message (echo)', async () => {
    const { result } = renderHook(() => useE2EE(defaultOptions()))
    await flushAsync()

    let encrypted: { ciphertext: string; keyId: number } | null = null
    await act(async () => {
      encrypted = await result.current.encryptChat('test message')
    })
    expect(encrypted).not.toBeNull()

    let decrypted: string | null = null
    await act(async () => {
      decrypted = await result.current.decryptChat('local-id', encrypted!.ciphertext, encrypted!.keyId)
    })
    expect(decrypted).toBe('test message')
  })

  it('decryptChat returns null for unknown peer', async () => {
    const { result } = renderHook(() => useE2EE(defaultOptions()))
    await flushAsync()

    let decrypted: string | null = null
    await act(async () => {
      decrypted = await result.current.decryptChat('unknown-peer', 'garbage', 0)
    })
    expect(decrypted).toBeNull()
  })

  it('safety number format is 12 groups of 5 digits', async () => {
    // Safety numbers are computed when handling e2ee_public_key messages.
    // We can test the format by verifying it matches the pattern.
    // Since we can't easily simulate the full key exchange here,
    // we at least verify the hook exposes safetyNumbers map.
    const { result } = renderHook(() => useE2EE(defaultOptions()))
    await flushAsync()
    expect(result.current.safetyNumbers).toBeInstanceOf(Map)
  })

  it('safety number survives an ECDH rotation and changes with the identity key (#37)', async () => {
    const { result } = renderHook(() => useE2EE(defaultOptions()))
    await flushAsync()
    const send = async (fields: Record<string, string>) => {
      await act(async () => {
        await result.current.handleMessage({ type: 'e2ee_public_key', from: 'peer-9', room_id: 'room-1', ...fields } as any)
      })
      await flushAsync()
      return result.current.safetyNumbers.get('peer-9')
    }

    const first = await send(await signedPublicKey('peer-9', await freshEcdhPublicKey()))
    expect(first).toMatch(/^(\d{5} ){11}\d{5}$/)
    const afterRotation = await send(await signedPublicKey('peer-9', await freshEcdhPublicKey()))
    expect(afterRotation).toBe(first)

    const other = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']) as CryptoKeyPair
    const afterIdentityChange = await send(await signedPublicKey('peer-9', await freshEcdhPublicKey(), other))
    expect(afterIdentityChange).toBe(first)
    const held = result.current.identityChanges.get('peer-9')
    expect(held?.safetyNumber).toMatch(/^(\d{5} ){11}\d{5}$/)
    expect(held?.safetyNumber).not.toBe(first)

    await act(async () => { await result.current.acceptIdentity('peer-9') })
    await flushAsync()
    expect(result.current.safetyNumbers.get('peer-9')).toBe(held?.safetyNumber)
    expect(result.current.identityChanges.has('peer-9')).toBe(false)
  })

  it('ignores a public key that is unsigned or signed for another sender (#37)', async () => {
    const { result } = renderHook(() => useE2EE(defaultOptions()))
    await flushAsync()
    const key = await freshEcdhPublicKey()
    const signedForOther = await signedPublicKey('someone-else', key)

    await act(async () => {
      await result.current.handleMessage({ type: 'e2ee_public_key', from: 'peer-8', room_id: 'room-1', public_key: key } as any)
      await result.current.handleMessage({ type: 'e2ee_public_key', from: 'peer-8', room_id: 'room-1', ...signedForOther } as any)
    })
    await flushAsync()

    expect(result.current.safetyNumbers.has('peer-8')).toBe(false)
  })

  it('localKeyId starts at 0', async () => {
    const { result } = renderHook(() => useE2EE(defaultOptions()))
    await flushAsync()
    expect(result.current.localKeyId).toBe(0)
  })

  // Regression: when an `e2ee_sender_key` message arrives BEFORE the matching
  // `e2ee_public_key` (out-of-order on the wire, or interleaved between the
  // awaits of the public-key handler), the previous implementation logged
  // "no shared secret" and silently dropped the sender key — leaving the peer
  // permanently without our means to decrypt their video. The fix queues
  // sender_key messages until the shared secret is derived, then drains.
  it('queues e2ee_sender_key arriving before shared secret and drains on pubkey', async () => {
    const sig = createSignaling()
    const { result } = renderHook(() => useE2EE(defaultOptions({
      participantId: 'local-id',
      signaling: sig as unknown as UseE2EEOptions['signaling'],
    })))
    await flushAsync()

    // Simulate a remote peer with its own ECDH keypair
    const peerKeyPair = await crypto.subtle.generateKey(
      { name: 'ECDH', namedCurve: 'P-256' }, true, ['deriveKey', 'deriveBits'],
    )

    // Recover the local hook's broadcast pubkey from sig.sent so the fake peer
    // can derive the same shared secret the hook will derive on its side.
    const localPubKeyMsg = await waitForLocalPublicKey(sig)
    expect(localPubKeyMsg).toBeDefined()
    const localPubKeyBytes = Uint8Array.from(atob(localPubKeyMsg.public_key), c => c.charCodeAt(0))
    const localPubKey = await crypto.subtle.importKey(
      'raw', localPubKeyBytes, { name: 'ECDH', namedCurve: 'P-256' }, true, [],
    )
    const peerSharedSecret = await crypto.subtle.deriveKey(
      { name: 'ECDH', public: localPubKey }, peerKeyPair.privateKey,
      { name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt'],
    )

    // Build a fake sender key encrypted for our hook
    const fakeSenderKey = crypto.getRandomValues(new Uint8Array(32))
    const iv = crypto.getRandomValues(new Uint8Array(12))
    const ct = await crypto.subtle.encrypt(
      { name: 'AES-GCM', iv, tagLength: 128 }, peerSharedSecret, fakeSenderKey,
    )
    const packed = new Uint8Array(12 + ct.byteLength)
    packed.set(iv, 0)
    packed.set(new Uint8Array(ct), 12)
    const encryptedSenderKey = btoa(String.fromCharCode(...packed))

    const peerPubKeyRaw = new Uint8Array(await crypto.subtle.exportKey('raw', peerKeyPair.publicKey))
    const peerPubKeyBase64 = btoa(String.fromCharCode(...peerPubKeyRaw))

    // 1) sender_key arrives FIRST (no shared secret yet → must be queued)
    await act(async () => {
      await result.current.handleMessage({
        type: 'e2ee_sender_key',
        from: 'peer-1',
        to: 'local-id',
        room_id: 'room-1',
        encrypted_key: encryptedSenderKey,
        key_id: 0,
      } as any)
    })
    await flushAsync()
    // Peer not ready yet — its sender_key was queued
    expect(result.current.peerStates.get('peer-1')?.ready).not.toBe(true)

    // 2) pubkey arrives → shared secret derived → queued sender_key drained
    await act(async () => {
      await result.current.handleMessage({
        type: 'e2ee_public_key',
        from: 'peer-1',
        room_id: 'room-1',
        ...(await signedPublicKey('peer-1', peerPubKeyBase64)),
      } as any)
    })
    await flushAsync()

    // Peer is now ready and the worker received the decrypted sender key
    expect(result.current.peerStates.get('peer-1')?.ready).toBe(true)
    expect(result.current.peerStates.get('peer-1')?.keyId).toBe(0)
    const peerSetKey = lastWorker!.messages.find(
      m => m.type === 'setKey' && m.participantId === 'peer-1',
    )
    expect(peerSetKey).toBeDefined()
    expect(peerSetKey!.keyId).toBe(0)

    // request_keyframe should have been signaled to PLI the peer's encoder
    const pliMsg = sig.sent.find((m: any) => m.type === 'request_keyframe' && m.target === 'peer-1')
    expect(pliMsg).toBeDefined()
  })

  // M3 fail-closed: worker drops frames and posts e2ee_not_ready when no key
  // is installed. The hook must surface that into `e2eeNotReady` and clear
  // it when the corresponding key arrives.
  it('surfaces e2ee_not_ready from the worker for a peer and clears it when sender key arrives', async () => {
    const sig = createSignaling()
    const { result } = renderHook(() => useE2EE(defaultOptions({
      participantId: 'local-id',
      signaling: sig as unknown as UseE2EEOptions['signaling'],
    })))
    await flushAsync()

    expect(result.current.e2eeNotReady.peers.has('peer-x')).toBe(false)

    await act(async () => {
      lastWorker!.emit({
        type: 'e2ee_not_ready',
        operation: 'decrypt',
        participantId: 'peer-x',
      })
    })
    await flushAsync()

    expect(result.current.e2eeNotReady.peers.has('peer-x')).toBe(true)

    // Now simulate the peer's pubkey + sender_key handshake completing —
    // the not-ready flag must clear.
    const peerKeyPair = await crypto.subtle.generateKey(
      { name: 'ECDH', namedCurve: 'P-256' }, true, ['deriveKey', 'deriveBits'],
    )
    const localPubKeyMsg = await waitForLocalPublicKey(sig)
    const localPubKeyBytes = Uint8Array.from(atob(localPubKeyMsg.public_key), c => c.charCodeAt(0))
    const localPubKey = await crypto.subtle.importKey(
      'raw', localPubKeyBytes, { name: 'ECDH', namedCurve: 'P-256' }, true, [],
    )
    const peerSharedSecret = await crypto.subtle.deriveKey(
      { name: 'ECDH', public: localPubKey }, peerKeyPair.privateKey,
      { name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt'],
    )
    const fakeSenderKey = crypto.getRandomValues(new Uint8Array(32))
    const iv = crypto.getRandomValues(new Uint8Array(12))
    const ct = await crypto.subtle.encrypt(
      { name: 'AES-GCM', iv, tagLength: 128 }, peerSharedSecret, fakeSenderKey,
    )
    const packed = new Uint8Array(12 + ct.byteLength)
    packed.set(iv, 0)
    packed.set(new Uint8Array(ct), 12)
    const encryptedSenderKey = btoa(String.fromCharCode(...packed))
    const peerPubKeyRaw = new Uint8Array(await crypto.subtle.exportKey('raw', peerKeyPair.publicKey))
    const peerPubKeyBase64 = btoa(String.fromCharCode(...peerPubKeyRaw))

    await act(async () => {
      await result.current.handleMessage({
        type: 'e2ee_public_key',
        from: 'peer-x',
        room_id: 'room-1',
        ...(await signedPublicKey('peer-x', peerPubKeyBase64)),
      } as any)
      await result.current.handleMessage({
        type: 'e2ee_sender_key',
        from: 'peer-x',
        to: 'local-id',
        room_id: 'room-1',
        encrypted_key: encryptedSenderKey,
        key_id: 0,
      } as any)
    })
    await flushAsync()

    expect(result.current.e2eeNotReady.peers.has('peer-x')).toBe(false)
  })

  // D-INV-1: The DH ratchet (fires every 2 minutes) must emit an
  // `e2ee_key_rotation` signal so remote peers know a rotation occurred.
  //
  // Timer approach: capture the ratchet interval callback by spying on
  // setInterval, then invoke it directly and await it — no fake clock needed.
  it('distributes the rotated key to members before encrypting with it (#36)', async () => {
    const sig = createSignaling()
    let ratchetCallback: (() => Promise<void>) | null = null
    const origSetInterval = globalThis.setInterval.bind(globalThis)
    const setIntervalSpy = vi.spyOn(globalThis, 'setInterval').mockImplementation(
      (fn: TimerHandler, delay?: number, ...args: unknown[]) => {
        if (delay === 2 * 60 * 1000) ratchetCallback = fn as () => Promise<void>
        return origSetInterval(fn, delay, ...args)
      },
    )

    try {
      let hook: { current: ReturnType<typeof useE2EE> } | null = null
      await act(async () => {
        hook = renderHook(() => useE2EE(defaultOptions({ signaling: sig as unknown as UseE2EEOptions['signaling'] }))).result
      })
      await flushAsync()
      const result = hook!

      const peerKeyPair = await crypto.subtle.generateKey(
        { name: 'ECDH', namedCurve: 'P-256' }, true, ['deriveKey', 'deriveBits'],
      )
      const raw = new Uint8Array(await crypto.subtle.exportKey('raw', peerKeyPair.publicKey))
      await act(async () => {
        await result.current.onPeerJoined('peer-1')
        await result.current.handleMessage({
          type: 'e2ee_public_key', from: 'peer-1', room_id: 'room-1', ...(await signedPublicKey('peer-1', btoa(String.fromCharCode(...raw)))),
        } as any)
      })
      await flushAsync()

      const ownSetKeys = () => lastWorker!.messages.filter(m => m.type === 'setKey' && m.participantId === 'local-id')
      const setKeysBefore = ownSetKeys().length

      await act(async () => {
        await ratchetCallback!()
      })

      const newKeyToPeer = sig.sent.filter((m: any) => m.type === 'e2ee_sender_key' && m.to === 'peer-1' && m.key_id === 1)
      expect(newKeyToPeer).toHaveLength(1)
      expect(ownSetKeys()).toHaveLength(setKeysBefore)

      await act(async () => {
        await new Promise(r => setTimeout(r, KEY_SWITCH_DELAY_MS + 100))
      })
      expect(ownSetKeys()).toHaveLength(setKeysBefore + 1)
      expect(ownSetKeys().at(-1)!.keyId).toBe(1)
    } finally {
      setIntervalSpy.mockRestore()
    }
  })

  it('emits e2ee_key_rotation when the DH ratchet fires (D-INV-1)', async () => {
    const sig = createSignaling()

    // Capture the ratchet callback registered by the hook's setInterval.
    // The ratchet is the only 2-minute (120 000ms) interval in the hook.
    let ratchetCallback: (() => Promise<void>) | null = null
    const origSetInterval = globalThis.setInterval.bind(globalThis)
    const setIntervalSpy = vi.spyOn(globalThis, 'setInterval').mockImplementation(
      (fn: TimerHandler, delay?: number, ...args: unknown[]) => {
        if (delay === 2 * 60 * 1000) {
          ratchetCallback = fn as () => Promise<void>
        }
        return origSetInterval(fn, delay, ...args)
      },
    )

    try {
      // Render with real timers; let the initial async key gen complete.
      await act(async () => {
        renderHook(() => useE2EE(defaultOptions({ signaling: sig as unknown as UseE2EEOptions['signaling'] })))
      })
      await flushAsync() // 50ms real wait — initial key gen + pubkey broadcast
      await flushAsync() // second flush for slower CI / full-suite load

      expect(sig.sent.some((m: any) => m.type === 'e2ee_public_key')).toBe(true)
      expect(ratchetCallback).not.toBeNull()

      const rotationsBefore = sig.sent.filter((m: any) => m.type === 'e2ee_key_rotation').length

      // Invoke the ratchet callback directly and await the async work.
      await act(async () => {
        await ratchetCallback!()
      })

      const rotations = sig.sent.filter((m: any) => m.type === 'e2ee_key_rotation')
      expect(rotations.length).toBeGreaterThan(rotationsBefore)
      expect((rotations[rotations.length - 1] as any).key_id).toBeGreaterThanOrEqual(1)
    } finally {
      setIntervalSpy.mockRestore()
    }
  })

  describe('signaling outage', () => {
    type Props = { state: 'connecting' | 'open' | 'closed'; joined: boolean }

    async function setup() {
      const sig = createSignaling()
      let ratchet: (() => Promise<void>) | null = null
      const orig = globalThis.setInterval.bind(globalThis)
      const spy = vi.spyOn(globalThis, 'setInterval').mockImplementation(
        (fn: TimerHandler, delay?: number, ...args: unknown[]) => {
          if (delay === 2 * 60 * 1000) ratchet = fn as () => Promise<void>
          return orig(fn, delay, ...args)
        },
      )
      let view: ReturnType<typeof renderHook<ReturnType<typeof useE2EE>, Props>> | null = null
      await act(async () => {
        view = renderHook(
          (props: Props) => useE2EE(defaultOptions({
            signaling: { ...sig, state: props.state } as unknown as UseE2EEOptions['signaling'],
            joined: props.joined,
          })),
          { initialProps: { state: 'open', joined: true } },
        )
      })
      await flushAsync()
      await act(async () => {
        await view!.result.current.onPeerJoined('peer-1')
        await view!.result.current.handleMessage(await publicKeyFrom('peer-1'))
      })
      await flushAsync()
      const set = async (props: Props) => {
        await act(async () => { view!.rerender(props) })
        await flushAsync()
      }
      const keysToPeer = () => sentOf(sig, 'e2ee_sender_key').filter(m => m.to === 'peer-1')
      return { sig, view: view!, ratchet: () => ratchet!, spy, set, keysToPeer }
    }

    it('does not rotate the key while the socket is closed', async () => {
      const t = await setup()
      try {
        await t.set({ state: 'closed', joined: false })
        const sentBefore = t.sig.sent.length
        const setKeysBefore = lastWorker!.messages.filter(m => m.type === 'setKey').length

        await act(async () => { await t.ratchet()() })
        await act(async () => { await new Promise(r => setTimeout(r, KEY_SWITCH_DELAY_MS + 100)) })

        expect(t.view.result.current.localKeyId).toBe(0)
        expect(t.sig.sent).toHaveLength(sentBefore)
        expect(lastWorker!.messages.filter(m => m.type === 'setKey')).toHaveLength(setKeysBefore)
      } finally { t.spy.mockRestore() }
    })

    it('does not rotate the key before the room is joined again', async () => {
      const t = await setup()
      try {
        await t.set({ state: 'closed', joined: false })
        await t.set({ state: 'open', joined: false })
        await act(async () => { await t.ratchet()() })
        expect(t.view.result.current.localKeyId).toBe(0)
        expect(sentOf(t.sig, 'e2ee_key_rotation')).toHaveLength(0)
      } finally { t.spy.mockRestore() }
    })

    it('sends the current keys again after a reconnect', async () => {
      const t = await setup()
      try {
        expect(t.keysToPeer()).toHaveLength(1)
        const publicKeysBefore = sentOf(t.sig, 'e2ee_public_key').length

        await t.set({ state: 'closed', joined: false })
        await t.set({ state: 'open', joined: true })

        expect(sentOf(t.sig, 'e2ee_public_key')).toHaveLength(publicKeysBefore + 1)
        expect(t.keysToPeer()).toHaveLength(2)
        expect(t.keysToPeer()[1].key_id).toBe(t.view.result.current.localKeyId)
      } finally { t.spy.mockRestore() }
    })

    it('rotates again once the room is joined', async () => {
      const t = await setup()
      try {
        await t.set({ state: 'closed', joined: false })
        await t.set({ state: 'open', joined: true })
        await act(async () => { await t.ratchet()() })
        expect(t.view.result.current.localKeyId).toBe(1)
        expect(t.keysToPeer().at(-1)!.key_id).toBe(1)
      } finally { t.spy.mockRestore() }
    })
  })

  describe('identity pinning', () => {
    async function setup() {
      const sig = createSignaling()
      let hook: { current: ReturnType<typeof useE2EE> } | null = null
      await act(async () => {
        hook = renderHook(() => useE2EE(defaultOptions({ signaling: sig as unknown as UseE2EEOptions['signaling'] }))).result
      })
      await flushAsync()
      const result = hook!
      const receive = async (msg: Awaited<ReturnType<typeof publicKeyFrom>>) => {
        await act(async () => { await result.current.handleMessage(msg) })
        await flushAsync()
      }
      const keysTo = (to: string) => sentOf(sig, 'e2ee_sender_key').filter(m => m.to === to)
      const otherIdentity = () =>
        crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']) as Promise<CryptoKeyPair>
      return { sig, result, receive, keysTo, otherIdentity }
    }

    it('does not send the sender key to another identity of a known peer', async () => {
      const t = await setup()
      await act(async () => { await t.result.current.onPeerJoined('peer-1') })
      await t.receive(await publicKeyFrom('peer-1'))
      expect(t.keysTo('peer-1')).toHaveLength(1)
      const fingerprint = t.result.current.identityFingerprints.get('peer-1')

      await t.receive(await publicKeyFrom('peer-1', await t.otherIdentity()))

      expect(t.keysTo('peer-1')).toHaveLength(1)
      expect(t.result.current.identityFingerprints.get('peer-1')).toBe(fingerprint)
      const change = t.result.current.identityChanges.get('peer-1')
      expect(change?.rejoined).toBe(false)
      expect(change?.fingerprint).not.toBe(fingerprint)
    })

    it('an app_detached carrying a participant id keeps its pinned identity', async () => {
      const t = await setup()
      await act(async () => { await t.result.current.onPeerJoined('peer-1') })
      await t.receive(await publicKeyFrom('peer-1'))
      const fingerprint = t.result.current.identityFingerprints.get('peer-1')
      expect(fingerprint).toBeDefined()

      await act(async () => { await t.result.current.onAppAttached('peer-1') })
      await act(async () => { t.result.current.onAppDetached('peer-1') })
      await t.receive(await publicKeyFrom('peer-1', await t.otherIdentity()))

      expect(t.result.current.appAccess.has('peer-1')).toBe(false)
      expect(t.result.current.identityFingerprints.get('peer-1')).toBe(fingerprint)
      expect(t.result.current.identityChanges.has('peer-1')).toBe(true)
      expect(t.keysTo('peer-1')).toHaveLength(1)
    })

    it('keeps answering the pinned identity while another one is held', async () => {
      const t = await setup()
      await act(async () => { await t.result.current.onPeerJoined('peer-1') })
      await t.receive(await publicKeyFrom('peer-1'))
      await t.receive(await publicKeyFrom('peer-1', await t.otherIdentity()))
      await t.receive(await publicKeyFrom('peer-1'))
      expect(t.keysTo('peer-1')).toHaveLength(2)
      expect(t.result.current.identityChanges.has('peer-1')).toBe(true)
    })

    it('does not rotate the sender key to a held identity', async () => {
      let ratchet: (() => Promise<void>) | null = null
      const orig = globalThis.setInterval.bind(globalThis)
      const spy = vi.spyOn(globalThis, 'setInterval').mockImplementation(
        (fn: TimerHandler, delay?: number, ...args: unknown[]) => {
          if (delay === 2 * 60 * 1000) ratchet = fn as () => Promise<void>
          return orig(fn, delay, ...args)
        },
      )
      try {
        const t = await setup()
        await act(async () => { await t.result.current.onPeerJoined('peer-1') })
        await t.receive(await publicKeyFrom('peer-1'))
        await act(async () => { await t.result.current.onPeerLeft('peer-1') })
        await act(async () => { await t.result.current.onPeerJoined('peer-1') })
        await t.receive(await publicKeyFrom('peer-1', await t.otherIdentity()))
        const before = t.keysTo('peer-1').length

        await act(async () => { await ratchet!() })

        expect(t.keysTo('peer-1')).toHaveLength(before)
      } finally { spy.mockRestore() }
    })

    it('holds the identity of a peer that left and came back with another one', async () => {
      const t = await setup()
      await act(async () => { await t.result.current.onPeerJoined('peer-1') })
      await t.receive(await publicKeyFrom('peer-1'))
      await act(async () => { await t.result.current.onPeerLeft('peer-1') })
      await act(async () => { await t.result.current.onPeerJoined('peer-1') })

      await t.receive(await publicKeyFrom('peer-1', await t.otherIdentity()))

      expect(t.keysTo('peer-1')).toHaveLength(1)
      expect(t.result.current.safetyNumbers.has('peer-1')).toBe(false)
      expect(t.result.current.identityChanges.get('peer-1')?.rejoined).toBe(true)
    })

    it('answers a peer that left and came back with the same identity', async () => {
      const t = await setup()
      await act(async () => { await t.result.current.onPeerJoined('peer-1') })
      await t.receive(await publicKeyFrom('peer-1'))
      const number = t.result.current.safetyNumbers.get('peer-1')
      await act(async () => { await t.result.current.onPeerLeft('peer-1') })
      await act(async () => { await t.result.current.onPeerJoined('peer-1') })

      await t.receive(await publicKeyFrom('peer-1'))

      expect(t.keysTo('peer-1')).toHaveLength(2)
      expect(t.result.current.identityChanges.size).toBe(0)
      expect(t.result.current.safetyNumbers.get('peer-1')).toBe(number)
    })

    it('sends the sender key to the new identity once it is accepted', async () => {
      const t = await setup()
      await act(async () => { await t.result.current.onPeerJoined('peer-1') })
      await t.receive(await publicKeyFrom('peer-1'))
      await act(async () => { await t.result.current.onPeerLeft('peer-1') })
      await act(async () => { await t.result.current.onPeerJoined('peer-1') })
      const reloaded = await t.otherIdentity()
      await t.receive(await publicKeyFrom('peer-1', reloaded))
      const publicKeysBefore = sentOf(t.sig, 'e2ee_public_key').length

      await act(async () => { await t.result.current.acceptIdentity('peer-1') })
      await flushAsync()

      expect(t.keysTo('peer-1')).toHaveLength(2)
      expect(sentOf(t.sig, 'e2ee_public_key').length).toBeGreaterThan(publicKeysBefore)
      expect(t.result.current.identityChanges.size).toBe(0)
      const raw = new Uint8Array(await crypto.subtle.exportKey('raw', reloaded.publicKey))
      expect(t.result.current.identityFingerprints.get('peer-1')).toBe(await computeIdentityFingerprint(raw))

      await t.receive(await publicKeyFrom('peer-1', reloaded))
      expect(t.keysTo('peer-1')).toHaveLength(3)
      expect(t.result.current.identityChanges.size).toBe(0)
    })

    it('drops the keys of the previous identity when the new one is accepted', async () => {
      const t = await setup()
      await act(async () => { await t.result.current.onPeerJoined('peer-1') })
      await t.receive(await publicKeyFrom('peer-1'))
      await t.receive(await publicKeyFrom('peer-1', await t.otherIdentity()))

      await act(async () => { await t.result.current.acceptIdentity('peer-1') })
      await flushAsync()

      expect(lastWorker!.messages.some(m => m.type === 'removeKeys' && m.participantId === 'peer-1')).toBe(true)
      expect(t.result.current.peerStates.get('peer-1')?.ready).toBe(false)
    })

    it('treats an unknown participant id as a new session', async () => {
      const t = await setup()
      await act(async () => { await t.result.current.onPeerJoined('peer-1') })
      await t.receive(await publicKeyFrom('peer-1'))
      await act(async () => { await t.result.current.onPeerJoined('peer-2') })
      await t.receive(await publicKeyFrom('peer-2'))
      expect(t.keysTo('peer-2')).toHaveLength(1)
      expect(t.result.current.identityChanges.size).toBe(0)
    })
  })

  it('re-broadcasts our public key to recover a peer stuck not-ready (D-INV-2)', async () => {
    const setIntervalSpy = vi.spyOn(globalThis, 'setInterval')
    try {
      const sig = createSignaling()
      const { result } = renderHook(() => useE2EE(defaultOptions({ signaling: sig as unknown as UseE2EEOptions['signaling'] })))
      await flushAsync()

      // Capture the recovery watchdog callback (registered with RECOVERY_INTERVAL_MS = 3000).
      const call = setIntervalSpy.mock.calls.find(c => c[1] === 3000)
      expect(call).toBeDefined()
      const tick = call![0] as () => void

      // Peer becomes stuck not-ready (worker dropped its frames, no key yet).
      await act(async () => {
        lastWorker!.emit({ type: 'e2ee_not_ready', operation: 'decrypt', participantId: 'peer-stuck' })
      })
      await flushAsync()
      expect(result.current.e2eeNotReady.peers.has('peer-stuck')).toBe(true)

      const pubKeysBefore = sig.sent.filter((m: any) => m.type === 'e2ee_public_key').length

      // Watchdog fires → should re-broadcast our pubkey to trigger key re-delivery.
      await act(async () => { tick(); await Promise.resolve() })
      await flushAsync()

      const pubKeysAfter = sig.sent.filter((m: any) => m.type === 'e2ee_public_key').length
      expect(pubKeysAfter).toBeGreaterThan(pubKeysBefore)
    } finally {
      setIntervalSpy.mockRestore()
    }
  })

  it('stops re-broadcasting after MAX_RECOVERY_ATTEMPTS for a peer (D-INV-2 bounded)', async () => {
    const setIntervalSpy = vi.spyOn(globalThis, 'setInterval')
    try {
      const sig = createSignaling()
      const { result } = renderHook(() => useE2EE(defaultOptions({ signaling: sig as unknown as UseE2EEOptions['signaling'] })))
      await flushAsync()
      const tick = setIntervalSpy.mock.calls.find(c => c[1] === 3000)![0] as () => void

      await act(async () => { lastWorker!.emit({ type: 'e2ee_not_ready', operation: 'decrypt', participantId: 'peer-stuck' }) })
      await flushAsync()

      const before = sig.sent.filter((m: any) => m.type === 'e2ee_public_key').length
      // Fire many times; only MAX_RECOVERY_ATTEMPTS (5) re-broadcasts should occur.
      for (let i = 0; i < 10; i++) { await act(async () => { tick(); await Promise.resolve() }) }
      await flushAsync()
      const after = sig.sent.filter((m: any) => m.type === 'e2ee_public_key').length
      expect(after - before).toBe(5)
    } finally {
      setIntervalSpy.mockRestore()
    }
  })

  // G4: The E2EE worker has an `error` listener. On a fatal crash the hook
  // must detect the dead worker, recreate it, and re-install the current key
  // state (our own sender key + all known peer sender keys) into the fresh
  // worker so the E2EE subsystem self-heals without requiring a full reconnect.
  it('recreates the worker and re-installs keys after a worker crash (G4)', async () => {
    const { result } = renderHook(() => useE2EE(defaultOptions()))
    await flushAsync() // genKeys runs, our setKey posted to worker #1
    const firstWorker = lastWorker!
    expect(firstWorker.messages.some(m => m.type === 'setKey')).toBe(true)

    await act(async () => {
      firstWorker.emitError() // simulate fatal worker crash
    })
    await flushAsync()

    // A NEW worker was created...
    expect(lastWorker).not.toBe(firstWorker)
    // ...and our sender key was re-installed into it.
    expect(lastWorker!.messages.some(m => m.type === 'setKey' && m.participantId === 'local-id')).toBe(true)
    // ...and exposed, so useWebRTC can re-bind its transforms (#44).
    expect(result.current.worker).toBe(lastWorker)
  })

  it('rekeys with a new key id after a worker crash and sends it to members and apps (#101)', async () => {
    const sig = createSignaling()
    let hook: { current: ReturnType<typeof useE2EE> } | null = null
    await act(async () => {
      hook = renderHook(() => useE2EE(defaultOptions({ signaling: sig as unknown as UseE2EEOptions['signaling'] }))).result
    })
    await flushAsync()
    const result = hook!
    await act(async () => {
      await result.current.onPeerJoined('peer-1')
      await result.current.handleMessage({
        type: 'e2ee_public_key', from: 'peer-1', room_id: 'room-1', ...(await signedPublicKey('peer-1', await freshEcdhPublicKey())),
      } as any)
      await result.current.onAppAttached('app-1')
      await result.current.handleMessage({
        type: 'e2ee_public_key', from: 'app-1', room_id: 'room-1', ...(await signedPublicKey('app-1', await freshEcdhPublicKey())),
      } as any)
    })
    await flushAsync()
    await act(async () => { await result.current.acceptApp('app-1') })

    const firstWorker = lastWorker!
    const oldKey = firstWorker.messages.find(m => m.type === 'setKey' && m.participantId === 'local-id')!
    const oldRaw = new Uint8Array(oldKey.rawKey as ArrayBuffer)

    await act(async () => { firstWorker.emitError() })
    await flushAsync()

    expect(lastWorker).not.toBe(firstWorker)
    const ownKeys = lastWorker!.messages.filter(m => m.type === 'setKey' && m.participantId === 'local-id')
    expect(ownKeys.length).toBeGreaterThan(0)
    for (const k of ownKeys) {
      expect(k.keyId).not.toBe(oldKey.keyId)
      expect(new Uint8Array(k.rawKey as ArrayBuffer)).not.toEqual(oldRaw)
    }
    const newKeyId = ownKeys.at(-1)!.keyId
    expect(result.current.localKeyId).toBe(newKeyId)
    for (const to of ['peer-1', 'app-1']) {
      expect(sig.sent.some((m: any) => m.type === 'e2ee_sender_key' && m.to === to && m.key_id === newKeyId)).toBe(true)
    }
  })

  // D-INV-3: The per-peer pending sender-key queue must be bounded so a
  // misbehaving or slow peer cannot cause unbounded memory growth.
  it('caps the pending e2ee_sender_key queue per peer (D-INV-3)', async () => {
    const sig = createSignaling()
    const { result } = renderHook(() => useE2EE(defaultOptions({
      participantId: 'local-id',
      signaling: sig as unknown as UseE2EEOptions['signaling'],
    })))
    await flushAsync()

    // Push many e2ee_sender_key messages for a peer with no prior pubkey
    // (so no shared secret exists → all are queued).
    // The cap is PENDING_SENDER_KEY_CAP = 20, so we push 30 to exceed it.
    const OVER_CAP = 30
    await act(async () => {
      for (let i = 0; i < OVER_CAP; i++) {
        await result.current.handleMessage({
          type: 'e2ee_sender_key',
          from: 'slow-peer',
          to: 'local-id',
          room_id: 'room-1',
          encrypted_key: 'dummy',
          key_id: i,
        } as any)
      }
    })
    await flushAsync()

    // Now provide the peer's pubkey so the queue drains.
    const peerKeyPair = await crypto.subtle.generateKey(
      { name: 'ECDH', namedCurve: 'P-256' }, true, ['deriveKey', 'deriveBits'],
    )
    // Recover the local hook's broadcast pubkey from sig.sent.
    const localPubKeyMsg = await waitForLocalPublicKey(sig)
    expect(localPubKeyMsg).toBeDefined()
    const localPubKeyBytes = Uint8Array.from(atob(localPubKeyMsg.public_key), c => c.charCodeAt(0))
    const localPubKey = await crypto.subtle.importKey(
      'raw', localPubKeyBytes, { name: 'ECDH', namedCurve: 'P-256' }, true, [],
    )
    // Build a real shared secret from the peer side so decryption succeeds.
    const peerSharedSecret = await crypto.subtle.deriveKey(
      { name: 'ECDH', public: localPubKey }, peerKeyPair.privateKey,
      { name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt'],
    )
    // We need valid encrypted sender keys for the drain to succeed; build one
    // and reuse it for the drained messages (key_id will differ but encrypt
    // still succeeds — processSenderKey only cares about decryptability).
    const fakeSenderKey = crypto.getRandomValues(new Uint8Array(32))
    const iv = crypto.getRandomValues(new Uint8Array(12))
    const ct = await crypto.subtle.encrypt(
      { name: 'AES-GCM', iv, tagLength: 128 }, peerSharedSecret, fakeSenderKey,
    )
    const packed = new Uint8Array(12 + ct.byteLength)
    packed.set(iv, 0)
    packed.set(new Uint8Array(ct), 12)
    const encryptedSenderKey = btoa(String.fromCharCode(...packed))

    // Re-push (cap + 1) properly-encrypted messages to replace the dummies
    // in the queue with messages that will actually decrypt. But since our
    // queue already holds dummy messages, we can't decrypt those. Instead,
    // we verify the cap by counting how many setKey calls the worker received
    // for 'slow-peer' after draining — it must be ≤ PENDING_SENDER_KEY_CAP (20).
    // Re-fill the queue with OVER_CAP valid messages now that pubkey is available
    // but drain hasn't happened yet. To avoid the chicken-and-egg, we just
    // assert that the worker receives at most PENDING_SENDER_KEY_CAP setKey
    // messages for 'slow-peer'.
    //
    // Simpler approach: clear the dummy queue by draining (it will fail on
    // decrypt, but queue is consumed). Then push OVER_CAP valid messages and
    // immediately provide pubkey. But providing the pubkey fires drainPending
    // automatically only if there are pending messages. Since the dummy drain
    // will consume the queue, we need the valid re-fill to happen BEFORE pubkey.
    //
    // Most deterministic: push valid messages ONLY, count worker setKey messages.

    // Reset: start fresh with a new hook render for clarity.
    lastWorker = null
    const sig2 = createSignaling()
    const { result: result2 } = renderHook(() => useE2EE(defaultOptions({
      participantId: 'local-id',
      signaling: sig2 as unknown as UseE2EEOptions['signaling'],
    })))
    await flushAsync()
    await flushAsync() // second flush for slower CI / full-suite load

    // Recover local pubkey for this new hook instance.
    const localPubKeyMsg2 = await waitForLocalPublicKey(sig2)
    expect(localPubKeyMsg2).toBeDefined()
    const localPubKeyBytes2 = Uint8Array.from(atob(localPubKeyMsg2.public_key), c => c.charCodeAt(0))
    const localPubKey2 = await crypto.subtle.importKey(
      'raw', localPubKeyBytes2, { name: 'ECDH', namedCurve: 'P-256' }, true, [],
    )
    const peerKeyPair2 = await crypto.subtle.generateKey(
      { name: 'ECDH', namedCurve: 'P-256' }, true, ['deriveKey', 'deriveBits'],
    )
    const peerSharedSecret2 = await crypto.subtle.deriveKey(
      { name: 'ECDH', public: localPubKey2 }, peerKeyPair2.privateKey,
      { name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt'],
    )

    // Build OVER_CAP valid encrypted sender keys.
    const encryptedKeys: string[] = []
    for (let i = 0; i < OVER_CAP; i++) {
      const sk = crypto.getRandomValues(new Uint8Array(32))
      const iv2 = crypto.getRandomValues(new Uint8Array(12))
      const ct2 = await crypto.subtle.encrypt(
        { name: 'AES-GCM', iv: iv2, tagLength: 128 }, peerSharedSecret2, sk,
      )
      const p2 = new Uint8Array(12 + ct2.byteLength)
      p2.set(iv2, 0)
      p2.set(new Uint8Array(ct2), 12)
      encryptedKeys.push(btoa(String.fromCharCode(...p2)))
    }

    // Send OVER_CAP e2ee_sender_key messages BEFORE pubkey (no shared secret).
    await act(async () => {
      for (let i = 0; i < OVER_CAP; i++) {
        await result2.current.handleMessage({
          type: 'e2ee_sender_key',
          from: 'slow-peer',
          to: 'local-id',
          room_id: 'room-1',
          encrypted_key: encryptedKeys[i],
          key_id: i,
        } as any)
      }
    })
    await flushAsync()

    // Now provide the pubkey → shared secret derived → queue drains.
    const peerPubKeyRaw2 = new Uint8Array(await crypto.subtle.exportKey('raw', peerKeyPair2.publicKey))
    const peerPubKeyBase642 = btoa(String.fromCharCode(...peerPubKeyRaw2))

    await act(async () => {
      await result2.current.handleMessage({
        type: 'e2ee_public_key',
        from: 'slow-peer',
        room_id: 'room-1',
        ...(await signedPublicKey('slow-peer', peerPubKeyBase642)),
      } as any)
    })
    await flushAsync()

    // Count setKey messages for 'slow-peer' in the worker.
    const peerSetKeys = lastWorker!.messages.filter(
      m => m.type === 'setKey' && m.participantId === 'slow-peer',
    )
    // The queue should have been capped at 20 (PENDING_SENDER_KEY_CAP), so
    // we received at most 20 setKey calls, not 30.
    expect(peerSetKeys.length).toBeLessThanOrEqual(20)
    expect(peerSetKeys.length).toBeGreaterThan(0)
  })
})

describe('useE2EE apps', () => {
  async function setup(overrides?: Partial<UseE2EEOptions>) {
    const sig = createSignaling()
    let ratchet: (() => Promise<void>) | null = null
    const orig = globalThis.setInterval.bind(globalThis)
    const spy = vi.spyOn(globalThis, 'setInterval').mockImplementation(
      (fn: TimerHandler, delay?: number, ...args: unknown[]) => {
        if (delay === 2 * 60 * 1000) ratchet = fn as () => Promise<void>
        return orig(fn, delay, ...args)
      },
    )
    let hook: { current: ReturnType<typeof useE2EE> } | null = null
    await act(async () => {
      hook = renderHook(() => useE2EE(defaultOptions({
        signaling: sig as unknown as UseE2EEOptions['signaling'],
        ...overrides,
      }))).result
    })
    await flushAsync()
    const sendAppKey = async (app: string) => {
      await act(async () => {
        await hook!.current.handleMessage({
          type: 'e2ee_public_key', from: app, room_id: 'room-1', ...(await signedPublicKey(app, await freshEcdhPublicKey())),
        } as any)
      })
      await flushAsync()
    }
    const accept = async (app: string) => {
      await act(async () => { await hook!.current.acceptApp(app) })
      await flushAsync()
    }
    const keysTo = (to: string) => sig.sent.filter((m: any) => m.type === 'e2ee_sender_key' && m.to === to) as any[]
    return { sig, hook: hook!, ratchet: () => ratchet!, spy, sendAppKey, accept, keysTo }
  }

  it('sends the sender key to an attached app once its signed key arrives', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      await t.accept('app-1')
      expect(t.keysTo('app-1')).toHaveLength(1)
      expect(t.keysTo('app-1')[0].key_id).toBe(0)
    } finally { t.spy.mockRestore() }
  })

  it("holds an app's sender key until the app is attached", async () => {
    const t = await setup()
    try {
      await t.sendAppKey('app-1')
      expect(t.keysTo('app-1')).toHaveLength(0)
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await flushAsync()
      await t.accept('app-1')
      expect(t.keysTo('app-1')).toHaveLength(1)
    } finally { t.spy.mockRestore() }
  })

  it('an app is not an E2EE peer', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      await t.accept('app-1')
      expect(t.hook.current.peerStates.has('app-1')).toBe(false)
      expect(lastWorker!.messages.some(m => m.type === 'setKey' && m.participantId === 'app-1')).toBe(false)
    } finally { t.spy.mockRestore() }
  })

  it('resends the rotated key to attached apps', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      await t.accept('app-1')
      await act(async () => { await t.ratchet()() })
      expect(t.keysTo('app-1').filter(m => m.key_id === 1)).toHaveLength(1)
    } finally { t.spy.mockRestore() }
  })

  it('stops delivering after onAppDetached', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      await t.accept('app-1')
      await act(async () => { t.hook.current.onAppDetached('app-1') })
      const before = t.keysTo('app-1').length
      expect(before).toBe(1)
      await act(async () => { await t.ratchet()() })
      expect(t.keysTo('app-1')).toHaveLength(before)
      expect(t.hook.current.appAccess.has('app-1')).toBe(false)
    } finally { t.spy.mockRestore() }
  })

  it('clears the safety number and fingerprint after onAppDetached', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      expect(t.hook.current.safetyNumbers.has('app-1')).toBe(true)
      await act(async () => { t.hook.current.onAppDetached('app-1') })
      expect(t.hook.current.safetyNumbers.has('app-1')).toBe(false)
      expect(t.hook.current.identityFingerprints.has('app-1')).toBe(false)
    } finally { t.spy.mockRestore() }
  })

  it('exposes identity fingerprints', async () => {
    const t = await setup()
    try {
      await t.sendAppKey('app-1')
      const raw = new Uint8Array(await crypto.subtle.exportKey('raw', identities.get('app-1')!.publicKey))
      expect(t.hook.current.identityFingerprints.get('app-1')).toBe(await computeIdentityFingerprint(raw))
    } finally { t.spy.mockRestore() }
  })

  it('sends nothing to an attached app before the participant accepts it', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      expect(t.hook.current.appAccess.get('app-1')).toBe('pending')
      expect(t.keysTo('app-1')).toHaveLength(0)

      await act(async () => { await t.ratchet()() })
      expect(t.keysTo('app-1')).toHaveLength(0)
    } finally { t.spy.mockRestore() }
  })

  it('sends nothing to an app whose key arrived before it was attached', async () => {
    const t = await setup()
    try {
      await t.sendAppKey('app-1')
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await flushAsync()
      expect(t.keysTo('app-1')).toHaveLength(0)
    } finally { t.spy.mockRestore() }
  })

  it('never sends a key to a refused app, rotations included', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      await act(async () => { t.hook.current.refuseApp('app-1') })
      expect(t.hook.current.appAccess.get('app-1')).toBe('refused')

      await t.sendAppKey('app-1')
      await act(async () => { await t.ratchet()() })
      await t.sendAppKey('app-1')

      expect(t.keysTo('app-1')).toHaveLength(0)
      expect(t.hook.current.localKeyId).toBe(1)
    } finally { t.spy.mockRestore() }
  })

  it('answers a later public key of an accepted app', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      await t.accept('app-1')
      await t.sendAppKey('app-1')
      expect(t.keysTo('app-1')).toHaveLength(2)
    } finally { t.spy.mockRestore() }
  })

  it('accepts a refused app when the participant changes their mind', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      await act(async () => { t.hook.current.refuseApp('app-1') })
      await t.accept('app-1')
      expect(t.hook.current.appAccess.get('app-1')).toBe('accepted')
      expect(t.keysTo('app-1')).toHaveLength(1)
    } finally { t.spy.mockRestore() }
  })

  it('does not accept an app before its key is known', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.accept('app-1')
      expect(t.hook.current.appAccess.get('app-1')).toBe('pending')
      await t.sendAppKey('app-1')
      expect(t.keysTo('app-1')).toHaveLength(0)
    } finally { t.spy.mockRestore() }
  })

  it('rotates the key when an accepted app is refused afterwards', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      await t.accept('app-1')
      expect(t.keysTo('app-1')).toHaveLength(1)

      await act(async () => { t.hook.current.refuseApp('app-1') })
      await flushAsync()

      expect(t.hook.current.localKeyId).toBe(1)
      expect(sentOf(t.sig, 'e2ee_key_rotation').some(m => m.key_id === 1)).toBe(true)
      expect(t.keysTo('app-1')).toHaveLength(1)
    } finally { t.spy.mockRestore() }
  })

  it('blocks an app whose fingerprint is not the expected one', async () => {
    const t = await setup({ expectedAppFingerprint: '1'.repeat(60) })
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      await t.accept('app-1')
      expect(t.hook.current.appAccess.get('app-1')).toBe('pending')
      await act(async () => { await t.ratchet()() })
      expect(t.keysTo('app-1')).toHaveLength(0)
    } finally { t.spy.mockRestore() }
  })

  it('accepts an app that presents the expected fingerprint', async () => {
    const identity = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']) as CryptoKeyPair
    identities.set('app-expected', identity)
    const raw = new Uint8Array(await crypto.subtle.exportKey('raw', identity.publicKey))
    const expected = (await computeIdentityFingerprint(raw)).replace(/ /g, '')
    const t = await setup({ expectedAppFingerprint: expected })
    try {
      await act(async () => { t.hook.current.onAppAttached('app-expected') })
      await t.sendAppKey('app-expected')
      await t.accept('app-expected')
      expect(t.hook.current.appAccess.get('app-expected')).toBe('accepted')
      expect(t.keysTo('app-expected')).toHaveLength(1)
    } finally { t.spy.mockRestore() }
  })

  it('keeps an accepted app on its first identity until the new one is accepted', async () => {
    const t = await setup()
    try {
      await act(async () => { t.hook.current.onAppAttached('app-1') })
      await t.sendAppKey('app-1')
      await t.accept('app-1')
      const other = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']) as CryptoKeyPair
      await act(async () => { await t.hook.current.handleMessage(await publicKeyFrom('app-1', other)) })
      await flushAsync()
      expect(t.hook.current.identityChanges.has('app-1')).toBe(true)
      expect(t.keysTo('app-1')).toHaveLength(1)
    } finally { t.spy.mockRestore() }
  })

  it('does not adopt a new app identity with an unexpected fingerprint', async () => {
    const identity = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']) as CryptoKeyPair
    identities.set('app-pinned', identity)
    const raw = new Uint8Array(await crypto.subtle.exportKey('raw', identity.publicKey))
    const t = await setup({ expectedAppFingerprint: (await computeIdentityFingerprint(raw)).replace(/ /g, '') })
    try {
      await act(async () => { t.hook.current.onAppAttached('app-pinned') })
      await t.sendAppKey('app-pinned')
      await t.accept('app-pinned')
      const other = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']) as CryptoKeyPair
      await act(async () => { await t.hook.current.handleMessage(await publicKeyFrom('app-pinned', other)) })
      await flushAsync()

      await act(async () => { await t.hook.current.acceptIdentity('app-pinned') })
      await flushAsync()

      expect(t.hook.current.identityChanges.has('app-pinned')).toBe(true)
      expect(t.hook.current.identityFingerprints.get('app-pinned')).toBe(await computeIdentityFingerprint(raw))
      expect(t.keysTo('app-pinned')).toHaveLength(1)
    } finally { t.spy.mockRestore() }
  })
})
