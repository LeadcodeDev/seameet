import { describe, it, expect, vi, beforeEach } from 'vitest'
import type { ReactNode } from 'react'
import { render, screen, fireEvent } from '@testing-library/react'
import { MemoryRouter, Routes, Route, useLocation } from 'react-router-dom'
import LobbyPage from '@/pages/LobbyPage'
import RoomPage from '@/pages/RoomPage'

let callValues: Record<string, unknown>

vi.mock('@/context/CallContext', () => ({
  CallProvider: ({ children }: { children: ReactNode }) => children,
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

vi.mock('@/lib/e2ee-support', () => ({ isE2EESupported: () => true }))

function LocationProbe() {
  const location = useLocation()
  return <output data-testid="location">{location.pathname + location.search}</output>
}

function renderAt(path: string) {
  return render(
    <MemoryRouter initialEntries={[path]}>
      <Routes>
        <Route path="/" element={<LobbyPage />} />
        <Route path="/room/:code" element={<RoomPage />} />
      </Routes>
      <LocationProbe />
    </MemoryRouter>,
  )
}

function roomCodeInput() {
  return screen.getByTestId('input-room-code') as HTMLInputElement
}

describe('invite link', () => {
  beforeEach(() => {
    sessionStorage.clear()
    callValues = { fatalError: null, leave: () => {}, roomId: 'calm-fox-abc', chatMessages: [] }
  })

  it('prefills the lobby with the code from the link when the tab has no name', async () => {
    renderAt('/room/calm-fox-abc')
    expect(roomCodeInput().value).toBe('calm-fox-abc')
  })

  it('joins the room from the link', async () => {
    renderAt('/room/calm-fox-abc')
    fireEvent.change(screen.getByTestId('input-name'), { target: { value: 'Ann' } })
    fireEvent.click(screen.getByTestId('btn-join'))
    expect(sessionStorage.getItem('seameet-display-name')).toBe('Ann')
    expect(screen.getByTestId('location').textContent).toBe('/room/calm-fox-abc')
  })

  it('sends the session-expired button to the lobby with the room code', async () => {
    sessionStorage.setItem('seameet-display-name', 'Ann')
    callValues = { ...callValues, fatalError: { code: 401 } }
    renderAt('/room/calm-fox-abc')
    fireEvent.click(await screen.findByTestId('btn-relogin'))
    expect(roomCodeInput().value).toBe('calm-fox-abc')
  })
})
