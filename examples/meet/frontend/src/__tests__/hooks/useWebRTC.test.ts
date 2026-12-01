import { describe, it, expect, vi } from 'vitest'
import { renderHook, act } from '@testing-library/react'
import { useWebRTC, clampToBwe, MEDIA_SESSION_ENDED } from '@/hooks/useWebRTC'
import type { UseSignalingReturn } from '@/hooks/useSignaling'
import type { SignalingMessage } from '@/types'
import { createMockStream } from '../mocks/mock-media'
import { MockRTCPeerConnection } from '../mocks/mock-rtc'

function createMockSignaling(): UseSignalingReturn & { _sent: SignalingMessage[] } {
  const sent: SignalingMessage[] = []
  return {
    _sent: sent,
    state: 'open',
    send: vi.fn((msg: SignalingMessage) => sent.push(msg)),
    join: vi.fn(),
    sendOffer: vi.fn((from, roomId, sdp) => sent.push({ type: 'offer', from, to: null, room_id: roomId, sdp })),
    sendAnswer: vi.fn(),
    sendIceCandidate: vi.fn(),
    sendMuteAudio: vi.fn(),
    sendUnmuteAudio: vi.fn(),
    sendVideoConfig: vi.fn(),
    reconnect: vi.fn(),
  }
}

function renderWebRTC(signaling?: ReturnType<typeof createMockSignaling>) {
  const sig = signaling ?? createMockSignaling()
  const localStream = createMockStream(['audio', 'video']) as unknown as MediaStream
  return {
    signaling: sig,
    ...renderHook(() =>
      useWebRTC({
        participantId: 'p1',
        roomId: 'room-1',
        localStream,
        signaling: sig,
        videoSettings: { width: 640, height: 480, frameRate: 24 },
      })
    ),
  }
}

const part = (id: string) => ({ id, audio_muted: false, video_muted: false, screen_sharing: false })

async function join(result: { current: ReturnType<typeof useWebRTC> }) {
  await act(async () => {
    result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: [] })
    await new Promise(r => setTimeout(r, 20))
  })
}

async function send(result: { current: ReturnType<typeof useWebRTC> }, msg: SignalingMessage) {
  await act(async () => {
    result.current.handleMessage(msg)
    await new Promise(r => setTimeout(r, 10))
  })
}

function routed(from: string, audio_mid: string, video_mid: string): SignalingMessage {
  return { type: 'source_routed', from, room_id: 'room-1', audio_mid, video_mid }
}

function status(...ids: string[]): SignalingMessage {
  return { type: 'room_status', room_id: 'room-1', participants: ['p1', ...ids].map(part) }
}

function receiverIds(mids: string[]): string[] {
  const pc = MockRTCPeerConnection.instances.at(-1)!
  return mids.map(m => pc.getTransceivers().find(t => t.mid === m)!.receiver.track.id).sort()
}

function streamIds(result: { current: ReturnType<typeof useWebRTC> }, id: string): string[] {
  return result.current.remotePeers.get(id)!.stream.getTracks().map(t => t.id).sort()
}

async function flushAsync(): Promise<void> {
  await act(async () => {
    await new Promise(resolve => setTimeout(resolve, 20))
  })
}

