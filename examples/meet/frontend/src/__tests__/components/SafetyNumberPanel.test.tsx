import { describe, it, expect, vi, beforeEach } from 'vitest'
import { render, fireEvent, cleanup } from '@testing-library/react'
import { SafetyNumberPanel } from '@/components/SafetyNumberPanel'

interface MockCallValues {
  e2eeEnabled: boolean
  e2eePeerStates: Map<string, { ready: boolean }>
  e2eeSafetyNumbers: Map<string, string>
  remotePeers: Map<string, { displayName: string }>
  verificationStatus: (peerId: string) => 'unverified' | 'verified' | 'changed'
  markPeerVerified: (peerId: string) => void
  clearPeerVerification: (peerId: string) => void
  e2eeIdentityFingerprints: Map<string, string>
  e2eeIdentityChanges: Map<string, { safetyNumber: string; fingerprint: string; rejoined: boolean }>
  acceptPeerIdentity: (peerId: string) => void
  appKeyAccess: (appId: string) => 'waiting' | 'pending' | 'mismatch' | 'accepted' | 'refused'
  allowAppKeys: (appId: string) => void
  refuseAppKeys: (appId: string) => void
  connectedApps: Map<string, { id: string; name: string; purpose: string }>
}

let mockCallValues: MockCallValues

vi.mock('@/context/CallContext', () => ({
  useCall: () => mockCallValues,
}))

beforeEach(() => {
  cleanup()
})

function setup(overrides: Partial<MockCallValues> = {}) {
  mockCallValues = {
    e2eeEnabled: true,
    e2eePeerStates: new Map([['p1', { ready: true }]]),
    e2eeSafetyNumbers: new Map([['p1', '11111 22222 33333']]),
    remotePeers: new Map([['p1', { displayName: 'Bob' }]]),
    verificationStatus: () => 'unverified',
    markPeerVerified: vi.fn(),
    clearPeerVerification: vi.fn(),
    e2eeIdentityFingerprints: new Map(),
    e2eeIdentityChanges: new Map(),
    acceptPeerIdentity: vi.fn(),
    appKeyAccess: () => 'pending',
    allowAppKeys: vi.fn(),
    refuseAppKeys: vi.fn(),
    connectedApps: new Map(),
    ...overrides,
  }
}

