import { describe, it, expect, beforeEach } from 'vitest'
import { getAuthToken, rememberTokenFromUrl } from '@/lib/auth'

describe('auth token', () => {
  beforeEach(() => {
    sessionStorage.clear()
    window.history.replaceState(null, '', '/')
  })

  it('is a random placeholder when none was given', async () => {
    rememberTokenFromUrl()
    const first = await getAuthToken()
    expect(first).toMatch(/^seameet-dev-/)
    expect(await getAuthToken()).not.toBe(first)
  })

  it('comes from the URL fragment and outlives navigation', async () => {
    window.history.replaceState(null, '', '/?room=calm-fox#token=host%20secret')
    rememberTokenFromUrl()
    expect(window.location.hash).toBe('')
    expect(window.location.search).toBe('?room=calm-fox')

    window.history.replaceState(null, '', '/room/calm-fox')
    rememberTokenFromUrl()
    expect(await getAuthToken()).toBe('host secret')
  })
})
