import { describe, it, expect, vi } from 'vitest'
import { renderHook, act } from '@testing-library/react'
import { useSignaling } from '@/hooks/useSignaling'
import { getLastMockWebSocket } from '../mocks/mock-websocket'
import { flushMicrotasks, drainMessages, serverPush } from '../helpers/test-ctx'
import type { SignalingMessage } from '@/types'

function renderSignaling(onMessage = vi.fn()) {
  return renderHook(() => useSignaling({ url: 'ws://test:3001', onMessage }))
}

describe('useSignaling', () => {
  it('connects and reports open state', async () => {
    const { result } = renderSignaling()
    expect(result.current.state).toBe('connecting')

    await flushMicrotasks()

    expect(result.current.state).toBe('open')
  })

  it('join() sends correct message', async () => {
    const { result } = renderSignaling()
    await flushMicrotasks()
    const ws = getLastMockWebSocket()

    act(() => {
      result.current.join('p1', 'room-1', 'Alice')
    })

    const msgs = drainMessages(ws)
    expect(msgs).toContainEqual({
      type: 'join',
      participant: 'p1',
      room_id: 'room-1',
      display_name: 'Alice',
      protocol: 1,
    })
  })

  it('sendMuteAudio sends mute_audio message', async () => {
    const { result } = renderSignaling()
    await flushMicrotasks()
    const ws = getLastMockWebSocket()

    act(() => {
      result.current.sendMuteAudio('p1', 'room-1')
    })

    const msgs = drainMessages(ws)
    expect(msgs).toContainEqual({
      type: 'mute_audio',
      from: 'p1',
      room_id: 'room-1',
    })
  })

  it('sendUnmuteAudio sends unmute_audio message', async () => {
    const { result } = renderSignaling()
    await flushMicrotasks()
    const ws = getLastMockWebSocket()

    act(() => {
      result.current.sendUnmuteAudio('p1', 'room-1')
    })

    const msgs = drainMessages(ws)
    expect(msgs).toContainEqual({
      type: 'unmute_audio',
      from: 'p1',
      room_id: 'room-1',
    })
  })

  it('sendVideoConfig sends video_config_changed message', async () => {
    const { result } = renderSignaling()
    await flushMicrotasks()
    const ws = getLastMockWebSocket()

    act(() => {
      result.current.sendVideoConfig('p1', 'room-1', 1280, 720, 30)
    })

    const msgs = drainMessages(ws)
    expect(msgs).toContainEqual({
      type: 'video_config_changed',
      from: 'p1',
      room_id: 'room-1',
      width: 1280,
      height: 720,
      fps: 30,
    })
  })

  it('incoming messages dispatch to onMessage callback', async () => {
    const onMessage = vi.fn()
    renderSignaling(onMessage)
    await flushMicrotasks()
    const ws = getLastMockWebSocket()

    const readyMsg: SignalingMessage = {
      type: 'ready',
      room_id: 'room-1',
      initiator: true,
      peers: [],
    }

    await serverPush(ws, readyMsg)

    expect(onMessage).toHaveBeenCalledWith(readyMsg)
  })

  it('send is no-op when socket closed', async () => {
    const { result } = renderSignaling()
    await flushMicrotasks()
    const ws = getLastMockWebSocket()

    ws.close()

    // Should not throw
    act(() => {
      result.current.send({ type: 'mute_audio', from: 'p1', room_id: 'room-1' })
    })

    const msgs = drainMessages(ws)
    expect(msgs).toHaveLength(0)
  })

  it('drops user actions sent while the socket is down instead of replaying them after rejoin', async () => {
    const { result } = renderSignaling()
    await flushMicrotasks()
    const ws = getLastMockWebSocket()

    ws.close()
    drainMessages(ws)

    act(() => {
      result.current.sendChatMessage('p1', 'room-1', 'hello world', 'Alice')
      result.current.send({ type: 'start_recording', from: 'p1', room_id: 'room-1' })
      result.current.send({ type: 'request_keyframe', from: 'p1', target: 'p2', room_id: 'room-1' })
    })

    ws.readyState = ws.OPEN
    act(() => {
      result.current.join('p1', 'room-1', 'Alice')
    })

    const types = drainMessages(ws).map(m => m.type)
    expect(types).toEqual(['join'])
  })

  it('replays only the latest mute and video config state after rejoin', async () => {
    const { result } = renderSignaling()
    await flushMicrotasks()
    const ws = getLastMockWebSocket()

    ws.close()
    drainMessages(ws)

    act(() => {
      result.current.sendMuteAudio('p1', 'room-1')
      result.current.sendVideoConfig('p1', 'room-1', 640, 480, 24)
      result.current.send({ type: 'mute_video', from: 'p1', room_id: 'room-1' })
      result.current.sendUnmuteAudio('p1', 'room-1')
      result.current.sendVideoConfig('p1', 'room-1', 1280, 720, 30)
    })

    ws.readyState = ws.OPEN
    act(() => {
      result.current.join('p1', 'room-1', 'Alice')
    })

    const msgs = drainMessages(ws)
    expect(msgs.map(m => m.type)).toEqual(['join', 'mute_video', 'unmute_audio', 'video_config_changed'])
    expect(msgs[3]).toMatchObject({ width: 1280, height: 720, fps: 30 })
  })

  it('does not queue an offer (SDP regenerated on rejoin)', async () => {
    const { result } = renderSignaling()
    await flushMicrotasks()
    const ws = getLastMockWebSocket()

    // Drive socket to non-OPEN state
    ws.close()
    drainMessages(ws)

    // Call sendOffer while socket is closed
    act(() => {
      result.current.sendOffer('p1', 'room-1', 'v=0\r\n...')
    })

    // Bring socket back to OPEN
    ws.readyState = ws.OPEN

    // Call join
    act(() => {
      result.current.join('p1', 'room-1', 'Alice')
    })

    const msgs = drainMessages(ws)

    // The offer must NOT have been sent (neither immediately nor after rejoin)
    const offerMsg = msgs.find(m => m.type === 'offer')
    expect(offerMsg).toBeUndefined()
  })
})
