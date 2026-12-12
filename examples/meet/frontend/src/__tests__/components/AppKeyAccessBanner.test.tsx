import { describe, it, expect, vi, afterEach } from 'vitest'
import { render, screen, fireEvent, cleanup } from '@testing-library/react'
import { AppKeyAccessBanner } from '@/components/AppKeyAccessBanner'

let callValues: Record<string, unknown>

vi.mock('@/context/CallContext', () => ({
  useCall: () => callValues,
}))

function setup(overrides: Record<string, unknown> = {}) {
  callValues = {
    e2eeEnabled: true,
    connectedApps: new Map([['a1', { id: 'a1', name: 'Recorder', purpose: 'Records the call' }]]),
    appKeyAccess: () => 'pending',
    appFingerprintExpected: false,
    e2eeIdentityFingerprints: new Map([['a1', '12345 67890']]),
    allowAppKeys: vi.fn(),
    refuseAppKeys: vi.fn(),
    ...overrides,
  }
}

describe('AppKeyAccessBanner', () => {
  afterEach(() => {
    cleanup()
  })

  it('renders nothing without an application or without E2EE', () => {
    setup({ connectedApps: new Map() })
    const first = render(<AppKeyAccessBanner />)
    expect(screen.queryByTestId('app-key-access-banner')).toBeNull()
    first.unmount()

    setup({ e2eeEnabled: false })
    render(<AppKeyAccessBanner />)
    expect(screen.queryByTestId('app-key-access-banner')).toBeNull()
  })

  it('asks with the name, purpose and fingerprint of the application', () => {
    setup()
    render(<AppKeyAccessBanner />)
    const request = screen.getByTestId('app-key-request')
    expect(request.getAttribute('data-app')).toBe('a1')
    expect(request.textContent).toContain('Recorder')
    expect(request.textContent).toContain('Records the call')
    expect(screen.getByTestId('app-key-fingerprint').textContent).toBe('12345 67890')
    expect(request.textContent).toContain('No fingerprint is configured')
  })

  it('says when the fingerprint is the configured one', () => {
    setup({ appFingerprintExpected: true })
    render(<AppKeyAccessBanner />)
    expect(screen.getByTestId('app-key-request').textContent).toContain('matches the fingerprint configured')
  })

  it('allows and refuses on request only', () => {
    const allowAppKeys = vi.fn()
    const refuseAppKeys = vi.fn()
    setup({ allowAppKeys, refuseAppKeys })
    render(<AppKeyAccessBanner />)
    expect(allowAppKeys).not.toHaveBeenCalled()
    fireEvent.click(screen.getByTestId('btn-app-allow'))
    expect(allowAppKeys).toHaveBeenCalledWith('a1')
    fireEvent.click(screen.getByTestId('btn-app-refuse'))
    expect(refuseAppKeys).toHaveBeenCalledWith('a1')
  })

  it('cannot allow before the application key arrived but can refuse', () => {
    const refuseAppKeys = vi.fn()
    setup({ appKeyAccess: () => 'waiting', e2eeIdentityFingerprints: new Map(), refuseAppKeys })
    render(<AppKeyAccessBanner />)
    expect((screen.getByTestId('btn-app-allow') as HTMLButtonElement).disabled).toBe(true)
    fireEvent.click(screen.getByTestId('btn-app-refuse'))
    expect(refuseAppKeys).toHaveBeenCalledWith('a1')
  })

  it('keeps a notice on screen while an application holds the keys', () => {
    setup({ appKeyAccess: () => 'accepted' })
    render(<AppKeyAccessBanner />)
    const notice = screen.getByTestId('app-key-notice')
    expect(notice.getAttribute('data-status')).toBe('accepted')
    expect(notice.textContent).toContain('Recorder')
    expect(notice.textContent).toContain('can decrypt your audio and video')
    expect(screen.queryByTestId('btn-app-allow')).toBeNull()
  })

  it('warns about an unexpected fingerprint without offering to allow it', () => {
    setup({ appKeyAccess: () => 'mismatch', appFingerprintExpected: true })
    render(<AppKeyAccessBanner />)
    const notice = screen.getByTestId('app-key-notice')
    expect(notice.getAttribute('role')).toBe('alert')
    expect(notice.textContent).toContain('not the one configured')
    expect(notice.textContent).toContain('12345 67890')
    expect(screen.queryByTestId('btn-app-allow')).toBeNull()
  })

  it('shows nothing for a refused application', () => {
    setup({ appKeyAccess: () => 'refused' })
    render(<AppKeyAccessBanner />)
    expect(screen.queryByTestId('app-key-access-banner')).toBeNull()
  })
})
