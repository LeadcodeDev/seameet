import { describe, it, expect } from 'vitest'
import { defaultHttpUrl, defaultWsUrl } from '@/lib/endpoints'
import { generateRoomCode, ROOM_CODE_RANDOM_BITS } from '@/lib/roomCode'

describe('default endpoints', () => {
  it('use secure schemes on an HTTPS page', () => {
    const page = { protocol: 'https:', hostname: 'meet.example.com' }
    expect(defaultWsUrl(page)).toBe('wss://meet.example.com:3001')
    expect(defaultHttpUrl(page)).toBe('https://meet.example.com:3002')
  })

  it('use plain schemes on an HTTP page', () => {
    const page = { protocol: 'http:', hostname: 'localhost' }
    expect(defaultWsUrl(page)).toBe('ws://localhost:3001')
    expect(defaultHttpUrl(page)).toBe('http://localhost:3002')
  })
})

describe('generateRoomCode', () => {
  it('carries at least 64 random bits', () => {
    expect(ROOM_CODE_RANDOM_BITS).toBeGreaterThanOrEqual(64)
    const code = generateRoomCode()
    expect(code).toMatch(/^[a-z]+-[a-z]+-[a-z2-9]{13}$/)
  })

  it('does not repeat', () => {
    const codes = new Set(Array.from({ length: 1000 }, generateRoomCode))
    expect(codes.size).toBe(1000)
  })
})
