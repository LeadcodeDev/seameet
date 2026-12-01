import { describe, it, expect, vi, beforeEach } from 'vitest'
import { render, screen, fireEvent, cleanup } from '@testing-library/react'
import { ControlBar } from '@/components/ControlBar'
import React from 'react'

// ── Mock useCall ────────────────────────────────────────────────────────

const mockLeave = vi.fn()
const mockToggleAudio = vi.fn()
const mockToggleVideo = vi.fn()
const mockStartScreenShare = vi.fn()
const mockStopScreenShare = vi.fn()
const mockStartRecording = vi.fn()
const mockStopRecording = vi.fn()

let callValues: Record<string, unknown>

vi.mock('@/context/CallContext', () => ({
  useCall: () => callValues,
}))

// Mock sub-components that use useCall
vi.mock('@/components/VideoSettingsPopover', () => ({
  VideoSettingsPopover: () => <div data-testid="video-settings" />,
}))
vi.mock('@/components/ConnectedAppsPanel', () => ({
  ConnectedAppsPanel: () => null,
}))
vi.mock('@/components/SafetyNumberPanel', () => ({
  SafetyNumberPanel: () => <div data-testid="safety-panel" />,
}))

// Mock Radix Tooltip to avoid TooltipProvider requirement
vi.mock('@/components/ui/tooltip', async () => {
  const { forwardRef, isValidElement } = await vi.importActual<typeof import('react')>('react')
  return {
    Tooltip: ({ children }: { children: React.ReactNode }) => <>{children}</>,
    TooltipTrigger: forwardRef(({ children, asChild, ...props }: { children: React.ReactNode; asChild?: boolean; [key: string]: unknown }, _ref: React.Ref<HTMLElement>) => {
      if (asChild && isValidElement(children)) return children
      return <span {...props}>{children}</span>
    }),
    TooltipContent: ({ children }: { children: React.ReactNode }) => <span>{children}</span>,
  }
})

function setCallValues(overrides: Record<string, unknown> = {}) {
  callValues = {
    audioEnabled: true,
    videoEnabled: true,
    toggleAudio: mockToggleAudio,
    toggleVideo: mockToggleVideo,
    startScreenShare: mockStartScreenShare,
    stopScreenShare: mockStopScreenShare,
    localScreenStream: null,
    leave: mockLeave,
    roomId: 'test-room',
    e2eeEnabled: false,
    localRole: 'host',
    recording: null,
    startRecording: mockStartRecording,
    stopRecording: mockStopRecording,
    ...overrides,
  }
}

describe('ControlBar', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    setCallValues()
  })

  it('mic button calls toggleAudio', () => {
    render(<ControlBar />)
    fireEvent.click(screen.getByTestId('btn-toggle-mic'))
    expect(mockToggleAudio).toHaveBeenCalledOnce()
  })

  it('camera button calls toggleVideo', () => {
    render(<ControlBar />)
    fireEvent.click(screen.getByTestId('btn-toggle-camera'))
    expect(mockToggleVideo).toHaveBeenCalledOnce()
  })

  it('leave button calls leave', () => {
    render(<ControlBar />)
    fireEvent.click(screen.getByTestId('btn-leave'))
    expect(mockLeave).toHaveBeenCalledOnce()
  })

  it('screen share button calls startScreenShare when not sharing', () => {
    setCallValues({ localScreenStream: null })
    render(<ControlBar />)
    fireEvent.click(screen.getByTestId('btn-screen-share'))
    expect(mockStartScreenShare).toHaveBeenCalledOnce()
  })

  it('screen share button calls stopScreenShare when sharing', () => {
    setCallValues({ localScreenStream: new MediaStream() })
    render(<ControlBar />)
    fireEvent.click(screen.getByTestId('btn-screen-share'))
    expect(mockStopScreenShare).toHaveBeenCalledOnce()
  })

  it('has correct data-testid attributes', () => {
    render(<ControlBar />)
    expect(screen.getByTestId('btn-toggle-mic')).toBeDefined()
    expect(screen.getByTestId('btn-toggle-camera')).toBeDefined()
    expect(screen.getByTestId('btn-leave')).toBeDefined()
    expect(screen.getByTestId('btn-screen-share')).toBeDefined()
  })

  it('record button is shown to hosts only', () => {
    setCallValues({ localRole: 'member' })
    render(<ControlBar />)
    expect(screen.queryByTestId('btn-record')).toBeNull()
  })

  it('record button starts and stops', () => {
    render(<ControlBar />)
    const idle = screen.getByTestId('btn-record')
    expect(idle.getAttribute('data-recording')).toBe('off')
    expect(idle.getAttribute('aria-label')).toBe('Start recording')
    fireEvent.click(idle)
    expect(mockStartRecording).toHaveBeenCalledOnce()
    cleanup()

    setCallValues({ recording: { recordingId: 'r1', startedAtMs: 0 } })
    render(<ControlBar />)
    const active = screen.getByTestId('btn-record')
    expect(active.getAttribute('data-recording')).toBe('on')
    expect(active.getAttribute('aria-label')).toBe('Stop recording')
    fireEvent.click(active)
    expect(mockStopRecording).toHaveBeenCalledOnce()
  })
})
