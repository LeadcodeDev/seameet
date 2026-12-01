import { describe, it, expect } from 'vitest'
import { parseIceServers } from '@/lib/iceServers'

describe('parseIceServers', () => {
  it('is empty when unset or blank', () => {
    expect(parseIceServers(undefined)).toEqual([])
    expect(parseIceServers('')).toEqual([])
    expect(parseIceServers('   ')).toEqual([])
  })

  it('reads STUN and TURN entries', () => {
    const raw = JSON.stringify([
      { urls: 'stun:stun.example.com:3478' },
      { urls: ['turn:turn.example.com:3478?transport=tcp', 'turns:turn.example.com:5349'], username: 'u', credential: 'c' },
    ])
    expect(parseIceServers(raw)).toEqual([
      { urls: 'stun:stun.example.com:3478' },
      { urls: ['turn:turn.example.com:3478?transport=tcp', 'turns:turn.example.com:5349'], username: 'u', credential: 'c' },
    ])
  })

  it('rejects malformed input', () => {
    expect(() => parseIceServers('not json')).toThrow()
    expect(() => parseIceServers('{"urls":"stun:a"}')).toThrow()
    expect(() => parseIceServers('[{"username":"u"}]')).toThrow()
    expect(() => parseIceServers('[{"urls":[1]}]')).toThrow()
    expect(() => parseIceServers('[{"urls":"stun:a","credential":1}]')).toThrow()
  })
})
