import { describe, it, expect, vi } from 'vitest'
import { renderHook, act } from '@testing-library/react'
import { createElement, type ReactNode } from 'react'
import { MemoryRouter } from 'react-router-dom'
import { CallProvider, useCall } from '@/context/CallContext'
import { getLastMockWebSocket } from '../mocks/mock-websocket'
import { createMockStream, type MockMediaStreamTrack } from '../mocks/mock-media'
import type { SignalingMessage } from '@/types'

const forwarded = vi.hoisted(() => [] as Array<{ type: string }>)

vi.mock('@/hooks/useWebRTC', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/hooks/useWebRTC')>()
  return {
    ...actual,
    useWebRTC: (...args: Parameters<typeof actual.useWebRTC>) => {
      const result = actual.useWebRTC(...args)
      return {
        ...result,
        handleMessage: (msg: SignalingMessage) => {
          forwarded.push(msg)
          result.handleMessage(msg)
        },
      }
    },
  }
})

function flushAsync(ms = 30): Promise<void> {
  return act(async () => {
    await new Promise(resolve => setTimeout(resolve, ms))
  })
}

interface WrapperOptions {
  roomId?: string
  displayName?: string
  participantId?: string
  initialAudioEnabled?: boolean
  initialVideoEnabled?: boolean
}

function createWrapper(opts: WrapperOptions | string = {}) {
  // Support legacy call signature: createWrapper(roomId, displayName, participantId)
  const options: WrapperOptions = typeof opts === 'string' ? { roomId: opts } : opts
  const {
    roomId = 'test-room',
    displayName = 'Alice',
    participantId = 'p1',
    initialAudioEnabled,
    initialVideoEnabled,
  } = options
  return function Wrapper({ children }: { children: ReactNode }) {
    return createElement(
      MemoryRouter,
      { initialEntries: [`/room/${roomId}`] },
      createElement(
        CallProvider,
        {
          participantId,
          displayName,
          roomId,
          authToken: 'test-token',
          initialAudioEnabled,
          initialVideoEnabled,
        },
        children
      )
    )
  }
}

async function setupCall(opts: WrapperOptions = {}) {
  const roomId = opts.roomId ?? 'test-room'
  const wrapper = createWrapper(opts)
  const hook = renderHook(() => useCall(), { wrapper })

  // Wait for WS to open + join to fire
  await flushAsync(50)

  const ws = getLastMockWebSocket()

  // Simulate server sending 'ready' (the WS auto-opened and join was sent)
  await act(async () => {
    ws.serverPush({
      type: 'ready',
      room_id: roomId,
      initiator: true,
      peers: [],
    })
    await new Promise(resolve => setTimeout(resolve, 30))
  })

  return { hook, ws }
}

