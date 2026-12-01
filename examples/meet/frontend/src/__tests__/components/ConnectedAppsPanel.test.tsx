import { describe, it, expect, vi, beforeEach } from 'vitest'
import { render, fireEvent, cleanup } from '@testing-library/react'
import { ConnectedAppsPanel } from '@/components/ConnectedAppsPanel'

interface MockCallValues {
  e2eeEnabled: boolean
  e2eeIdentityFingerprints: Map<string, string>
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
    e2eeIdentityFingerprints: new Map(),
    connectedApps: new Map([
      ['a1', { id: 'a1', name: 'Recorder', purpose: 'Records the call' }],
      ['a2', { id: 'a2', name: 'Transcriber', purpose: 'Writes minutes' }],
    ]),
    ...overrides,
  }
}

describe('ConnectedAppsPanel', () => {
  it('renders nothing without apps', () => {
    setup({ connectedApps: new Map() })
    const { container } = render(<ConnectedAppsPanel />)
    expect(container.querySelector('[data-testid="connected-apps-button"]')).toBeNull()
  })

  it('lists each app with name and purpose', () => {
    setup()
    const { getByTestId, getAllByTestId } = render(<ConnectedAppsPanel />)
    expect(getByTestId('connected-apps-button').textContent).toContain('2')
    fireEvent.click(getByTestId('connected-apps-button'))
    expect(getByTestId('connected-apps').textContent).toContain('Connected applications')
    const entries = getAllByTestId('connected-app')
    expect(entries).toHaveLength(2)
    expect(entries[0].getAttribute('data-app')).toBe('a1')
    expect(entries[0].textContent).toContain('Recorder')
    expect(entries[0].textContent).toContain('Records the call')
  })

  it('shows the fingerprint when E2EE is on', () => {
    setup({ e2eeIdentityFingerprints: new Map([['a1', 'AB12 CD34']]) })
    const { getByTestId } = render(<ConnectedAppsPanel />)
    fireEvent.click(getByTestId('connected-apps-button'))
    expect(getByTestId('app-fingerprint').textContent).toBe('AB12 CD34')
  })

  it('shows the waiting text when the key is unknown', () => {
    setup()
    const { getByTestId, getAllByText } = render(<ConnectedAppsPanel />)
    fireEvent.click(getByTestId('connected-apps-button'))
    expect(getAllByText('Waiting for the application key…')).toHaveLength(2)
  })

  it('closes the open panel from the toggle', () => {
    setup()
    const { getByTestId, queryByTestId } = render(<ConnectedAppsPanel />)
    const toggle = getByTestId('connected-apps-button')
    fireEvent.click(toggle)
    fireEvent.mouseDown(toggle)
    fireEvent.click(toggle)
    expect(queryByTestId('connected-apps')).toBeNull()
  })

  it('closes on an outside click', () => {
    setup()
    const { getByTestId, queryByTestId } = render(<ConnectedAppsPanel />)
    fireEvent.click(getByTestId('connected-apps-button'))
    fireEvent.mouseDown(document.body)
    expect(queryByTestId('connected-apps')).toBeNull()
  })

  it('labels its icon buttons', () => {
    setup()
    const { getByLabelText, queryByTestId } = render(<ConnectedAppsPanel />)
    fireEvent.click(getByLabelText('Connected applications'))
    fireEvent.click(getByLabelText('Close connected applications'))
    expect(queryByTestId('connected-apps')).toBeNull()
  })

  it('stays visible when E2EE is off and hides the fingerprint', () => {
    setup({ e2eeEnabled: false, e2eeIdentityFingerprints: new Map([['a1', 'AB12 CD34']]) })
    const { getByTestId, queryByTestId, queryByText } = render(<ConnectedAppsPanel />)
    fireEvent.click(getByTestId('connected-apps-button'))
    expect(getByTestId('connected-apps')).toBeTruthy()
    expect(queryByTestId('app-fingerprint')).toBeNull()
    expect(queryByText('Waiting for the application key…')).toBeNull()
  })
})
