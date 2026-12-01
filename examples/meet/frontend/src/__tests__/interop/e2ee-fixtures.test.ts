import { describe, it, expect } from 'vitest'
import fs from 'fs'
import path from 'path'
import {
  generateSenderKey,
  generateECDHKeyPair,
  deriveSharedSecret,
  exportPublicKey,
  importPublicKey,
  encryptSenderKey,
  decryptSenderKey,
  publicKeySigningPayload,
  verifySignedPublicKey,
  computeIdentityFingerprint,
  toBase64,
  fromBase64,
  IDENTITY_KEY_PARAMS,
  IDENTITY_SIGN_PARAMS,
} from '@/lib/e2ee-keys'
import { MAX_SKIP, initChainEntry, getDecryptionKey, sealFrame, buildAAD, computeNonce } from '@/workers/e2ee-crypto'

const FIXTURE_PATH = path.resolve(__dirname, '../../../../../../crates/seameet/tests/fixtures/e2ee_interop.json')
const P256_N = 0xFFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551n
const MAX_SIGN_TRIES = 64

interface Announcement { public_key_b64: string; signature_b64: string; high_s: boolean }
interface SenderKeyFixture { key_id: number; raw_hex: string; announcement: number; encrypted_key_b64: string }
interface FrameFixture {
  key_id: number; ctr: number; kind: 'audio' | 'video'; codec_header_len: number
  encrypted_hex: string; plaintext_hex: string
}
interface ClientFixture {
  id: string; identity_key_b64: string; identity_fingerprint: string
  announcements: Announcement[]; sender_keys: SenderKeyFixture[]; frames: FrameFixture[]
}
interface Fixture {
  version: number
  app: { ecdh_secret_hex: string; ecdh_public_b64: string }
  clients: ClientFixture[]
}

function toHex(bytes: Uint8Array): string {
  return Array.from(bytes, b => b.toString(16).padStart(2, '0')).join('')
}

function fromHex(hex: string): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(hex.length / 2)
  for (let i = 0; i < out.length; i++) out[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16)
  return out
}

function base64UrlDecode(value: string): Uint8Array<ArrayBuffer> {
  return fromBase64(value.replace(/-/g, '+').replace(/_/g, '/').padEnd(Math.ceil(value.length / 4) * 4, '='))
}

function range(start: number, len: number): Uint8Array<ArrayBuffer> {
  return Uint8Array.from({ length: len }, (_, i) => start + i)
}

function pattern(ctr: number, len: number): Uint8Array<ArrayBuffer> {
  return Uint8Array.from({ length: len }, (_, i) => (ctr + i) & 0xff)
}

function isHighS(signature: Uint8Array): boolean {
  const s = BigInt('0x' + toHex(signature.slice(32, 64)))
  return s > P256_N / 2n
}

async function signAnnouncement(
  identityPrivate: CryptoKey,
  publicKeyB64: string,
  from: string,
  requireHighS: boolean,
): Promise<Announcement> {
  for (let attempt = 0; attempt < MAX_SIGN_TRIES; attempt++) {
    const signature = new Uint8Array(
      await crypto.subtle.sign(IDENTITY_SIGN_PARAMS, identityPrivate, publicKeySigningPayload(publicKeyB64, from)),
    )
    const high = isHighS(signature)
    if (!requireHighS || high) {
      return { public_key_b64: publicKeyB64, signature_b64: toBase64(signature), high_s: high }
    }
  }
  throw new Error('no high-s signature found')
}

