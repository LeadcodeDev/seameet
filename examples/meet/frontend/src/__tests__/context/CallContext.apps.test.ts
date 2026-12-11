import { describe, it, expect, vi } from 'vitest'
import { renderHook, act } from '@testing-library/react'
import { createElement, type ReactNode } from 'react'
import { MemoryRouter } from 'react-router-dom'
import { CallProvider, useCall } from '@/context/CallContext'
import { publicKeySigningPayload } from '@/lib/e2ee-keys'
import { getLastMockWebSocket } from '../mocks/mock-websocket'
import type { SignalingMessage } from '@/types'

vi.stubGlobal('Worker', class {
  postMessage(): void {}
  terminate(): void {}
  addEventListener(): void {}
  removeEventListener(): void {}
})

function flushAsync(ms = 50): Promise<void> {
  return act(async () => {
    await new Promise(resolve => setTimeout(resolve, ms))
  })
}

function toBase64(bytes: ArrayBuffer): string {
  return btoa(String.fromCharCode(...new Uint8Array(bytes)))
}

async function appPublicKey(appId: string): Promise<SignalingMessage> {
  const identity = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']) as CryptoKeyPair
  const ecdh = await crypto.subtle.generateKey({ name: 'ECDH', namedCurve: 'P-256' }, true, ['deriveKey', 'deriveBits'])
  const publicKey = toBase64(await crypto.subtle.exportKey('raw', ecdh.publicKey))
  const signature = await crypto.subtle.sign(
    { name: 'ECDSA', hash: 'SHA-256' }, identity.privateKey, publicKeySigningPayload(publicKey, appId),
  )
  return {
    type: 'e2ee_public_key',
    from: appId,
    room_id: 'test-room',
    public_key: publicKey,
    identity_key: toBase64(await crypto.subtle.exportKey('raw', identity.publicKey)),
    signature: toBase64(signature),
  }
}

function Wrapper({ children }: { children: ReactNode }) {
  return createElement(
    MemoryRouter,
    { initialEntries: ['/room/test-room'] },
    createElement(
      CallProvider,
      { participantId: 'p1', displayName: 'Alice', roomId: 'test-room', authToken: 'test-token', initialE2EEEnabled: true },
      children,
    ),
  )
}

async function setupCall() {
  const hook = renderHook(() => useCall(), { wrapper: Wrapper })
  await flushAsync()
  const ws = getLastMockWebSocket()
  const push = async (msg: SignalingMessage) => {
    await act(async () => { ws.serverPush(msg) })
    await flushAsync()
  }
  await push({ type: 'ready', room_id: 'test-room', initiator: true, peers: [] })
  const keysToApp = () => ws.drain().filter(m => m.type === 'e2ee_sender_key' && m.to === 'app-1')
  return { hook, ws, push, keysToApp }
}

const recorder = { id: 'app-1', name: 'Recorder', purpose: 'Meeting recording' }

describe('CallContext server apps', () => {
  it('sends no key to an attached app until the participant allows it', async () => {
    const { hook, push, keysToApp } = await setupCall()

    await push({ type: 'app_attached', room_id: 'test-room', app: recorder })
    expect(hook.result.current.connectedApps.get('app-1')).toEqual(recorder)
    expect(hook.result.current.appKeyAccess('app-1')).toBe('waiting')

    await push(await appPublicKey('app-1'))
    expect(hook.result.current.appKeyAccess('app-1')).toBe('pending')
    expect(hook.result.current.e2eeIdentityFingerprints.get('app-1')).toMatch(/^(\d{5} ){11}\d{5}$/)
    expect(keysToApp()).toHaveLength(0)

    await act(async () => { hook.result.current.allowAppKeys('app-1') })
    await flushAsync()
    expect(hook.result.current.appKeyAccess('app-1')).toBe('accepted')
    expect(keysToApp()).toHaveLength(1)
  })

  it('keeps the participant in the call after a refusal', async () => {
    const { hook, push, keysToApp } = await setupCall()
    await push({ type: 'room_status', room_id: 'test-room', participants: [], apps: [recorder] })
    await push(await appPublicKey('app-1'))

    await act(async () => { hook.result.current.refuseAppKeys('app-1') })
    await flushAsync()

    expect(hook.result.current.appKeyAccess('app-1')).toBe('refused')
    expect(keysToApp()).toHaveLength(0)
    expect(hook.result.current.signalingState).toBe('open')
    expect(hook.result.current.fatalError).toBeNull()
  })

  it('asks again when the app is attached anew', async () => {
    const { hook, push } = await setupCall()
    await push({ type: 'app_attached', room_id: 'test-room', app: recorder })
    await push(await appPublicKey('app-1'))
    await act(async () => { hook.result.current.allowAppKeys('app-1') })
    await flushAsync()

    await push({ type: 'app_detached', room_id: 'test-room', app_id: 'app-1' })
    await push({ type: 'app_attached', room_id: 'test-room', app: recorder })

    expect(hook.result.current.appKeyAccess('app-1')).toBe('waiting')
  })
})