describe('useWebRTC', () => {
  it('ready creates PC and sends offer', async () => {
    const { result, signaling } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({
        type: 'ready',
        room_id: 'room-1',
        initiator: true,
        peers: [],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    expect(signaling.sendOffer).toHaveBeenCalled()
  })

  it('uses no third-party ICE server by default', async () => {
    const { result } = renderWebRTC()
    await join(result)

    const pc = MockRTCPeerConnection.instances.at(-1)!
    expect(pc.config?.iceServers ?? []).toEqual([])
  })

  it('ready with peers creates entries in remotePeers', async () => {
    const { result } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({
        type: 'ready',
        room_id: 'room-1',
        initiator: true,
        peers: ['peer-a', 'peer-b'],
        display_names: { 'peer-a': 'Alice', 'peer-b': 'Bob' },
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    expect(result.current.remotePeers.size).toBe(2)
    expect(result.current.remotePeers.get('peer-a')?.displayName).toBe('Alice')
    expect(result.current.remotePeers.get('peer-b')?.displayName).toBe('Bob')
  })

  it('room_status adds new peer to map', async () => {
    const { result } = renderWebRTC()

    // First send ready to initialize PC
    await act(async () => {
      result.current.handleMessage({
        type: 'ready',
        room_id: 'room-1',
        initiator: true,
        peers: [],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    await act(async () => {
      result.current.handleMessage({
        type: 'room_status',
        room_id: 'room-1',
        participants: [
          { id: 'p1', audio_muted: false, video_muted: false, screen_sharing: false },
          { id: 'peer-c', display_name: 'Charlie', audio_muted: false, video_muted: false, screen_sharing: false },
        ],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    expect(result.current.remotePeers.has('peer-c')).toBe(true)
    expect(result.current.remotePeers.get('peer-c')?.displayName).toBe('Charlie')
  })

  it('room_status apps never create remote peers', async () => {
    const { result } = renderWebRTC()
    await act(async () => {
      result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: [] })
      await new Promise(resolve => setTimeout(resolve, 20))
    })
    await act(async () => {
      result.current.handleMessage({
        type: 'room_status',
        room_id: 'room-1',
        participants: [
          { id: 'p1', audio_muted: false, video_muted: false, screen_sharing: false },
          { id: 'peer-c', audio_muted: false, video_muted: false, screen_sharing: false },
        ],
        apps: [{ id: 'app-1', name: 'Notes', purpose: 'notes' }],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })
    expect(result.current.remotePeers.size).toBe(1)
    expect(result.current.remotePeers.has('app-1')).toBe(false)
  })

  it('room_status sets remote peer role and local role', async () => {
    const { result } = renderWebRTC()
    await join(result)

    await send(result, {
      type: 'room_status',
      room_id: 'room-1',
      participants: [
        { ...part('p1'), role: 'host' },
        part('peer-d'),
      ],
    })

    expect(result.current.localRole).toBe('host')
    expect(result.current.remotePeers.get('peer-d')?.role).toBe('member')
  })

  it('room_status sets local display name from server', async () => {
    const { result } = renderWebRTC()
    await join(result)

    await send(result, {
      type: 'room_status',
      room_id: 'room-1',
      participants: [{ ...part('p1'), display_name: 'Awen MILLE' }],
    })

    expect(result.current.localDisplayName).toBe('Awen MILLE')
  })

  it('room_status removes peer no longer present', async () => {
    const { result } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({
        type: 'ready',
        room_id: 'room-1',
        initiator: true,
        peers: ['peer-a'],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    expect(result.current.remotePeers.has('peer-a')).toBe(true)

    await act(async () => {
      result.current.handleMessage({
        type: 'room_status',
        room_id: 'room-1',
        participants: [
          { id: 'p1', audio_muted: false, video_muted: false, screen_sharing: false },
        ],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    expect(result.current.remotePeers.has('peer-a')).toBe(false)
  })

  it('room_status sets audioMuted on peer', async () => {
    const { result } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({
        type: 'ready',
        room_id: 'room-1',
        initiator: true,
        peers: ['peer-a'],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    await act(async () => {
      result.current.handleMessage({
        type: 'room_status',
        room_id: 'room-1',
        participants: [
          { id: 'p1', audio_muted: false, video_muted: false, screen_sharing: false },
          { id: 'peer-a', audio_muted: true, video_muted: false, screen_sharing: false },
        ],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    expect(result.current.remotePeers.get('peer-a')?.audioMuted).toBe(true)
  })

  it('room_status clears audioMuted on peer', async () => {
    const { result } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({
        type: 'ready',
        room_id: 'room-1',
        initiator: true,
        peers: ['peer-a'],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    // Mute first
    await act(async () => {
      result.current.handleMessage({
        type: 'room_status',
        room_id: 'room-1',
        participants: [
          { id: 'p1', audio_muted: false, video_muted: false, screen_sharing: false },
          { id: 'peer-a', audio_muted: true, video_muted: false, screen_sharing: false },
        ],
      })
      await new Promise(resolve => setTimeout(resolve, 10))
    })
    expect(result.current.remotePeers.get('peer-a')?.audioMuted).toBe(true)

    // Then unmute
    await act(async () => {
      result.current.handleMessage({
        type: 'room_status',
        room_id: 'room-1',
        participants: [
          { id: 'p1', audio_muted: false, video_muted: false, screen_sharing: false },
          { id: 'peer-a', audio_muted: false, video_muted: false, screen_sharing: false },
        ],
      })
      await new Promise(resolve => setTimeout(resolve, 10))
    })
    expect(result.current.remotePeers.get('peer-a')?.audioMuted).toBe(false)
  })

  it('room_status toggles videoMuted', async () => {
    const { result } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({
        type: 'ready',
        room_id: 'room-1',
        initiator: true,
        peers: ['peer-a'],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    await act(async () => {
      result.current.handleMessage({
        type: 'room_status',
        room_id: 'room-1',
        participants: [
          { id: 'p1', audio_muted: false, video_muted: false, screen_sharing: false },
          { id: 'peer-a', audio_muted: false, video_muted: true, screen_sharing: false },
        ],
      })
      await new Promise(resolve => setTimeout(resolve, 10))
    })
    expect(result.current.remotePeers.get('peer-a')?.videoMuted).toBe(true)

    await act(async () => {
      result.current.handleMessage({
        type: 'room_status',
        room_id: 'room-1',
        participants: [
          { id: 'p1', audio_muted: false, video_muted: false, screen_sharing: false },
          { id: 'peer-a', audio_muted: false, video_muted: false, screen_sharing: false },
        ],
      })
      await new Promise(resolve => setTimeout(resolve, 10))
    })
    expect(result.current.remotePeers.get('peer-a')?.videoMuted).toBe(false)
  })

  it('screen_share_routed binds the screen transceiver to the server-given mid', async () => {
    const { result } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({
        type: 'ready',
        room_id: 'room-1',
        initiator: true,
        peers: ['peer-a'],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    // Provide an answer so renegotiation completes
    await act(async () => {
      result.current.handleMessage({
        type: 'answer',
        from: 'server',
        to: 'p1',
        room_id: 'room-1',
        sdp: 'mock-answer-sdp',
      })
      await new Promise(resolve => setTimeout(resolve, 10))
    })

    // Pick a concrete free video transceiver mid from the live pc:
    // one that is NOT peer-a's audioMid/videoMid and has no sender.track.
    const pc = MockRTCPeerConnection.instances.at(-1)!
    const peerA = result.current.remotePeers.get('peer-a')!
    const usedMids = new Set([peerA.audioMid, peerA.videoMid])
    const freeVideoTransceiver = pc.getTransceivers().find(
      t => t.mid !== null &&
           !usedMids.has(t.mid) &&
           t.receiver.track.kind === 'video' &&
           t.sender.track === null,
    )!
    const screenMid = freeVideoTransceiver.mid!

    await act(async () => {
      result.current.handleMessage({
        type: 'screen_share_routed',
        from: 'peer-a',
        mid: screenMid,
        room_id: 'room-1',
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    const peer = result.current.remotePeers.get('peer-a')
    expect(peer?.screenTransceiver?.mid).toBe(screenMid)
    expect(peer?.screenStream).not.toBeNull()
  })

  it('screen_share_started alone does not bind screenTransceiver (only screen_share_routed binds)', async () => {
    const { result } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({
        type: 'ready',
        room_id: 'room-1',
        initiator: true,
        peers: ['peer-a'],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    await act(async () => {
      result.current.handleMessage({
        type: 'answer',
        from: 'server',
        to: 'p1',
        room_id: 'room-1',
        sdp: 'mock-answer-sdp',
      })
      await new Promise(resolve => setTimeout(resolve, 10))
    })

    await act(async () => {
      result.current.handleMessage({
        type: 'screen_share_started',
        from: 'peer-a',
        room_id: 'room-1',
        track_id: 0,
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    const peer = result.current.remotePeers.get('peer-a')
    expect(peer?.screenTransceiver).toBeNull()
    expect(peer?.screenStream).toBeNull()
  })

  it('screen_share_stopped clears screenStream on peer', async () => {
    const { result } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({
        type: 'ready',
        room_id: 'room-1',
        initiator: true,
        peers: ['peer-a'],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    // Answer
    await act(async () => {
      result.current.handleMessage({
        type: 'answer', from: 'server', to: 'p1', room_id: 'room-1', sdp: 'mock-answer-sdp',
      })
      await new Promise(resolve => setTimeout(resolve, 10))
    })

    // Bind via screen_share_routed (authoritative mid from server)
    const pc = MockRTCPeerConnection.instances.at(-1)!
    const peerA = result.current.remotePeers.get('peer-a')!
    const usedMids = new Set([peerA.audioMid, peerA.videoMid])
    const freeVideoTransceiver = pc.getTransceivers().find(
      t => t.mid !== null &&
           !usedMids.has(t.mid) &&
           t.receiver.track.kind === 'video' &&
           t.sender.track === null,
    )!
    const screenMid = freeVideoTransceiver.mid!

    await act(async () => {
      result.current.handleMessage({
        type: 'screen_share_routed', from: 'peer-a', mid: screenMid, room_id: 'room-1',
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    expect(result.current.remotePeers.get('peer-a')?.screenTransceiver).not.toBeNull()

    // Stop screen share
    await act(async () => {
      result.current.handleMessage({
        type: 'screen_share_stopped', from: 'peer-a', room_id: 'room-1', track_id: 0,
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    const peer = result.current.remotePeers.get('peer-a')
    expect(peer?.screenStream).toBeNull()
    expect(peer?.screenTransceiver).toBeNull()
  })

  it('recovers a queued renegotiation after setRemoteDescription fails (B2/INV-5)', async () => {
    const { result, signaling } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: [] })
      await new Promise(r => setTimeout(r, 20))
    })

    // Queue a second renegotiation while the initial offer is still awaiting an answer.
    await act(async () => {
      result.current.handleMessage({ type: 'request_renegotiation', room_id: 'room-1', needed_slots: 2 })
      await new Promise(r => setTimeout(r, 10))
    })

    const offersBefore = signaling.sendOffer.mock.calls.length

    // The next answer fails to apply.
    MockRTCPeerConnection.failNextSetRemoteDescription = true
    await act(async () => {
      result.current.handleMessage({ type: 'answer', from: 'server', to: 'p1', room_id: 'room-1', sdp: 'bad' })
      await new Promise(r => setTimeout(r, 20))
    })

    // The failure path must release the lock AND drain the queued renegotiation → a new offer is sent.
    expect(signaling.sendOffer.mock.calls.length).toBeGreaterThan(offersBefore)
  })

  it('an error from the SFU releases the renegotiation lock and drains a queued offer', async () => {
    const { result, signaling } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: [] })
      await new Promise(r => setTimeout(r, 20))
    })
    await act(async () => {
      result.current.handleMessage({ type: 'request_renegotiation', room_id: 'room-1', needed_slots: 1 })
      await new Promise(r => setTimeout(r, 10))
    })

    const offersBefore = signaling.sendOffer.mock.calls.length
    await act(async () => {
      result.current.handleMessage({ type: 'error', code: 400, message: 'offer not accepted' })
      await new Promise(r => setTimeout(r, 20))
    })

    expect(signaling.sendOffer.mock.calls.length).toBeGreaterThan(offersBefore)
  })

  it('releases the renegotiation lock when createOffer throws', async () => {
    const { result, signaling } = renderWebRTC()
    await join(result)
    await send(result, { type: 'answer', from: 'server', to: 'p1', room_id: 'room-1', sdp: 'ok' })

    const pc = MockRTCPeerConnection.instances.at(-1)!
    vi.spyOn(pc, 'createOffer').mockRejectedValueOnce(new DOMException('mock createOffer failure', 'InvalidStateError'))
    await send(result, { type: 'request_renegotiation', room_id: 'room-1', needed_slots: 1 })

    const offersBefore = signaling.sendOffer.mock.calls.length
    await send(result, { type: 'request_renegotiation', room_id: 'room-1', needed_slots: 2 })
    expect(signaling.sendOffer.mock.calls.length).toBeGreaterThan(offersBefore)
  })

  it('releases the renegotiation lock when the initial createOffer throws', async () => {
    const { result, signaling } = renderWebRTC()
    const spy = vi.spyOn(MockRTCPeerConnection.prototype, 'createOffer')
      .mockRejectedValueOnce(new DOMException('mock createOffer failure', 'InvalidStateError'))
    await join(result)
    spy.mockRestore()

    const offersBefore = signaling.sendOffer.mock.calls.length
    await send(result, { type: 'request_renegotiation', room_id: 'room-1', needed_slots: 1 })
    expect(signaling.sendOffer.mock.calls.length).toBeGreaterThan(offersBefore)
  })

  it('a lost media session rebuilds the connection through a signaling reconnect', async () => {
    const { result, signaling } = renderWebRTC()
    await join(result)

    await send(result, { type: 'error', code: 503, message: 'recording: busy, try again' })
    expect(signaling.reconnect).not.toHaveBeenCalled()

    await send(result, { type: 'error', code: 503, message: MEDIA_SESSION_ENDED })
    expect(signaling.reconnect).toHaveBeenCalledTimes(1)
  })

  it('request_renegotiation adds transceiver slots and renegotiates', async () => {
    const { result, signaling } = renderWebRTC()

    await act(async () => {
      result.current.handleMessage({
        type: 'ready',
        room_id: 'room-1',
        initiator: true,
        peers: [],
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    // Answer initial offer
    await act(async () => {
      result.current.handleMessage({
        type: 'answer', from: 'server', to: 'p1', room_id: 'room-1', sdp: 'mock-answer',
      })
      await new Promise(resolve => setTimeout(resolve, 10))
    })

    const offerCountBefore = signaling.sendOffer.mock.calls.length

    await act(async () => {
      result.current.handleMessage({
        type: 'request_renegotiation',
        room_id: 'room-1',
        needed_slots: 3,
      })
      await new Promise(resolve => setTimeout(resolve, 20))
    })

    // Should have sent another offer for renegotiation
    expect(signaling.sendOffer.mock.calls.length).toBeGreaterThan(offerCountBefore)
  })

  it('reconcile is idempotent — repeated identical room_status keeps peers stable (INV-1)', async () => {
    const { result } = renderWebRTC()
    await act(async () => {
      result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: ['peer-a', 'peer-b'] })
      await new Promise(r => setTimeout(r, 20))
    })

    const status = {
      type: 'room_status' as const, room_id: 'room-1',
      participants: [
        { id: 'p1', audio_muted: false, video_muted: false, screen_sharing: false },
        { id: 'peer-a', audio_muted: false, video_muted: false, screen_sharing: false },
        { id: 'peer-b', audio_muted: false, video_muted: false, screen_sharing: false },
      ],
    }

    await act(async () => { result.current.handleMessage(status); await new Promise(r => setTimeout(r, 10)) })
    const aRef = result.current.remotePeers.get('peer-a')
    await act(async () => { result.current.handleMessage(status); await new Promise(r => setTimeout(r, 10)) })

    expect(result.current.remotePeers.size).toBe(2)
    expect(result.current.remotePeers.get('peer-a')).toBe(aRef)
  })

  it('toggling one peer does not mutate another peer (INV-4)', async () => {
    const { result } = renderWebRTC()
    await act(async () => {
      result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: ['peer-a', 'peer-b'] })
      await new Promise(r => setTimeout(r, 20))
    })

    await act(async () => {
      result.current.handleMessage({
        type: 'room_status', room_id: 'room-1',
        participants: [
          { id: 'p1', audio_muted: false, video_muted: false, screen_sharing: false },
          { id: 'peer-a', audio_muted: false, video_muted: true, screen_sharing: false },
          { id: 'peer-b', audio_muted: false, video_muted: false, screen_sharing: false },
        ],
      })
      await new Promise(r => setTimeout(r, 10))
    })

    expect(result.current.remotePeers.get('peer-a')?.videoMuted).toBe(true)
    expect(result.current.remotePeers.get('peer-b')?.videoMuted).toBe(false)
    expect(result.current.remotePeers.get('peer-b')?.audioMuted).toBe(false)
  })

  it('routes an ontrack track to the peer owning that mid, even if it arrived before binding (INV-2)', async () => {
    const { result } = renderWebRTC()
    await join(result)
    const pc = MockRTCPeerConnection.instances.at(-1)!

    const lateTrack = { kind: 'video', id: 'late-video-track' } as unknown as MediaStreamTrack
    await act(async () => {
      pc.ontrack?.({ track: lateTrack, transceiver: { mid: '3' } } as unknown as RTCTrackEvent)
      await new Promise(r => setTimeout(r, 5))
    })

    await send(result, status('peer-a'))
    await send(result, routed('peer-a', '2', '3'))

    const stream = result.current.remotePeers.get('peer-a')!.stream
    expect(stream.getTracks().some(t => t.id === 'late-video-track')).toBe(true)
  })

  it('requests a keyframe for each newly added peer', async () => {
    const { result, signaling } = renderWebRTC()
    await join(result)
    await send(result, status('peer-a'))
    await send(result, routed('peer-a', '2', '3'))
    const kf = signaling._sent.filter(m => m.type === 'request_keyframe' && (m as { target: string }).target === 'peer-a')
    expect(kf.length).toBeGreaterThan(0)
  })

  it('adds all peers beyond the pre-allocated slots', async () => {
    const { result } = renderWebRTC()
    await join(result)
    await send(result, status(...Array.from({ length: 8 }, (_, i) => `peer-${i}`)))
    expect(result.current.remotePeers.size).toBe(8)
  })

  it('source_routed then room_status binds exactly the announced mids', async () => {
    const { result } = renderWebRTC()
    await join(result)
    await send(result, routed('peer-a', '6', '7'))
    expect(result.current.remotePeers.size).toBe(0)
    await send(result, status('peer-a'))
    const peer = result.current.remotePeers.get('peer-a')!
    expect(peer.audioMid).toBe('6')
    expect(peer.videoMid).toBe('7')
    expect(streamIds(result, 'peer-a')).toEqual(receiverIds(['6', '7']))
  })

  it('room_status then source_routed binds exactly the announced mids', async () => {
    const { result } = renderWebRTC()
    await join(result)
    await send(result, status('peer-a'))
    expect(result.current.remotePeers.get('peer-a')!.audioMid).toBeNull()
    expect(streamIds(result, 'peer-a')).toEqual([])
    await send(result, routed('peer-a', '6', '7'))
    const peer = result.current.remotePeers.get('peer-a')!
    expect(peer.audioMid).toBe('6')
    expect(peer.videoMid).toBe('7')
    expect(streamIds(result, 'peer-a')).toEqual(receiverIds(['6', '7']))
  })

  it('rebinds a new peer to mids freed by departed peers (issue 32 case 1)', async () => {
    const { result } = renderWebRTC()
    await join(result)
    await send(result, status('peer-b', 'peer-c'))
    await send(result, routed('peer-b', '2', '3'))
    await send(result, routed('peer-c', '4', '5'))
    expect(streamIds(result, 'peer-b')).toEqual(receiverIds(['2', '3']))
    expect(streamIds(result, 'peer-c')).toEqual(receiverIds(['4', '5']))

    await send(result, status('peer-c'))
    await send(result, status())
    expect(result.current.remotePeers.size).toBe(0)

    await send(result, status('peer-d'))
    await send(result, routed('peer-d', '2', '3'))
    const d = result.current.remotePeers.get('peer-d')!
    expect(d.audioMid).toBe('2')
    expect(d.videoMid).toBe('3')
    expect(streamIds(result, 'peer-d')).toEqual(receiverIds(['2', '3']))
  })

  it('re-announcing a mid for another source strips it from the previous holder', async () => {
    const { result } = renderWebRTC()
    await join(result)
    await send(result, status('peer-b', 'peer-d'))
    await send(result, routed('peer-b', '2', '3'))
    await send(result, routed('peer-d', '2', '3'))
    const b = result.current.remotePeers.get('peer-b')!
    expect(b.audioMid).toBeNull()
    expect(b.videoMid).toBeNull()
    expect(streamIds(result, 'peer-b')).toEqual([])
    expect(streamIds(result, 'peer-d')).toEqual(receiverIds(['2', '3']))
  })

  it('releases the lock via watchdog if the initial answer never arrives (G1)', async () => {
    // Spy on globalThis.setTimeout to capture the watchdog callback that
    // createOfferToServer arms with delay RENEGOTIATION_TIMEOUT_MS (10 000 ms).
    const timerCallbacks: Array<() => void> = []
    const originalSetTimeout = globalThis.setTimeout
    const setTimeoutSpy = vi.spyOn(globalThis, 'setTimeout').mockImplementation(
      (fn: TimerHandler, delay?: number, ...args: unknown[]) => {
        if (delay === 10_000 && typeof fn === 'function') {
          timerCallbacks.push(fn as () => void)
        }
        return originalSetTimeout(fn as () => void, delay, ...args)
      },
    )

    try {
      const { result, signaling } = renderWebRTC()

      // Send ready → createOfferToServer runs, arms the watchdog, sends initial offer.
      await act(async () => {
        result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: [] })
        await new Promise(r => originalSetTimeout(r, 50)) // flush async chain
      })

      // Initial offer must have been sent and lock must be held.
      expect(signaling.sendOffer.mock.calls.length).toBeGreaterThanOrEqual(1)
      // The watchdog must have been registered.
      expect(timerCallbacks.length).toBeGreaterThanOrEqual(1)

      // Queue a renegotiation while the (never-answered) initial offer holds the lock.
      await act(async () => {
        result.current.handleMessage({ type: 'request_renegotiation', room_id: 'room-1', needed_slots: 1 })
        await new Promise(r => originalSetTimeout(r, 10))
      })

      const offersBefore = signaling.sendOffer.mock.calls.length

      // Fire the initial-offer watchdog — no answer ever arrived.
      // This must release the lock and drain the pending renegotiation.
      await act(async () => {
        timerCallbacks[0]()
        await new Promise(r => originalSetTimeout(r, 30))
      })

      expect(signaling.sendOffer.mock.calls.length).toBeGreaterThan(offersBefore)
    } finally {
      setTimeoutSpy.mockRestore()
    }
  })

  it('buffers ICE candidates that arrive before the answer, then flushes them (A4)', async () => {
    const { result } = renderWebRTC()
    await act(async () => {
      result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: [] })
      await new Promise(r => setTimeout(r, 20))
    })

    const pc = MockRTCPeerConnection.instances.at(-1)!
    const addSpy = vi.spyOn(pc, 'addIceCandidate')

    // Candidate arrives before any answer → remoteDescription is null → must be buffered.
    await act(async () => {
      result.current.handleMessage({
        type: 'ice_candidate', from: 'server', to: 'p1', room_id: 'room-1',
        candidate: 'candidate:1 1 udp 2122260223 192.168.1.2 54321 typ host',
        sdp_mid: '0', sdp_mline_index: 0,
      })
      await new Promise(r => setTimeout(r, 10))
    })
    expect(addSpy).not.toHaveBeenCalled()

    // Answer applied → remoteDescription set → buffered candidate is flushed.
    await act(async () => {
      result.current.handleMessage({ type: 'answer', from: 'server', to: 'p1', room_id: 'room-1', sdp: 'mock-answer' })
      await new Promise(r => setTimeout(r, 10))
    })
    expect(addSpy).toHaveBeenCalledTimes(1)
  })

  it('attempts an ICE restart when the connection fails (G5)', async () => {
    const { result, signaling } = renderWebRTC()
    await act(async () => {
      result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: [] })
      await new Promise(r => setTimeout(r, 20))
    })
    // Complete the initial offer so the renegotiation lock is released.
    await act(async () => {
      result.current.handleMessage({ type: 'answer', from: 'server', to: 'p1', room_id: 'room-1', sdp: 'a0' })
      await new Promise(r => setTimeout(r, 10))
    })

    const pc = MockRTCPeerConnection.instances.at(-1)!
    const restartSpy = vi.spyOn(pc, 'restartIce')
    const offersBefore = signaling.sendOffer.mock.calls.length

    await act(async () => {
      pc.connectionState = 'failed'
      pc.onconnectionstatechange?.(new Event('connectionstatechange') as unknown as never)
      await new Promise(r => setTimeout(r, 20))
    })

    expect(restartSpy).toHaveBeenCalledTimes(1)
    expect(signaling.sendOffer.mock.calls.length).toBeGreaterThan(offersBefore) // renegotiation offer with fresh ICE
  })
})

async function connectedPeerConnection(result: { current: ReturnType<typeof useWebRTC> }) {
  await act(async () => {
    result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: [] })
    await new Promise(r => setTimeout(r, 20))
  })
  await act(async () => {
    result.current.handleMessage({ type: 'answer', from: 'server', to: 'p1', room_id: 'room-1', sdp: 'a0' })
    await new Promise(r => setTimeout(r, 10))
  })
  return MockRTCPeerConnection.instances.at(-1)!
}

async function setPcState(pc: MockRTCPeerConnection, state: RTCPeerConnectionState) {
  await act(async () => {
    pc.connectionState = state
    pc.onconnectionstatechange?.(new Event('connectionstatechange') as unknown as never)
    await new Promise(r => setTimeout(r, 20))
  })
}

describe('useWebRTC recovery', () => {
  it('rebuilds through a signaling reconnect when the ICE restart fails', async () => {
    const { result, signaling } = renderWebRTC()
    const pc = await connectedPeerConnection(result)

    await setPcState(pc, 'failed')
    expect(signaling.reconnect).not.toHaveBeenCalled()
    await setPcState(pc, 'failed')

    expect(signaling.reconnect).toHaveBeenCalledTimes(1)
  })

  it('rebuilds when the ICE restart does not reconnect in time', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    try {
      const { result, signaling } = renderWebRTC()
      const pc = await connectedPeerConnection(result)

      await setPcState(pc, 'failed')
      await setPcState(pc, 'checking')
      await act(async () => { vi.advanceTimersByTime(8_000) })

      expect(signaling.reconnect).toHaveBeenCalledTimes(1)
    } finally {
      vi.useRealTimers()
    }
  })

  it('does not rebuild when the ICE restart succeeds', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    try {
      const { result, signaling } = renderWebRTC()
      const pc = await connectedPeerConnection(result)

      await setPcState(pc, 'failed')
      await setPcState(pc, 'connected')
      await act(async () => { vi.advanceTimersByTime(8_000) })

      expect(signaling.reconnect).not.toHaveBeenCalled()
    } finally {
      vi.useRealTimers()
    }
  })
})

describe('useWebRTC screen share across a rebuild (#43)', () => {
  const answer = async (result: { current: ReturnType<typeof useWebRTC> }) => {
    await act(async () => {
      result.current.handleMessage({ type: 'answer', from: 'server', to: 'p1', room_id: 'room-1', sdp: 'a' })
      await new Promise(r => setTimeout(r, 20))
    })
  }
  const ready = async (result: { current: ReturnType<typeof useWebRTC> }) => {
    await act(async () => {
      result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: [] })
      await new Promise(r => setTimeout(r, 20))
    })
  }

  it('restarts a live screen share on the new connection', async () => {
    const { result, signaling } = renderWebRTC()
    await ready(result)
    await answer(result)
    const screen = createMockStream(['video']) as unknown as MediaStream
    await act(async () => { await result.current.startScreenShare(screen) })
    await answer(result)
    const startsBefore = signaling._sent.filter(m => m.type === 'screen_share_started').length

    await ready(result)
    expect(result.current.localScreenStream).toBeNull()
    await answer(result)
    await answer(result)

    expect(signaling._sent.filter(m => m.type === 'screen_share_started').length).toBe(startsBefore + 1)
    expect(result.current.localScreenStream).toBe(screen)
    const pc = MockRTCPeerConnection.instances.at(-1)!
    expect(pc.getTransceivers().some(t => t.sender.track === screen.getVideoTracks()[0])).toBe(true)
  })

  it('does not restart a screen share whose track ended', async () => {
    const { result, signaling } = renderWebRTC()
    await ready(result)
    await answer(result)
    const screen = createMockStream(['video']) as unknown as MediaStream
    await act(async () => { await result.current.startScreenShare(screen) })
    await answer(result)
    screen.getVideoTracks()[0].stop()
    const startsBefore = signaling._sent.filter(m => m.type === 'screen_share_started').length

    await ready(result)
    await answer(result)

    expect(signaling._sent.filter(m => m.type === 'screen_share_started').length).toBe(startsBefore)
    expect(result.current.localScreenStream).toBeNull()
  })
})

describe('useWebRTC E2EE worker replacement (#44)', () => {
  it('re-binds sender and receiver transforms to a replaced worker', async () => {
    class FakeTransform {
      constructor(public worker: Worker, public options: Record<string, string>) {}
    }
    vi.stubGlobal('RTCRtpScriptTransform', FakeTransform)
    try {
      const sig = createMockSignaling()
      const localStream = createMockStream(['audio', 'video']) as unknown as MediaStream
      const first = {} as Worker
      const second = {} as Worker
      const { result, rerender } = renderHook(({ worker }) =>
        useWebRTC({
          participantId: 'p1',
          roomId: 'room-1',
          localStream,
          signaling: sig,
          videoSettings: { width: 640, height: 480, frameRate: 24 },
          e2eeWorker: worker,
          e2eeEnabled: true,
        }), { initialProps: { worker: first } })

      await act(async () => {
        result.current.handleMessage({ type: 'ready', room_id: 'room-1', initiator: true, peers: [] })
        await new Promise(r => setTimeout(r, 20))
      })
      const pc = MockRTCPeerConnection.instances.at(-1)!
      const [a, v] = pc.getTransceivers().slice(2, 4).map(t => t.mid!)
      await act(async () => {
        result.current.handleMessage({ type: 'source_routed', from: 'peer-b', room_id: 'room-1', audio_mid: a, video_mid: v })
        result.current.handleMessage({ type: 'room_status', room_id: 'room-1', participants: [part('p1'), part('peer-b')] })
        await new Promise(r => setTimeout(r, 20))
      })

      rerender({ worker: second })

      const workerOf = (t: RTCRtpSender | RTCRtpReceiver) => (t.transform as unknown as FakeTransform | undefined)?.worker
      const local = pc.getTransceivers().slice(0, 2)
      expect(local.every(t => workerOf(t.sender) === second)).toBe(true)
      const remote = pc.getTransceivers().filter(t => t.mid === a || t.mid === v)
      expect(remote).toHaveLength(2)
      expect(remote.every(t => workerOf(t.receiver) === second)).toBe(true)
      expect((remote[0].receiver.transform as unknown as FakeTransform).options.senderId).toBe('peer-b')
    } finally {
      vi.unstubAllGlobals()
    }
  })
})

describe('clampToBwe', () => {
  it('returns base when no BWE cap', () => {
    expect(clampToBwe(800_000, null)).toBe(800_000)
  })
  it('clamps to the BWE cap when it is lower', () => {
    expect(clampToBwe(800_000, 200_000)).toBe(200_000)
  })
  it('keeps base when it is already below the BWE cap', () => {
    expect(clampToBwe(100_000, 200_000)).toBe(100_000)
  })
})