describe('SafetyNumberPanel', () => {
  it('renders nothing when E2EE is off', () => {
    setup({ e2eeEnabled: false })
    const { container } = render(<SafetyNumberPanel />)
    expect(container.querySelector('[data-testid="e2ee-indicator"]')).toBeNull()
  })

  it('shows the verify button when peer is unverified and ready', () => {
    setup()
    const { getByTestId } = render(<SafetyNumberPanel />)
    fireEvent.click(getByTestId('e2ee-indicator'))
    expect(getByTestId('btn-verify')).toBeTruthy()
  })

  it('clicking "Mark as verified" calls markPeerVerified with the peer id', () => {
    const markPeerVerified = vi.fn()
    setup({ markPeerVerified })
    const { getByTestId } = render(<SafetyNumberPanel />)
    fireEvent.click(getByTestId('e2ee-indicator'))
    fireEvent.click(getByTestId('btn-verify'))
    expect(markPeerVerified).toHaveBeenCalledWith('p1')
  })

  it('renders the verified badge and the unverify button when status is "verified"', () => {
    setup({ verificationStatus: () => 'verified' })
    const { getByTestId, queryByTestId } = render(<SafetyNumberPanel />)
    fireEvent.click(getByTestId('e2ee-indicator'))
    expect(getByTestId('verified-badge')).toBeTruthy()
    expect(getByTestId('btn-unverify')).toBeTruthy()
    expect(queryByTestId('btn-verify')).toBeNull()
  })

  it('renders the changed warning and offers Re-verify when status is "changed"', () => {
    setup({ verificationStatus: () => 'changed' })
    const { getByTestId } = render(<SafetyNumberPanel />)
    fireEvent.click(getByTestId('e2ee-indicator'))
    expect(getByTestId('changed-badge')).toBeTruthy()
    const verifyBtn = getByTestId('btn-verify')
    expect(verifyBtn.textContent).toContain('Re-verify')
    expect(getByTestId('btn-unverify')).toBeTruthy()
  })

  it('does not offer Mark-as-verified while the peer is still in handshake', () => {
    setup({
      e2eePeerStates: new Map([['p1', { ready: false }]]),
      verificationStatus: () => 'unverified',
    })
    const { getByTestId, queryByTestId } = render(<SafetyNumberPanel />)
    fireEvent.click(getByTestId('e2ee-indicator'))
    expect(queryByTestId('btn-verify')).toBeNull()
  })

  it('clicking "Clear verification" calls clearPeerVerification', () => {
    const clearPeerVerification = vi.fn()
    setup({ verificationStatus: () => 'verified', clearPeerVerification })
    const { getByTestId } = render(<SafetyNumberPanel />)
    fireEvent.click(getByTestId('e2ee-indicator'))
    fireEvent.click(getByTestId('btn-unverify'))
    expect(clearPeerVerification).toHaveBeenCalledWith('p1')
  })

  it('lists apps under Applications, not as participants', () => {
    setup({
      e2eeSafetyNumbers: new Map([
        ['p1', '11111 22222 33333'],
        ['a1', '99999 99999 99999'],
      ]),
      e2eeIdentityFingerprints: new Map([['a1', 'AB12 CD34']]),
      connectedApps: new Map([['a1', { id: 'a1', name: 'Recorder', purpose: 'Records' }]]),
    })
    const { getByTestId, getAllByTestId, queryAllByTestId } = render(<SafetyNumberPanel />)
    fireEvent.click(getByTestId('e2ee-indicator'))
    const peers = getAllByTestId('safety-entry')
    expect(peers).toHaveLength(1)
    expect(peers[0].getAttribute('data-peer')).toBe('p1')
    const apps = getAllByTestId('app-safety-entry')
    expect(apps).toHaveLength(1)
    expect(apps[0].getAttribute('data-app')).toBe('a1')
    expect(apps[0].textContent).toContain('Recorder')
    expect(apps[0].textContent).toContain('AB12 CD34')
    expect(queryAllByTestId('btn-verify')).toHaveLength(1)
  })

  it('is not green while a ready participant is unverified', () => {
    setup()
    const { getByTestId } = render(<SafetyNumberPanel />)
    const indicator = getByTestId('e2ee-indicator')
    expect(indicator.getAttribute('data-state')).toBe('unverified')
    expect(indicator.className).not.toContain('green')
    fireEvent.click(indicator)
    expect(getByTestId('e2ee-summary').textContent).toContain('not verified')
    expect(getByTestId('e2ee-summary').querySelector('.text-green-400')).toBeNull()
  })

  it('is green only when every participant is ready and verified', () => {
    setup({
      e2eePeerStates: new Map([['p1', { ready: true }], ['p2', { ready: true }]]),
      e2eeSafetyNumbers: new Map([['p1', '11111'], ['p2', '22222']]),
      verificationStatus: (id) => (id === 'p1' ? 'verified' : 'unverified'),
    })
    const first = render(<SafetyNumberPanel />)
    expect(first.getByTestId('e2ee-indicator').getAttribute('data-state')).toBe('unverified')
    first.unmount()

    setup({
      e2eePeerStates: new Map([['p1', { ready: true }], ['p2', { ready: true }]]),
      e2eeSafetyNumbers: new Map([['p1', '11111'], ['p2', '22222']]),
      verificationStatus: () => 'verified',
    })
    const { getByTestId } = render(<SafetyNumberPanel />)
    const indicator = getByTestId('e2ee-indicator')
    expect(indicator.getAttribute('data-state')).toBe('verified')
    expect(indicator.className).toContain('green')
  })

  it('stays pending while a verified participant is not ready', () => {
    setup({
      e2eePeerStates: new Map([['p1', { ready: false }]]),
      verificationStatus: () => 'verified',
    })
    const { getByTestId } = render(<SafetyNumberPanel />)
    expect(getByTestId('e2ee-indicator').getAttribute('data-state')).toBe('pending')
  })

  it('warns about a new identity for an unverified participant and lets the user accept it', () => {
    const acceptPeerIdentity = vi.fn()
    setup({
      e2eeIdentityChanges: new Map([['p1', { safetyNumber: '44444 55555', fingerprint: '66666', rejoined: false }]]),
      acceptPeerIdentity,
    })
    const { getByTestId, queryByTestId } = render(<SafetyNumberPanel />)
    const indicator = getByTestId('e2ee-indicator')
    expect(indicator.getAttribute('data-state')).toBe('warning')
    fireEvent.click(indicator)
    expect(getByTestId('identity-changed-badge')).toBeTruthy()
    expect(getByTestId('new-safety-number').textContent).toBe('44444 55555')
    expect(queryByTestId('btn-verify')).toBeNull()
    fireEvent.click(getByTestId('btn-accept-identity'))
    expect(acceptPeerIdentity).toHaveBeenCalledWith('p1')
  })

  it('lists a participant that came back with a new identity and has no safety number yet', () => {
    setup({
      e2eePeerStates: new Map([['p1', { ready: false }]]),
      e2eeSafetyNumbers: new Map(),
      e2eeIdentityChanges: new Map([['p1', { safetyNumber: '44444 55555', fingerprint: '66666', rejoined: true }]]),
    })
    const { getByTestId, getAllByTestId } = render(<SafetyNumberPanel />)
    fireEvent.click(getByTestId('e2ee-indicator'))
    const entries = getAllByTestId('safety-entry')
    expect(entries).toHaveLength(1)
    expect(entries[0].textContent).toContain('page reload')
    expect(getByTestId('btn-accept-identity')).toBeTruthy()
  })

  describe('applications', () => {
    const recorder = new Map([['a1', { id: 'a1', name: 'Recorder', purpose: 'Records the call' }]])

    it('is not green while an application holds the keys, even with every participant verified', () => {
      setup({
        verificationStatus: () => 'verified',
        connectedApps: recorder,
        e2eeIdentityFingerprints: new Map([['a1', '12345 67890']]),
        appKeyAccess: () => 'accepted',
      })
      const { getByTestId } = render(<SafetyNumberPanel />)
      const indicator = getByTestId('e2ee-indicator')
      expect(indicator.getAttribute('data-state')).toBe('apps')
      expect(indicator.className).not.toContain('green')
      fireEvent.click(indicator)
      expect(getByTestId('e2ee-apps-summary').textContent).toContain('Recorder')
      expect(getByTestId('e2ee-summary').querySelector('.text-green-400')).toBeNull()
    })

    it('stays green with a refused application', () => {
      setup({
        verificationStatus: () => 'verified',
        connectedApps: recorder,
        appKeyAccess: () => 'refused',
      })
      const { getByTestId } = render(<SafetyNumberPanel />)
      expect(getByTestId('e2ee-indicator').getAttribute('data-state')).toBe('verified')
    })

    it('shows name, purpose, fingerprint and lets the participant allow or refuse', () => {
      const allowAppKeys = vi.fn()
      const refuseAppKeys = vi.fn()
      setup({
        connectedApps: recorder,
        e2eeIdentityFingerprints: new Map([['a1', '12345 67890']]),
        appKeyAccess: () => 'pending',
        allowAppKeys,
        refuseAppKeys,
      })
      const { getByTestId } = render(<SafetyNumberPanel />)
      fireEvent.click(getByTestId('e2ee-indicator'))
      const entry = getByTestId('app-safety-entry')
      expect(entry.getAttribute('data-access')).toBe('pending')
      expect(entry.textContent).toContain('Recorder')
      expect(entry.textContent).toContain('Records the call')
      expect(entry.textContent).toContain('12345 67890')
      fireEvent.click(getByTestId('btn-app-allow'))
      expect(allowAppKeys).toHaveBeenCalledWith('a1')
      fireEvent.click(getByTestId('btn-app-refuse'))
      expect(refuseAppKeys).toHaveBeenCalledWith('a1')
    })

    it('cannot allow an application before its key arrived', () => {
      setup({ connectedApps: recorder, appKeyAccess: () => 'waiting' })
      const { getByTestId } = render(<SafetyNumberPanel />)
      fireEvent.click(getByTestId('e2ee-indicator'))
      expect((getByTestId('btn-app-allow') as HTMLButtonElement).disabled).toBe(true)
    })

    it('warns about an unexpected fingerprint and offers no way to allow it', () => {
      setup({
        connectedApps: recorder,
        e2eeIdentityFingerprints: new Map([['a1', '12345 67890']]),
        appKeyAccess: () => 'mismatch',
      })
      const { getByTestId, queryByTestId } = render(<SafetyNumberPanel />)
      const indicator = getByTestId('e2ee-indicator')
      expect(indicator.getAttribute('data-state')).toBe('warning')
      fireEvent.click(indicator)
      expect(getByTestId('app-access').textContent).toContain('not the one configured')
      expect(queryByTestId('btn-app-allow')).toBeNull()
    })

    it('offers to stop sharing with an accepted application', () => {
      const refuseAppKeys = vi.fn()
      setup({ connectedApps: recorder, appKeyAccess: () => 'accepted', refuseAppKeys })
      const { getByTestId, queryByTestId } = render(<SafetyNumberPanel />)
      fireEvent.click(getByTestId('e2ee-indicator'))
      expect(queryByTestId('btn-app-allow')).toBeNull()
      expect(getByTestId('btn-app-refuse').textContent).toBe('Stop sharing')
      fireEvent.click(getByTestId('btn-app-refuse'))
      expect(refuseAppKeys).toHaveBeenCalledWith('a1')
    })
  })
})