async function buildClient(
  id: string,
  appPublic: CryptoKey,
  announcementCount: number,
  keys: { keyId: number; rawStart: number; announcement: number; frames: { ctr: number; kind: 'audio' | 'video' }[]; discardTo?: number }[],
): Promise<ClientFixture> {
  const identity = await crypto.subtle.generateKey(IDENTITY_KEY_PARAMS, true, ['sign', 'verify'])
  const identityRaw = new Uint8Array(await crypto.subtle.exportKey('raw', identity.publicKey))
  const announcements: Announcement[] = []
  const ecdhPairs: CryptoKeyPair[] = []
  for (let i = 0; i < announcementCount; i++) {
    const pair = await crypto.subtle.generateKey({ name: 'ECDH', namedCurve: 'P-256' }, true, ['deriveKey', 'deriveBits'])
    ecdhPairs.push(pair)
    announcements.push(await signAnnouncement(identity.privateKey, await exportPublicKey(pair.publicKey), id, i === 0 && id.endsWith('0a')))
  }

  const sender_keys: SenderKeyFixture[] = []
  const frames: FrameFixture[] = []
  for (const k of keys) {
    const raw = range(k.rawStart, 32)
    const shared = await deriveSharedSecret(ecdhPairs[k.announcement].privateKey, appPublic)
    sender_keys.push({
      key_id: k.keyId,
      raw_hex: toHex(raw),
      announcement: k.announcement,
      encrypted_key_b64: await encryptSenderKey(shared, raw),
    })
    const entry = await initChainEntry(raw, k.keyId)
    const wanted = new Map(k.frames.map(f => [f.ctr, f.kind]))
    const last = Math.max(...wanted.keys())
    for (let ctr = 1; ctr <= last; ctr++) {
      const kind = wanted.get(ctr)
      const video = kind === 'video'
      const codecHeader = video ? Uint8Array.from({ length: 10 }, (_, i) => (i === 0 ? 0x10 : i)) : new Uint8Array(0)
      const payload = pattern(ctr, video ? 120 : 40)
      const sealed = await sealFrame(entry, id, ctr, codecHeader, payload)
      if (!kind) continue
      const plaintext = new Uint8Array(codecHeader.length + payload.length)
      plaintext.set(codecHeader, 0)
      plaintext.set(payload, codecHeader.length)
      frames.push({
        key_id: k.keyId,
        ctr,
        kind,
        codec_header_len: codecHeader.length,
        encrypted_hex: toHex(sealed),
        plaintext_hex: toHex(plaintext),
      })
    }
  }

  return {
    id,
    identity_key_b64: toBase64(identityRaw),
    identity_fingerprint: await computeIdentityFingerprint(identityRaw),
    announcements,
    sender_keys,
    frames,
  }
}

async function buildFixture(): Promise<Fixture> {
  const appPair = await crypto.subtle.generateKey({ name: 'ECDH', namedCurve: 'P-256' }, true, ['deriveKey', 'deriveBits'])
  const jwk = await crypto.subtle.exportKey('jwk', appPair.privateKey)
  const appPublic = appPair.publicKey

  const a = await buildClient('00000000-0000-4000-8000-00000000000a', appPublic, 2, [
    { keyId: 0, rawStart: 0x01, announcement: 0, frames: [
      { ctr: 1, kind: 'audio' }, { ctr: 2, kind: 'video' }, { ctr: 3, kind: 'audio' }, { ctr: 300, kind: 'audio' },
    ] },
    { keyId: 1, rawStart: 0x21, announcement: 1, frames: [{ ctr: 1, kind: 'audio' }, { ctr: 2, kind: 'audio' }] },
    { keyId: 256, rawStart: 0x41, announcement: 1, frames: [{ ctr: 1, kind: 'audio' }] },
  ])
  const b = await buildClient('00000000-0000-4000-8000-00000000000b', appPublic, 1, [
    { keyId: 0, rawStart: 0x61, announcement: 0, frames: [{ ctr: 1, kind: 'audio' }] },
  ])

  return {
    version: 1,
    app: { ecdh_secret_hex: toHex(base64UrlDecode(jwk.d as string)), ecdh_public_b64: await exportPublicKey(appPublic) },
    clients: [a, b],
  }
}

