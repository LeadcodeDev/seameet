import { describe, it, expect } from 'vitest'
import fs from 'fs'
import path from 'path'
import {
  computeIdentityFingerprint,
  fromBase64,
  importPublicKey,
  verifySignedPublicKey,
} from '@/lib/e2ee-keys'

const FIXTURE_PATH = path.resolve(__dirname, '../../../../../../crates/seameet/tests/fixtures/app_announcement.json')

interface AppAnnouncementFixture {
  app_id: string
  fingerprint: string
  message: { type: string; from: string; room_id: string; public_key: string; identity_key: string; signature: string }
}

const fixture: AppAnnouncementFixture = JSON.parse(fs.readFileSync(FIXTURE_PATH, 'utf8'))

describe('Rust app announcement interop', () => {
  it('accepts the Rust app announcement', async () => {
    const { message, app_id, fingerprint } = fixture
    expect(message.type).toBe('e2ee_public_key')
    expect(message.from).toBe(app_id)
    expect(await verifySignedPublicKey(message.identity_key, message.signature, message.public_key, app_id)).toBe(true)
    expect(await computeIdentityFingerprint(fromBase64(message.identity_key))).toBe(fingerprint)
    await expect(importPublicKey(message.public_key)).resolves.toBeDefined()
  })

  it('rejects the Rust app announcement for another sender', async () => {
    const { message } = fixture
    expect(await verifySignedPublicKey(message.identity_key, message.signature, message.public_key, '00000000-0000-4000-8000-0000000000ab')).toBe(false)
  })
})
