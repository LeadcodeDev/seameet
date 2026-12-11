import { describe, it, expect, vi, afterEach } from 'vitest'
import { render, screen, fireEvent, cleanup } from '@testing-library/react'
import { IdentityChangeBanner } from '@/components/IdentityChangeBanner'

let callValues: Record<string, unknown>

vi.mock('@/context/CallContext', () => ({
  useCall: () => callValues,
}))

function setup(overrides: Record<string, unknown> = {}) {
  callValues = {
    e2eeIdentityChanges: new Map(),
    remotePeers: new Map([['p1', { displayName: 'Bob' }]]),
    connectedApps: new Map(),
    acceptPeerIdentity: vi.fn(),
    ...overrides,
  }
}

describe('IdentityChangeBanner', () => {
  afterEach(() => {
    cleanup()
  })

  it('renders nothing while every identity matches', () => {
    setup()
    render(<IdentityChangeBanner />)
    expect(screen.queryByTestId('identity-change-banner')).toBeNull()
  })

  it('names the participant and accepts the new identity on request', () => {
    const acceptPeerIdentity = vi.fn()
    setup({
      e2eeIdentityChanges: new Map([['p1', { safetyNumber: '1', fingerprint: '2', rejoined: true }]]),
      acceptPeerIdentity,
    })
    render(<IdentityChangeBanner />)
    const banner = screen.getByTestId('identity-change-banner')
    expect(banner.getAttribute('role')).toBe('alert')
    expect(banner.textContent).toContain('Bob came back with a new identity key')
    expect(acceptPeerIdentity).not.toHaveBeenCalled()
    fireEvent.click(screen.getByTestId('btn-accept-identity-banner'))
    expect(acceptPeerIdentity).toHaveBeenCalledWith('p1')
  })

  it('words a change without a departure as a replaced identity', () => {
    setup({
      e2eeIdentityChanges: new Map([['p1', { safetyNumber: '1', fingerprint: '2', rejoined: false }]]),
    })
    render(<IdentityChangeBanner />)
    expect(screen.getByTestId('identity-change-banner').textContent).toContain('Bob now presents a different identity key')
  })

  it('leaves applications to the E2EE panel', () => {
    setup({
      e2eeIdentityChanges: new Map([['a1', { safetyNumber: '1', fingerprint: '2', rejoined: false }]]),
      connectedApps: new Map([['a1', { id: 'a1', name: 'Recorder', purpose: 'Records' }]]),
    })
    render(<IdentityChangeBanner />)
    expect(screen.queryByTestId('identity-change-banner')).toBeNull()
  })
})
