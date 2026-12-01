import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { render, screen, cleanup, act } from '@testing-library/react'
import { RecordingBanner } from '@/components/RecordingBanner'

let callValues: Record<string, unknown>

vi.mock('@/context/CallContext', () => ({
  useCall: () => callValues,
}))

describe('RecordingBanner', () => {
  beforeEach(() => {
    vi.useFakeTimers()
    vi.setSystemTime(10_000_000)
  })
  afterEach(() => {
    cleanup()
    vi.useRealTimers()
  })

  it('renders nothing without a recording', () => {
    callValues = { recording: null }
    render(<RecordingBanner />)
    expect(screen.queryByTestId('recording-banner')).toBeNull()
  })

  it('shows the banner text', () => {
    callValues = { recording: { recordingId: 'r1', startedAtMs: 10_000_000 } }
    render(<RecordingBanner />)
    const banner = screen.getByTestId('recording-banner')
    expect(banner.getAttribute('data-recording-id')).toBe('r1')
    expect(banner.getAttribute('role')).toBe('status')
    expect(banner.textContent).toContain('This meeting is being recorded')
    expect(banner.textContent).not.toContain('since')
  })

  it('late joiner sees since N min', () => {
    callValues = { recording: { recordingId: 'r1', startedAtMs: 10_000_000 - 5 * 60_000 } }
    render(<RecordingBanner />)
    expect(screen.getByTestId('recording-banner').textContent).toContain('since 5 min')
  })

  it('re-renders every 30 s', () => {
    callValues = { recording: { recordingId: 'r1', startedAtMs: 10_000_000 } }
    render(<RecordingBanner />)
    act(() => {
      vi.advanceTimersByTime(60_000)
    })
    expect(screen.getByTestId('recording-banner').textContent).toContain('since 1 min')
  })
})
