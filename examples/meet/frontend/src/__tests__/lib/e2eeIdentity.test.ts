import { beforeEach, describe, expect, it } from 'vitest'
import { loadOrCreateIdentityKeyPair, toBase64 } from '@/lib/e2ee-keys'

async function publicKeyOf(participantId: string): Promise<string> {
  const { publicKey } = await loadOrCreateIdentityKeyPair(participantId)
  return toBase64(await crypto.subtle.exportKey('raw', publicKey))
}

describe('loadOrCreateIdentityKeyPair', () => {
  beforeEach(() => sessionStorage.clear())

  it('gives a reloaded tab the identity it had before', async () => {
    const first = await publicKeyOf('alice')
    expect(await publicKeyOf('alice')).toBe(first)
  })

  it('signs with the restored key', async () => {
    const before = await loadOrCreateIdentityKeyPair('alice')
    const after = await loadOrCreateIdentityKeyPair('alice')
    const params = { name: 'ECDSA', hash: 'SHA-256' }
    const data = new TextEncoder().encode('payload')
    const signature = await crypto.subtle.sign(params, after.privateKey, data)
    expect(await crypto.subtle.verify(params, before.publicKey, signature, data)).toBe(true)
  })

  it('gives another participant id a new identity', async () => {
    const alice = await publicKeyOf('alice')
    expect(await publicKeyOf('bob')).not.toBe(alice)
  })

  it('gives a new tab a new identity', async () => {
    const first = await publicKeyOf('alice')
    sessionStorage.clear()
    expect(await publicKeyOf('alice')).not.toBe(first)
  })

  it('replaces a stored identity that cannot be read', async () => {
    sessionStorage.setItem('seameet-e2ee-identity', '{"participantId":"alice","privateKey":{}}')
    const created = await publicKeyOf('alice')
    expect(await publicKeyOf('alice')).toBe(created)
  })
})
