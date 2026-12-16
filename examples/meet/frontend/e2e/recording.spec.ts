import { test, expect } from '@playwright/test'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { joinRoomWithMedia } from './helpers/room'

const RECORDINGS_DIR = fileURLToPath(new URL('../../../../target/e2e-recordings', import.meta.url))

type TrackJson = {
  display_name: string | null
  status: string
  e2ee: boolean
  first_decrypted_ms: number | null
  packets: number
  duration_ms: number
  file: string
}

type ManifestJson = {
  room_id: string
  status: string
  duration_ms: number
  tracks: TrackJson[]
}

let lastParseError = ''

function findManifest(room: string): { manifest: ManifestJson; dir: string } | null {
  if (!fs.existsSync(RECORDINGS_DIR)) return null
  for (const entry of fs.readdirSync(RECORDINGS_DIR)) {
    const file = path.join(RECORDINGS_DIR, entry, 'manifest.json')
    if (!fs.existsSync(file)) continue
    try {
      const manifest = JSON.parse(fs.readFileSync(file, 'utf8')) as ManifestJson
      if (manifest.room_id === room && manifest.status === 'complete') {
        return { manifest, dir: path.join(RECORDINGS_DIR, entry) }
      }
    } catch (e) {
      lastParseError = `${file}: ${String(e)}`
      continue
    }
  }
  return null
}

test('three participants are recorded with one decrypted track each', async ({ browser }) => {
  test.setTimeout(120_000)
  const room = `recording-${Date.now()}`
  const names = ['Alice', 'Bob', 'Carol']
  const contexts = await Promise.all(names.map(() => browser.newContext()))
  const pages = await Promise.all(contexts.map((c) => c.newPage()))

  try {
    // Matches SEAMEET_HOST_TOKEN in playwright.config.ts: Alice joins as host.
    await pages[0].goto('/#token=e2e-host-token-0123456789abcdef0123')
    for (let i = 0; i < names.length; i++) {
      await joinRoomWithMedia(pages[i], room, names[i], { camera: true, mic: true })
    }
    for (const page of pages) {
      await expect(page.locator('[data-testid="video-tile"]')).toHaveCount(3, { timeout: 15_000 })
    }

    const alice = pages[0]
    await alice.click('[data-testid="btn-record"]')
    for (const page of pages) {
      await expect(page.locator('[data-testid="recording-banner"]')).toBeVisible({ timeout: 10_000 })
    }
    await expect(alice.locator('[data-testid="btn-record"]')).toHaveAttribute('data-recording', 'on')
    for (const page of pages) {
      await page.click('[data-testid="app-key-request"] [data-testid="btn-app-allow"]', { timeout: 10_000 })
      await expect(page.locator('[data-testid="app-key-notice"][data-status="accepted"]')).toBeVisible()
    }

    await alice.waitForTimeout(6000)
    await alice.click('[data-testid="btn-record"]')
    for (const page of pages) {
      await expect(page.locator('[data-testid="recording-banner"]')).toBeHidden({ timeout: 10_000 })
    }

    await expect
      .poll(() => findManifest(room) !== null, {
        timeout: 20_000,
        message: `no complete manifest for ${room} in ${RECORDINGS_DIR}; last parse error: ${lastParseError || 'none'}`,
      })
      .toBe(true)
    const found = findManifest(room)
    expect(found).not.toBeNull()
    const { manifest, dir } = found!

    expect(manifest.tracks).toHaveLength(3)
    expect(manifest.tracks.map((t) => t.display_name).sort()).toEqual(['Alice', 'Bob', 'Carol'])
    for (const track of manifest.tracks) {
      expect(track.status).toBe('ok')
      expect(track.e2ee).toBe(true)
      expect(track.first_decrypted_ms).not.toBeNull()
      expect(track.packets).toBeGreaterThan(150)
      expect(Math.abs(track.duration_ms - manifest.duration_ms)).toBeLessThan(20)
      const file = path.join(RECORDINGS_DIR, track.file)
      expect(fs.existsSync(file)).toBe(true)
      const fd = fs.openSync(file, 'r')
      const head = Buffer.alloc(4)
      fs.readSync(fd, head, 0, 4, 0)
      fs.closeSync(fd)
      expect(head.toString('latin1')).toBe('OggS')
    }
    expect(fs.existsSync(path.join(dir, 'parts'))).toBe(false)

    for (const page of pages) {
      await expect(page.locator('[data-testid="video-tile"]')).toHaveCount(3)
    }
  } finally {
    for (const ctx of contexts) await ctx.close()
  }
})