describe('E2EE interop fixture', () => {
  it.runIf(process.env.SEAMEET_WRITE_FIXTURES === '1')('writes the interop fixture', async () => {
    const fixture = await buildFixture()
    fs.mkdirSync(path.dirname(FIXTURE_PATH), { recursive: true })
    fs.writeFileSync(FIXTURE_PATH, JSON.stringify(fixture, null, 2) + '\n')
  })

  it('checked-in fixture is valid for the TS implementation', async () => {
    const fixture: Fixture = JSON.parse(fs.readFileSync(FIXTURE_PATH, 'utf8'))
    expect(fixture.version).toBe(1)

    const appPublicRaw = fromBase64(fixture.app.ecdh_public_b64)
    const x = toBase64Url(appPublicRaw.slice(1, 33))
    const y = toBase64Url(appPublicRaw.slice(33, 65))
    const d = toBase64Url(fromHex(fixture.app.ecdh_secret_hex))
    const appPrivate = await crypto.subtle.importKey(
      'jwk', { kty: 'EC', crv: 'P-256', d, x, y }, { name: 'ECDH', namedCurve: 'P-256' }, false, ['deriveKey', 'deriveBits'],
    )

    let anyHighS = false
    for (const client of fixture.clients) {
      const identityRaw = fromBase64(client.identity_key_b64)
      expect(await computeIdentityFingerprint(identityRaw)).toBe(client.identity_fingerprint)
      expect(client.identity_fingerprint.split(' ')).toHaveLength(12)

      for (const ann of client.announcements) {
        expect(await verifySignedPublicKey(client.identity_key_b64, ann.signature_b64, ann.public_key_b64, client.id)).toBe(true)
        if (ann.high_s) anyHighS = true
      }

      const entries = new Map<number, Awaited<ReturnType<typeof initChainEntry>>>()
      for (const sk of client.sender_keys) {
        const announcementPub = await importPublicKey(client.announcements[sk.announcement].public_key_b64)
        const shared = await deriveSharedSecret(appPrivate, announcementPub)
        const raw = new Uint8Array(await decryptSenderKey(shared, sk.encrypted_key_b64))
        expect(toHex(raw)).toBe(sk.raw_hex)
        entries.set(sk.key_id, await initChainEntry(raw, sk.key_id))
      }

      for (const frame of client.frames) {
        let entry = entries.get(frame.key_id)!
        if (frame.ctr - entry.nextCtr > MAX_SKIP) {
          entry = await initChainEntry(fromHex(client.sender_keys.find(k => k.key_id === frame.key_id)!.raw_hex), frame.key_id)
        }
        const encrypted = fromHex(frame.encrypted_hex)
        const codecLen = encrypted[encrypted.length - 1]
        expect(codecLen).toBe(frame.codec_header_len)
        const codecHeader = encrypted.slice(0, codecLen)
        const header = encrypted.slice(codecLen, codecLen + 5)
        const ctr = new DataView(header.buffer).getUint32(1)
        expect(ctr).toBe(frame.ctr)
        expect(header[0]).toBe(frame.key_id & 0xff)
        const key = await getDecryptionKey(entry, ctr)
        expect(key).not.toBeNull()
        const plain = new Uint8Array(await crypto.subtle.decrypt(
          {
            name: 'AES-GCM',
            iv: computeNonce(entry.baseSalt, ctr) as Uint8Array<ArrayBuffer>,
            additionalData: buildAAD(client.id, codecHeader, header) as Uint8Array<ArrayBuffer>,
            tagLength: 128,
          },
          key!,
          encrypted.slice(codecLen + 5, encrypted.length - 1),
        ))
        const full = new Uint8Array(codecLen + plain.length)
        full.set(codecHeader, 0)
        full.set(plain, codecLen)
        expect(toHex(full)).toBe(frame.plaintext_hex)
      }
    }
    expect(anyHighS).toBe(true)
  })
})

function toBase64Url(bytes: Uint8Array): string {
  return toBase64(bytes).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')
}