describe('CallContext', () => {
  it('A joins — sends join message with initial mute signals', async () => {
    const wrapper = createWrapper()
    renderHook(() => useCall(), { wrapper })

    await flushAsync(50)

    const ws = getLastMockWebSocket()
    const msgs = ws.drain()

    const joinMsg = msgs.find(m => m.type === 'join')
    expect(joinMsg).toBeDefined()
    expect(joinMsg).toMatchObject({
      type: 'join',
      participant: 'p1',
      room_id: 'test-room',
      display_name: 'Alice',
    })

    // Initial mute signals sent right after join
    expect(msgs.find(m => m.type === 'mute_video')).toBeDefined()
    expect(msgs.find(m => m.type === 'mute_audio')).toBeDefined()
  })

  it('A joins, B joins — A sees B via room_status', async () => {
    const { hook, ws } = await setupCall()

    // Answer the initial offer
    await act(async () => {
      ws.serverPush({
        type: 'answer',
        from: 'server',
        to: 'p1',
        room_id: 'test-room',
        sdp: 'mock-answer',
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    // Server sends room_status with B
    await act(async () => {
      ws.serverPush({
        type: 'room_status',
        room_id: 'test-room',
        participants: [
          { id: 'p1', audio_muted: false, video_muted: false, screen_sharing: false },
          { id: 'peer-b', display_name: 'Bob', audio_muted: false, video_muted: false, screen_sharing: false },
        ],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    expect(hook.result.current.remotePeers.has('peer-b')).toBe(true)
    expect(hook.result.current.remotePeers.get('peer-b')?.displayName).toBe('Bob')
  })

  it('C joins room with A and B already present', async () => {
    const wrapper = createWrapper({ roomId: 'room-abc', displayName: 'Charlie', participantId: 'p-charlie' })
    const hook = renderHook(() => useCall(), { wrapper })

    await flushAsync(50)
    const ws = getLastMockWebSocket()

    // Server sends ready with two existing peers
    await act(async () => {
      ws.serverPush({
        type: 'ready',
        room_id: 'room-abc',
        initiator: true,
        peers: ['peer-a', 'peer-b'],
        display_names: { 'peer-a': 'Alice', 'peer-b': 'Bob' },
      })
      await new Promise(resolve => setTimeout(resolve, 30))
    })

    expect(hook.result.current.remotePeers.size).toBe(2)
    expect(hook.result.current.remotePeers.get('peer-a')?.displayName).toBe('Alice')
    expect(hook.result.current.remotePeers.get('peer-b')?.displayName).toBe('Bob')
  })

  it('toggleAudio sends unmute_audio then mute_audio', async () => {
    const { hook, ws } = await setupCall()

    // Drain initial mute signals sent on join
    ws.drain()

    // Toggle to unmute (starts muted)
    await act(async () => {
      await hook.result.current.toggleAudio()
    })
    await flushAsync()

    let msgs = ws.drain()
    expect(msgs.find(m => m.type === 'unmute_audio')).toBeDefined()

    // Toggle to mute
    await act(async () => {
      await hook.result.current.toggleAudio()
    })
    await flushAsync()

    msgs = ws.drain()
    expect(msgs.find(m => m.type === 'mute_audio')).toBeDefined()
  })

  it('joins muted when no camera or mic can be opened (#99)', async () => {
    const originalGUM = navigator.mediaDevices.getUserMedia
    navigator.mediaDevices.getUserMedia = vi.fn().mockRejectedValue(new Error('NotFoundError'))
    try {
      renderHook(() => useCall(), { wrapper: createWrapper({ initialAudioEnabled: true, initialVideoEnabled: true }) })
      await flushAsync(50)

      const msgs = getLastMockWebSocket().drain()
      expect(msgs.find(m => m.type === 'mute_video')).toBeDefined()
      expect(msgs.find(m => m.type === 'mute_audio')).toBeDefined()
      expect(msgs.find(m => m.type === 'unmute_video')).toBeUndefined()
      expect(msgs.find(m => m.type === 'unmute_audio')).toBeUndefined()
    } finally {
      navigator.mediaDevices.getUserMedia = originalGUM
    }
  })

  it('toggleAudio without a microphone does not send unmute_audio (#99)', async () => {
    const originalGUM = navigator.mediaDevices.getUserMedia
    navigator.mediaDevices.getUserMedia = vi.fn(async (c?: MediaStreamConstraints) => {
      if (c?.audio) throw new Error('NotFoundError')
      return createMockStream(['video']) as unknown as MediaStream
    })
    try {
      const { hook, ws } = await setupCall()
      ws.drain()

      await act(async () => {
        await hook.result.current.toggleAudio()
      })
      await flushAsync()

      expect(ws.drain().find(m => m.type === 'unmute_audio')).toBeUndefined()
      expect(hook.result.current.audioEnabled).toBe(false)
    } finally {
      navigator.mediaDevices.getUserMedia = originalGUM
    }
  })

  it('an unplugged camera sends mute_video (#99)', async () => {
    const { hook, ws } = await setupCall({ initialVideoEnabled: true })
    ws.drain()

    const camera = hook.result.current.localStream!.getVideoTracks()[0] as unknown as MockMediaStreamTrack
    await act(async () => {
      camera.readyState = 'ended'
      camera.dispatchEvent(new Event('ended'))
    })
    await flushAsync()

    expect(ws.drain().find(m => m.type === 'mute_video')).toBeDefined()
    expect(hook.result.current.videoEnabled).toBe(false)
  })

  it('updateVideoSettings sends video_config_changed', async () => {
    const { hook, ws } = await setupCall()

    act(() => {
      hook.result.current.updateVideoSettings({ width: 1280, height: 720, frameRate: 30 })
    })
    await flushAsync()

    const msgs = ws.drain()
    const configMsg = msgs.find(m => m.type === 'video_config_changed')
    expect(configMsg).toBeDefined()
    expect(configMsg).toMatchObject({
      type: 'video_config_changed',
      width: 1280,
      height: 720,
      fps: 30,
    })
  })

  it('leave closes the WebSocket', async () => {
    const { hook, ws } = await setupCall()

    act(() => {
      hook.result.current.leave()
    })
    await flushAsync()

    expect(ws.readyState).toBe(WebSocket.CLOSED)
  })

  it('toggleVideo sends unmute_video / mute_video', async () => {
    const { hook, ws } = await setupCall()

    // Drain initial mute signals sent on join
    ws.drain()

    // Toggle to unmute (starts muted)
    await act(async () => {
      await hook.result.current.toggleVideo()
    })
    await flushAsync()

    let msgs = ws.drain()
    expect(msgs.find(m => m.type === 'unmute_video')).toBeDefined()

    // Toggle to mute
    await act(async () => {
      await hook.result.current.toggleVideo()
    })
    await flushAsync()

    msgs = ws.drain()
    expect(msgs.find(m => m.type === 'mute_video')).toBeDefined()
  })

  it('signalingState reflects open', async () => {
    const wrapper = createWrapper()
    const hook = renderHook(() => useCall(), { wrapper })

    await flushAsync(50)

    expect(hook.result.current.signalingState).toBe('open')
  })

  it('reconnecting becomes true after the WS drops post-open', async () => {
    const { hook, ws } = await setupCall()
    expect(hook.result.current.signalingState).toBe('open')
    expect(hook.result.current.reconnecting).toBe(false)

    await act(async () => {
      ws.close()
      await new Promise(resolve => setTimeout(resolve, 30))
    })

    expect(hook.result.current.signalingState).not.toBe('open')
    expect(hook.result.current.reconnecting).toBe(true)
  })

  it('inbound error 401 surfaces fatalError', async () => {
    const { hook, ws } = await setupCall()
    expect(hook.result.current.fatalError).toBeNull()

    await act(async () => {
      ws.serverPush({ type: 'error', code: 401, message: 'token rejected' })
      await new Promise(resolve => setTimeout(resolve, 30))
    })

    expect(hook.result.current.fatalError).toEqual({ code: 401, message: 'token rejected' })
  })

  it('a lost media session is not a fatal error', async () => {
    const { hook, ws } = await setupCall()
    forwarded.length = 0

    await act(async () => {
      ws.serverPush({ type: 'error', code: 503, message: 'media session ended, send a new offer' })
      await new Promise(resolve => setTimeout(resolve, 30))
    })

    expect(hook.result.current.fatalError).toBeNull()
    expect(forwarded.some(m => m.type === 'error')).toBe(true)
  })

  it('inbound error 403 surfaces fatalError', async () => {
    const { hook, ws } = await setupCall()

    await act(async () => {
      ws.serverPush({ type: 'error', code: 403, message: 'e2ee_required' })
      await new Promise(resolve => setTimeout(resolve, 30))
    })

    expect(hook.result.current.fatalError).toEqual({ code: 403, message: 'e2ee_required' })
  })

  it('a non-fatal error is forwarded but not surfaced as fatal', async () => {
    const { hook, ws } = await setupCall()
    forwarded.length = 0

    await act(async () => {
      ws.serverPush({ type: 'error', code: 409, message: 'offer before join' })
      ws.serverPush({ type: 'error', code: 400, message: 'offer not accepted' })
      await new Promise(resolve => setTimeout(resolve, 30))
    })

    expect(hook.result.current.fatalError).toBeNull()
    expect(forwarded.filter(m => m.type === 'error')).toHaveLength(2)
  })

  it.each([
    [409, 'participant id is taken'],
    [400, 'invalid room_id (max 128 chars, no control chars)'],
  ])('a join refused with %i before ready surfaces fatalError', async (code, message) => {
    const wrapper = createWrapper()
    const hook = renderHook(() => useCall(), { wrapper })
    await flushAsync(50)
    const ws = getLastMockWebSocket()

    await act(async () => {
      ws.serverPush({ type: 'error', code, message })
      await new Promise(resolve => setTimeout(resolve, 30))
    })

    expect(hook.result.current.fatalError).toEqual({ code, message })
  })

  it('a chat message sent while offline is not replayed and is reported as not sent', async () => {
    const { hook, ws } = await setupCall()

    await act(async () => {
      ws.close()
      await new Promise(resolve => setTimeout(resolve, 30))
    })
    await act(async () => {
      hook.result.current.sendChatMessage('hello')
    })
    await flushAsync(1200)

    const next = getLastMockWebSocket()
    expect(next).not.toBe(ws)
    expect(next.drain().some(m => m.type === 'chat_message')).toBe(false)
    expect(hook.result.current.chatMessages.some(m => m.system)).toBe(true)
  })

  it('duplicate chat messages (same id) are not appended twice', async () => {
    const { hook } = await setupCall()

    const chatMsg = {
      type: 'chat_message' as const,
      from: 'peer-b',
      room_id: 'test-room',
      content: 'hello',
      display_name: 'Bob',
      timestamp: 1000000,
    } as SignalingMessage

    // Re-fetch the current socket immediately before pushing — guards against
    // a prior-test reconnect having replaced the captured ws reference.
    const currentWs = getLastMockWebSocket()

    // Deliver the same message twice (simulating server replay on reconnect)
    await act(async () => {
      currentWs.serverPush(chatMsg)
      currentWs.serverPush(chatMsg)
      await new Promise(resolve => setTimeout(resolve, 50))
    })

    expect(hook.result.current.chatMessages).toHaveLength(1)
    expect(hook.result.current.chatMessages[0]).toMatchObject({
      id: 'peer-b-1000000',
      from: 'peer-b',
      content: 'hello',
    })
  })

  it('fatalError is cleared when signaling reconnects', async () => {
    const { hook } = await setupCall()

    // Re-fetch the current socket immediately before pushing — guards against
    // a stale reference if a prior-test reconnect ran between setupCall and here.
    const ws = getLastMockWebSocket()

    // Trigger a fatal error; poll until the state propagates rather than
    // sleeping a fixed interval (robust under scheduler load in the full suite).
    await act(async () => {
      ws.serverPush({ type: 'error', code: 401, message: 'token rejected' })
    })
    await vi.waitFor(
      () => expect(hook.result.current.fatalError).toEqual({ code: 401, message: 'token rejected' }),
      { timeout: 2000 },
    )

    // Simulate WS drop — poll until state reflects 'closed'.
    await act(async () => {
      ws.close()
    })
    await vi.waitFor(
      () => expect(hook.result.current.signalingState).toBe('closed'),
      { timeout: 2000 },
    )

    // Poll until the reconnect fires, the new WebSocket opens, and the hook
    // reports 'open' again — no hardcoded sleep for the 1 000 ms reconnect timer.
    await vi.waitFor(
      () => expect(hook.result.current.signalingState).toBe('open'),
      { timeout: 5000 },
    )
    // The error is cleared by an effect that runs after the 'open' render
    // commits, so it can land one render later: poll for it too.
    await vi.waitFor(
      () => expect(hook.result.current.fatalError).toBeNull(),
      { timeout: 2000 },
    )
  })

  it('recording errors are notices, not fatal', async () => {
    const { hook, ws } = await setupCall()
    forwarded.length = 0

    await act(async () => {
      ws.serverPush({ type: 'error', code: 403, message: 'recording: host role required' })
      await new Promise(resolve => setTimeout(resolve, 30))
    })

    expect(hook.result.current.recordingNotice).toBe('recording: host role required')
    expect(hook.result.current.fatalError).toBeNull()
    expect(forwarded.some(m => m.type === 'error')).toBe(false)

    await act(async () => {
      hook.result.current.dismissRecordingNotice()
    })
    expect(hook.result.current.recordingNotice).toBeNull()
  })

  it('recording messages are not forwarded to webrtc', async () => {
    const { hook, ws } = await setupCall()
    forwarded.length = 0

    await act(async () => {
      ws.serverPush({ type: 'recording_started', room_id: 'test-room', recording: { recording_id: 'r1', elapsed_ms: 0 } })
      await new Promise(resolve => setTimeout(resolve, 30))
    })
    expect(hook.result.current.recording?.recordingId).toBe('r1')

    await act(async () => {
      ws.serverPush({ type: 'recording_stopped', room_id: 'test-room', recording_id: 'r1', reason: 'stopped' })
      await new Promise(resolve => setTimeout(resolve, 30))
    })
    expect(hook.result.current.recording).toBeNull()
    expect(forwarded.some(m => m.type.startsWith('recording_'))).toBe(false)

    await act(async () => {
      ws.serverPush({ type: 'room_status', room_id: 'test-room', participants: [] })
      await new Promise(resolve => setTimeout(resolve, 30))
    })
    expect(forwarded.some(m => m.type === 'room_status')).toBe(true)
  })

  it('startRecording sends start_recording with from and room_id', async () => {
    const { hook, ws } = await setupCall()
    ws.drain()

    await act(async () => {
      hook.result.current.startRecording()
    })

    expect(ws.drain()).toContainEqual({ type: 'start_recording', from: 'p1', room_id: 'test-room' })

    await act(async () => {
      hook.result.current.stopRecording()
    })
    expect(ws.drain()).toContainEqual({ type: 'stop_recording', from: 'p1', room_id: 'test-room' })
  })
})
