import { describe, it, expect, vi, beforeEach } from 'vitest'
import { useEffect, type ReactNode } from 'react'
import { render, screen } from '@testing-library/react'
import { MemoryRouter, Routes, Route } from 'react-router-dom'
import RoomPage from '@/pages/RoomPage'

let callValues: Record<string, unknown>
let providerMounted = false

function FakeCallProvider({ children }: { children: ReactNode }) {
  useEffect(() => {
    providerMounted = true
    return () => {
      providerMounted = false
    }
  }, [])
  return children
}

vi.mock('@/context/CallContext', () => ({
  CallProvider: (props: { children: ReactNode }) => FakeCallProvider(props),
  useCall: () => callValues,
}))

vi.mock('@/hooks/useRoomSession', () => ({
  useRoomSession: () => ({
    session: { participantId: 'p1' },
    status: 'ready',
    error: null,
    retry: () => {},
  }),
}))

vi.mock('@/components/VideoGrid', () => ({ VideoGrid: () => null }))
vi.mock('@/components/ControlBar', () => ({ ControlBar: () => null }))
vi.mock('@/components/RecordingBanner', () => ({ RecordingBanner: () => null }))
vi.mock('@/components/IdentityChangeBanner', () => ({ IdentityChangeBanner: () => null }))
vi.mock('@/components/AppKeyAccessBanner', () => ({ AppKeyAccessBanner: () => null }))

function renderRoom() {
  return render(
    <MemoryRouter initialEntries={['/room/calm-fox-abc']}>
      <Routes>
        <Route path="/room/:code" element={<RoomPage />} />
      </Routes>
    </MemoryRouter>,
  )
}

describe('session expired', () => {
  beforeEach(() => {
    sessionStorage.clear()
    sessionStorage.setItem('seameet-display-name', 'Ann')
    providerMounted = false
    callValues = { fatalError: null, leave: () => {}, roomId: 'calm-fox-abc', chatMessages: [] }
  })

  it('keeps the call running while the session is valid', async () => {
    renderRoom()
    await vi.waitFor(() => expect(providerMounted).toBe(true))
  })

  it('tears the call down when the token is rejected', async () => {
    callValues = { ...callValues, fatalError: { code: 401, message: 'unauthorized' } }
    renderRoom()
    await screen.findByTestId('btn-relogin')
    await vi.waitFor(() => expect(providerMounted).toBe(false))
  })
})
