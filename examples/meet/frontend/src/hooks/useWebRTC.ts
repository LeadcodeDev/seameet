import { useRef, useState, useEffect, useCallback } from 'react'
import type { SignalingMessage } from '@/types'
import type { UseSignalingReturn } from '@/hooks/useSignaling'
import type { VideoSettings } from '@/hooks/useMediaDevices'
import { parseIceServers } from '@/lib/iceServers'

// Pre-allocate transceiver slots to avoid renegotiation when peers join.
// str0m's accept_offer in RTP mode does not support renegotiation reliably,
// so the initial SDP offer includes enough audio+video pairs for future peers.
const MAX_PEER_SLOTS = 7

const ICE_SERVERS = parseIceServers(import.meta.env.VITE_ICE_SERVERS)

// How long to wait for an SDP answer before forcibly releasing the renegotiation
// lock. Used for both the initial offer and subsequent renegotiations.
const RENEGOTIATION_TIMEOUT_MS = 10_000

// How long an ICE restart may take before the PeerConnection is rebuilt
// through a signaling reconnect (server cleanup, re-join, fresh offer).
const ICE_RESTART_TIMEOUT_MS = 8_000

function getBitrate(height: number, fps: number): number {
  const base: Record<number, number> = { 360: 500_000, 480: 800_000, 720: 1_500_000, 1080: 3_000_000 }
  const bitrate = base[height] ?? 800_000
  return fps > 30 ? Math.round(bitrate * 1.6) : bitrate
}

export const MEDIA_SESSION_ENDED = 'media session ended, send a new offer'

export function isMediaSessionEnded(msg: { code: number; message: string }): boolean {
  return msg.code === 503 && msg.message === MEDIA_SESSION_ENDED
}

export function clampToBwe(base: number, bweCap: number | null): number {
  return bweCap == null ? base : Math.min(base, bweCap)
}

interface TransceiverSlot {
  audioTransceiver: RTCRtpTransceiver
  videoTransceiver: RTCRtpTransceiver
}

export interface RemotePeer {
  id: string
  displayName: string
  stream: MediaStream
  audioMid: string | null
  videoMid: string | null
  audioMuted: boolean
  videoMuted: boolean
  screenTransceiver: RTCRtpTransceiver | null
  screenStream: MediaStream | null
  videoConfig?: { width: number; height: number; fps: number }
  e2ee: boolean
  role: 'host' | 'member'
}

export interface UseWebRTCOptions {
  participantId: string
  roomId: string
  localStream: MediaStream | null
  signaling: UseSignalingReturn
  videoSettings: VideoSettings
  e2eeWorker?: Worker | null
  e2eeEnabled?: boolean
}

export interface UseWebRTCReturn {
  remotePeers: Map<string, RemotePeer>
  localRole: 'host' | 'member'
  localDisplayName: string | null
  connectionState: RTCPeerConnectionState
  handleMessage: (msg: SignalingMessage) => void
  startScreenShare: (screenStream: MediaStream) => Promise<void>
  stopScreenShare: () => Promise<void>
  localScreenStream: MediaStream | null
  replaceLocalTracks: (stream: MediaStream) => Promise<void>
}

export function useWebRTC({
  participantId,
  roomId,
  localStream,
  signaling,
  videoSettings,
  e2eeWorker,
  e2eeEnabled,
}: UseWebRTCOptions): UseWebRTCReturn {
  const pcRef = useRef<RTCPeerConnection | null>(null)
  const remotePeersRef = useRef<Map<string, RemotePeer>>(new Map())
  const [remotePeers, setRemotePeers] = useState<Map<string, RemotePeer>>(new Map())
  const [localRole, setLocalRole] = useState<'host' | 'member'>('member')
  const [localDisplayName, setLocalDisplayName] = useState<string | null>(null)
  const [connectionState, setConnectionState] = useState<RTCPeerConnectionState>('new')

  const renegotiatingRef = useRef(false)
  const renegotiationPendingRef = useRef(false)
  const renegotiationTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const renegotiateRef = useRef<() => Promise<void>>(async () => {})
  const disconnectTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const iceRestartingRef = useRef(false)
  const iceRestartTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const attemptIceRestartRef = useRef<() => void>(() => {})
  const screenTransceiverRef = useRef<RTCRtpTransceiver | null>(null)
  const localAudioTransceiverRef = useRef<RTCRtpTransceiver | null>(null)
  const localVideoTransceiverRef = useRef<RTCRtpTransceiver | null>(null)
  const [localScreenStream, setLocalScreenStream] = useState<MediaStream | null>(null)
  const localScreenStreamRef = useRef<MediaStream | null>(null)
  // A screen share that was live when the PeerConnection was rebuilt; it is
  // started again once the new connection's initial answer is applied.
  const screenShareToResumeRef = useRef<MediaStream | null>(null)
  const startScreenShareRef = useRef<(stream: MediaStream) => Promise<void>>(async () => {})

  const routedMidsRef = useRef<Map<string, { audioMid: string; videoMid: string }>>(new Map())

  // Last participants list from room_status — used to re-reconcile after pool growth.
  const lastParticipantsRef = useRef<Array<{
    id: string; display_name?: string; audio_muted: boolean; video_muted: boolean; screen_sharing: boolean; e2ee?: boolean; role?: 'host' | 'member'
  }>>([])

  // Tracks that arrived via ontrack before their peer/mid was reconciled.
  const pendingTracksByMid = useRef<Map<string, MediaStreamTrack>>(new Map())

  // ICE candidates that arrived before setRemoteDescription was called.
  const pendingIceRef = useRef<RTCIceCandidateInit[]>([])

  // Message queue to serialize async message processing (like browser-demo's await)
  const messageQueueRef = useRef<SignalingMessage[]>([])
  const processingRef = useRef(false)

  // Keep refs for values needed in callbacks to avoid stale closures
  const participantIdRef = useRef(participantId)
  const roomIdRef = useRef(roomId)
  const localStreamRef = useRef(localStream)
  const signalingRef = useRef(signaling)

  const videoSettingsRef = useRef(videoSettings)
  const e2eeWorkerRef = useRef(e2eeWorker)
  const e2eeEnabledRef = useRef(e2eeEnabled)
  const latestBweCapRef = useRef<number | null>(null)

  participantIdRef.current = participantId
  roomIdRef.current = roomId
  localStreamRef.current = localStream
  signalingRef.current = signaling
  videoSettingsRef.current = videoSettings
  e2eeWorkerRef.current = e2eeWorker ?? null
  e2eeEnabledRef.current = e2eeEnabled ?? false

  const updateRemotePeersState = useCallback(() => {
    setRemotePeers(new Map(remotePeersRef.current))
  }, [])

  const removeRemotePeer = useCallback((peerId: string) => {
    const info = remotePeersRef.current.get(peerId)
    if (!info) return

    for (const track of info.stream.getTracks()) {
      info.stream.removeTrack(track)
    }

    if (info.audioMid) pendingTracksByMid.current.delete(info.audioMid)
    if (info.videoMid) pendingTracksByMid.current.delete(info.videoMid)

    remotePeersRef.current.delete(peerId)
    updateRemotePeersState()
    console.log(`[WebRTC] removeRemotePeer: ${peerId.slice(0, 8)}`)
  }, [updateRemotePeersState])

  const bindPeerToMids = useCallback((peerId: string, audioMid: string, videoMid: string) => {
    const pc = pcRef.current
    const peer = remotePeersRef.current.get(peerId)
    if (!pc || !peer) return
    const transceivers = pc.getTransceivers()
    const audioT = transceivers.find(t => t.mid === audioMid)
    const videoT = transceivers.find(t => t.mid === videoMid)
    if (!audioT || !videoT) {
      console.warn(`[WebRTC] bind: no transceiver for mids audio=${audioMid} video=${videoMid}`)
      return
    }

    const stream = peer.stream
    const setTrack = (track: MediaStreamTrack | null | undefined, kind: string) => {
      for (const old of stream.getTracks()) {
        if (old.kind === kind && old.id !== track?.id) stream.removeTrack(old)
      }
      if (track && !stream.getTracks().some(t => t.id === track.id)) stream.addTrack(track)
    }
    setTrack(audioT.receiver.track, 'audio')
    setTrack(videoT.receiver.track, 'video')

    for (const mid of [audioMid, videoMid]) {
      const pending = pendingTracksByMid.current.get(mid)
      if (pending) {
        setTrack(pending, pending.kind)
        pendingTracksByMid.current.delete(mid)
      }
    }

    peer.audioMid = audioMid
    peer.videoMid = videoMid

    if (e2eeEnabledRef.current && e2eeWorkerRef.current) {
      const worker = e2eeWorkerRef.current
      audioT.receiver.transform = new RTCRtpScriptTransform(worker, {
        operation: 'decrypt', senderId: peerId,
      })
      videoT.receiver.transform = new RTCRtpScriptTransform(worker, {
        operation: 'decrypt', senderId: peerId,
      })
      console.log(`[WebRTC] E2EE decrypt transforms applied for peer ${peerId.slice(0, 8)}`)
    }

    updateRemotePeersState()
    signalingRef.current.send({
      type: 'request_keyframe',
      from: participantIdRef.current,
      target: peerId,
      room_id: roomIdRef.current,
    })
    console.log(`[WebRTC] bound ${peerId.slice(0, 8)}: audio=${audioMid} video=${videoMid}, tracks: ${stream.getTracks().length}`)
  }, [updateRemotePeersState])

  const addRemotePeer = useCallback((peerId: string, displayName?: string) => {
    if (remotePeersRef.current.has(peerId)) {
      removeRemotePeer(peerId)
    }

    const peer: RemotePeer = {
      id: peerId,
      displayName: displayName ?? peerId.slice(0, 8),
      stream: new MediaStream(),
      audioMid: null,
      videoMid: null,
      audioMuted: false,
      videoMuted: false,
      screenTransceiver: null,
      screenStream: null,
      e2ee: false,
      role: 'member',
    }
    remotePeersRef.current.set(peerId, peer)

    const routed = routedMidsRef.current.get(peerId)
    if (routed) {
      bindPeerToMids(peerId, routed.audioMid, routed.videoMid)
    } else {
      updateRemotePeersState()
    }
    console.log(`[WebRTC] addRemotePeer: ${peerId.slice(0, 8)}, routed: ${!!routed}`)
  }, [removeRemotePeer, bindPeerToMids, updateRemotePeersState])

  const reconcile = useCallback((participants: Array<{
    id: string; display_name?: string; audio_muted: boolean; video_muted: boolean; screen_sharing: boolean; e2ee?: boolean; role?: 'host' | 'member'
  }>) => {
    lastParticipantsRef.current = participants
    const myId = participantIdRef.current
    const self = participants.find(p => p.id === myId)
    setLocalRole(self?.role ?? 'member')
    setLocalDisplayName(self?.display_name ?? null)
    const remote = participants.filter(p => p.id !== myId)
    const desired = new Set(remote.map(p => p.id))

    // Remove peers no longer present.
    for (const peerId of [...remotePeersRef.current.keys()]) {
      if (!desired.has(peerId)) {
        removeRemotePeer(peerId)
        routedMidsRef.current.delete(peerId)
      }
    }
    // Add peers not yet tracked.
    for (const p of remote) {
      if (!remotePeersRef.current.has(p.id)) addRemotePeer(p.id, p.display_name)
    }
    // Update flags on tracked peers.
    for (const p of remote) {
      const info = remotePeersRef.current.get(p.id)
      if (info) {
        info.audioMuted = p.audio_muted
        info.videoMuted = p.video_muted
        info.e2ee = p.e2ee ?? false
        info.role = p.role ?? 'member'
      }
    }
    // Defensive track-disable for E2EE peers when local client has no E2EE.
    if (!e2eeEnabledRef.current) {
      for (const p of remote) {
        if (!(p.e2ee ?? false)) continue
        const info = remotePeersRef.current.get(p.id)
        if (!info) continue
        for (const track of info.stream.getTracks()) track.enabled = false
      }
    }
    updateRemotePeersState()
  }, [addRemotePeer, removeRemotePeer, updateRemotePeersState])

  const finishRenegotiation = useCallback((): void => {
    if (renegotiationTimerRef.current) {
      clearTimeout(renegotiationTimerRef.current)
      renegotiationTimerRef.current = null
    }
    renegotiatingRef.current = false
    if (renegotiationPendingRef.current) {
      renegotiationPendingRef.current = false
      queueMicrotask(() => { void renegotiateRef.current() })
    }
  }, [])

  const renegotiate = useCallback(async () => {
    const pc = pcRef.current
    if (!pc) return

    if (renegotiatingRef.current) {
      renegotiationPendingRef.current = true
      console.log('[WebRTC] renegotiation queued (already in progress)')
      return
    }
    renegotiatingRef.current = true

    let offer: RTCSessionDescriptionInit
    try {
      offer = await pc.createOffer()
      await pc.setLocalDescription(offer)
    } catch (e) {
      console.warn('[WebRTC] renegotiation offer failed:', e)
      finishRenegotiation()
      return
    }

    renegotiationTimerRef.current = setTimeout(() => {
      if (renegotiatingRef.current) {
        console.warn('[WebRTC] renegotiation timeout — resetting')
        finishRenegotiation()
      }
    }, RENEGOTIATION_TIMEOUT_MS)

    signalingRef.current.sendOffer(
      participantIdRef.current,
      roomIdRef.current,
      offer.sdp!,
    )
    console.log('[WebRTC] renegotiation offer sent')
  }, [finishRenegotiation])

  renegotiateRef.current = renegotiate

  const clearIceRestart = useCallback(() => {
    iceRestartingRef.current = false
    if (iceRestartTimerRef.current) {
      clearTimeout(iceRestartTimerRef.current)
      iceRestartTimerRef.current = null
    }
  }, [])

  const rebuildConnection = useCallback(() => {
    clearIceRestart()
    console.warn('[WebRTC] rebuilding the connection through a signaling reconnect')
    signalingRef.current.reconnect()
  }, [clearIceRestart])

  const attemptIceRestart = useCallback(() => {
    const pc = pcRef.current
    if (!pc) return
    if (iceRestartingRef.current) {
      if (pc.connectionState === 'failed') rebuildConnection()
      return
    }
    iceRestartingRef.current = true
    console.warn('[WebRTC] attempting ICE restart')
    try { pc.restartIce() } catch (e) { console.warn('[WebRTC] restartIce failed:', e) }
    iceRestartTimerRef.current = setTimeout(() => {
      if (pcRef.current === pc && pc.connectionState !== 'connected') rebuildConnection()
    }, ICE_RESTART_TIMEOUT_MS)
    void renegotiate()
  }, [renegotiate, rebuildConnection])

  attemptIceRestartRef.current = attemptIceRestart

  const createOfferToServer = useCallback(async (existingPeers: string[], displayNames?: Record<string, string>) => {
    console.log(`[WebRTC] createOfferToServer, existingPeers: ${existingPeers.length}, localStream: ${!!localStreamRef.current}`)

    // Close previous PC and clear stale remote peers (signaling reconnect).
    if (pcRef.current) {
      pcRef.current.close()
      pcRef.current = null
    }
    remotePeersRef.current.clear()
    routedMidsRef.current.clear()
    clearIceRestart()
    const sharedScreen = localScreenStreamRef.current
    screenTransceiverRef.current = null
    localScreenStreamRef.current = null
    setLocalScreenStream(null)
    screenShareToResumeRef.current =
      sharedScreen?.getVideoTracks().some(t => t.readyState === 'live') ? sharedScreen : null
    updateRemotePeersState()

    const pc = new RTCPeerConnection({ iceServers: ICE_SERVERS })
    pcRef.current = pc

    pc.onicecandidate = (evt) => {
      if (!evt.candidate) return
      signalingRef.current.sendIceCandidate(
        participantIdRef.current,
        participantIdRef.current,
        roomIdRef.current,
        evt.candidate,
      )
    }

    pc.ontrack = (evt) => {
      const mid = evt.transceiver.mid
      console.log(`[WebRTC] ontrack: ${evt.track.kind} (mid=${mid})`)
      for (const [peerId, info] of remotePeersRef.current) {
        // Screen share transceiver — match by mid
        if (info.screenTransceiver && mid === info.screenTransceiver.mid) {
          if (!info.screenStream) {
            info.screenStream = new MediaStream()
          }
          info.screenStream.addTrack(evt.track)
          updateRemotePeersState()
          console.log(`[WebRTC] routed screen track to peer ${peerId.slice(0, 8)}`)
          return
        }
        // Audio/video — match by stored mid values
        if (mid === info.audioMid || mid === info.videoMid) {
          const ms = info.stream
          for (const old of ms.getTracks()) {
            if (old.kind === evt.track.kind && old.id !== evt.track.id) {
              ms.removeTrack(old)
            }
          }
          ms.addTrack(evt.track)
          updateRemotePeersState()
          console.log(`[WebRTC] routed ${evt.track.kind} track to peer ${peerId.slice(0, 8)}`)
          return
        }
      }
      // No peer owns this mid yet — buffer it; addRemotePeer drains on (re)add.
      if (mid) {
        pendingTracksByMid.current.set(mid, evt.track)
        console.log(`[WebRTC] buffered track for unassigned mid=${mid}`)
      }
    }

    pc.onconnectionstatechange = () => {
      const state = pc.connectionState
      console.log(`[WebRTC] connectionState: ${state}`)
      setConnectionState(state)

      if (disconnectTimerRef.current) {
        clearTimeout(disconnectTimerRef.current)
        disconnectTimerRef.current = null
      }

      if (state === 'connected') {
        clearIceRestart()
      } else if (state === 'failed') {
        attemptIceRestartRef.current()
      } else if (state === 'disconnected') {
        disconnectTimerRef.current = setTimeout(() => {
          if (pc.connectionState === 'disconnected') {
            attemptIceRestartRef.current()
          }
        }, 3000)
      }
    }

    // Add local tracks or dummy transceivers for send slots
    const stream = localStreamRef.current
    if (stream) {
      stream.getTracks().forEach((track) => {
        pc.addTrack(track, stream)
      })
      // Find local transceivers by track kind. A kind with no track (no
      // camera or no microphone) still gets a send transceiver, so a track
      // acquired later can be attached with replaceTrack.
      const transceivers = pc.getTransceivers()
      localAudioTransceiverRef.current = transceivers.find(t => t.sender.track?.kind === 'audio')
        ?? pc.addTransceiver('audio', { direction: 'sendrecv' })
      localVideoTransceiverRef.current = transceivers.find(t => t.sender.track?.kind === 'video')
        ?? pc.addTransceiver('video', { direction: 'sendrecv' })
      console.log(`[WebRTC] added ${stream.getTracks().length} local tracks`)
    } else {
      localAudioTransceiverRef.current = pc.addTransceiver('audio', { direction: 'sendrecv' })
      localVideoTransceiverRef.current = pc.addTransceiver('video', { direction: 'sendrecv' })
      console.log('[WebRTC] no local media — added dummy transceivers')
    }

    // Pre-allocate transceiver pool so we never renegotiate for new peers.
    const totalSlots = Math.max(MAX_PEER_SLOTS, existingPeers.length)
    const pool: TransceiverSlot[] = []
    for (let i = 0; i < totalSlots; i++) {
      pool.push({
        audioTransceiver: pc.addTransceiver('audio', { direction: 'sendrecv' }),
        videoTransceiver: pc.addTransceiver('video', { direction: 'sendrecv' }),
      })
    }
    console.log(`[WebRTC] pre-allocated ${totalSlots} transceiver pairs`)

    // The SFU only accepts VP8: it relabels forwarded RTP with each
    // receiver's payload type, so every participant must use the same codec.
    try {
      const videoCodecs = RTCRtpReceiver.getCapabilities?.('video')?.codecs ?? []
      if (videoCodecs.length > 0) {
        const vp8 = videoCodecs.filter(c => c.mimeType === 'video/VP8')
        const rest = videoCodecs.filter(c => c.mimeType !== 'video/VP8')
        const preferredCodecs = [...vp8, ...rest]
        if (localVideoTransceiverRef.current) {
          try { localVideoTransceiverRef.current.setCodecPreferences(preferredCodecs) } catch { /* browser may not support */ }
        }
        for (const slot of pool) {
          try { slot.videoTransceiver.setCodecPreferences(preferredCodecs) } catch { /* ignore */ }
        }
      }
    } catch { /* RTCRtpReceiver.getCapabilities not available */ }

    // Create offer FIRST so transceivers get mids assigned.
    renegotiatingRef.current = true
    let offer: RTCSessionDescriptionInit
    try {
      offer = await pc.createOffer()
      await pc.setLocalDescription(offer)
    } catch (e) {
      console.warn('[WebRTC] initial offer failed:', e)
      finishRenegotiation()
      return
    }

    // Now that mids are assigned, add existing peers.
    for (const peerId of existingPeers) {
      addRemotePeer(peerId, displayNames?.[peerId])
    }

    // Apply E2EE Encoded Transforms to local senders
    if (e2eeEnabledRef.current && e2eeWorkerRef.current) {
      const worker = e2eeWorkerRef.current
      const pid = participantIdRef.current
      if (localAudioTransceiverRef.current) {
        localAudioTransceiverRef.current.sender.transform = new RTCRtpScriptTransform(worker, {
          operation: 'encrypt', participantId: pid,
        })
      }
      if (localVideoTransceiverRef.current) {
        localVideoTransceiverRef.current.sender.transform = new RTCRtpScriptTransform(worker, {
          operation: 'encrypt', participantId: pid,
        })
      }
      console.log('[WebRTC] E2EE transforms applied to local senders')
    }

    // Arm the same watchdog as renegotiate() so a lost initial answer
    // releases the lock (and drains any pending renegotiation) via finishRenegotiation.
    renegotiationTimerRef.current = setTimeout(() => {
      if (renegotiatingRef.current) {
        console.warn('[WebRTC] initial offer timeout — resetting renegotiation lock')
        finishRenegotiation()
      }
    }, RENEGOTIATION_TIMEOUT_MS)

    signalingRef.current.sendOffer(
      participantIdRef.current,
      roomIdRef.current,
      offer.sdp!,
    )
    console.log('[WebRTC] initial offer sent')
  }, [addRemotePeer, finishRenegotiation, updateRemotePeersState, clearIceRestart])

  // Async message handler — mirrors browser-demo's async handleSignalingMessage
  const processMessage = useCallback(async (data: SignalingMessage) => {
    if (data.type === 'ready') {
      const peers = data.peers ?? []
      const displayNames = data.display_names
      console.log(`[WebRTC] ready — ${peers.length} existing peer(s)`)
      await createOfferToServer(peers, displayNames)
      return
    }

    if (data.type === 'answer') {
      const pc = pcRef.current
      if (!pc) return
      try {
        await pc.setRemoteDescription({ type: 'answer', sdp: data.sdp })
        console.log('[WebRTC] answer applied')
        const resume = screenShareToResumeRef.current
        if (resume) {
          screenShareToResumeRef.current = null
          queueMicrotask(() => { void startScreenShareRef.current(resume) })
        }
        const buffered = pendingIceRef.current
        pendingIceRef.current = []
        for (const init of buffered) {
          try { await pc.addIceCandidate(init) } catch (e) { console.warn('[WebRTC] buffered ICE candidate error:', e) }
        }
      } catch (e) {
        console.error('[WebRTC] setRemoteDescription failed:', e)
      } finally {
        finishRenegotiation()
      }
      return
    }

    if (data.type === 'error') {
      if (renegotiatingRef.current) finishRenegotiation()
      if (isMediaSessionEnded(data)) rebuildConnection()
      return
    }

    if (data.type === 'ice_candidate') {
      const pc = pcRef.current
      if (!pc) return
      const init: RTCIceCandidateInit = {
        candidate: data.candidate,
        sdpMid: data.sdp_mid ?? null,
        sdpMLineIndex: data.sdp_mline_index ?? null,
      }
      if (!pc.remoteDescription) {
        pendingIceRef.current.push(init)
        return
      }
      try {
        await pc.addIceCandidate(init)
      } catch (e) {
        console.warn('[WebRTC] ICE candidate error:', e)
      }
      return
    }

    if (data.type === 'room_status') {
      reconcile(data.participants)
      return
    }

    if (data.type === 'request_renegotiation') {
      const pc = pcRef.current
      if (!pc) return
      const slots = data.needed_slots
      for (let i = 0; i < slots; i++) {
        pc.addTransceiver('audio', { direction: 'sendrecv' })
        pc.addTransceiver('video', { direction: 'sendrecv' })
      }
      await renegotiate()
      reconcile(lastParticipantsRef.current)
      return
    }

    if (data.type === 'source_routed') {
      const { from, audio_mid: audioMid, video_mid: videoMid } = data
      routedMidsRef.current.set(from, { audioMid, videoMid })
      const announced = new Set([audioMid, videoMid])
      for (const [otherId, other] of routedMidsRef.current) {
        if (otherId !== from && (announced.has(other.audioMid) || announced.has(other.videoMid))) {
          routedMidsRef.current.delete(otherId)
        }
      }
      for (const [otherId, other] of remotePeersRef.current) {
        if (otherId === from) continue
        if (other.audioMid && announced.has(other.audioMid)) {
          other.audioMid = null
          for (const t of other.stream.getAudioTracks()) other.stream.removeTrack(t)
        }
        if (other.videoMid && announced.has(other.videoMid)) {
          other.videoMid = null
          for (const t of other.stream.getVideoTracks()) other.stream.removeTrack(t)
        }
      }
      updateRemotePeersState()
      if (remotePeersRef.current.has(from)) bindPeerToMids(from, audioMid, videoMid)
      return
    }

    if (data.type === 'screen_share_started') {
      // Binding is now driven by the authoritative `screen_share_routed`
      // message from the SFU (carries the exact mid). Nothing to do here.
      console.log(`[WebRTC] screen_share_started from ${data.from.slice(0, 8)} (awaiting screen_share_routed)`)
      return
    }

    if (data.type === 'screen_share_routed') {
      const peerId = data.from
      const pc = pcRef.current
      if (!pc) return
      const info = remotePeersRef.current.get(peerId)
      if (!info) return
      const t = pc.getTransceivers().find(tr => tr.mid === data.mid)
      if (!t) {
        console.warn(`[WebRTC] screen_share_routed: no transceiver for mid=${data.mid}`)
        return
      }
      const screenStream = new MediaStream()
      const videoTrack = t.receiver.track
      if (videoTrack) screenStream.addTrack(videoTrack)
      if (e2eeEnabledRef.current && e2eeWorkerRef.current) {
        t.receiver.transform = new RTCRtpScriptTransform(e2eeWorkerRef.current, {
          operation: 'decrypt', senderId: peerId,
        })
      }
      info.screenTransceiver = t
      info.screenStream = screenStream
      updateRemotePeersState()
      console.log(`[WebRTC] screen share bound to authoritative mid=${data.mid} for ${peerId.slice(0, 8)}`)
      return
    }

    if (data.type === 'bwe_update') {
      const pc = pcRef.current
      if (!pc) return
      const floor = 100_000 // 100 kbps minimum
      const cap = Math.max(data.max_bitrate_bps, floor)
      latestBweCapRef.current = cap
      for (const sender of pc.getSenders().filter(s => s.track?.kind === 'video')) {
        const params = sender.getParameters()
        if (params.encodings.length > 0) {
          params.encodings[0].maxBitrate = clampToBwe(getBitrate(videoSettingsRef.current.height, videoSettingsRef.current.frameRate), cap)
          sender.setParameters(params)
        }
      }
      return
    }

    if (data.type === 'video_config_changed') {
      const peer = remotePeersRef.current.get(data.from)
      if (peer) {
        peer.videoConfig = { width: data.width, height: data.height, fps: data.fps }
        updateRemotePeersState()
      }
      return
    }

    if (data.type === 'screen_share_stopped') {
      const peerId = data.from
      const info = remotePeersRef.current.get(peerId)
      if (!info) return
      console.log(`[WebRTC] screen_share_stopped from ${peerId.slice(0, 8)}`)
      // Don't set direction='inactive' — it's a pool transceiver that may be
      // reused for future screen shares.
      info.screenTransceiver = null
      info.screenStream = null
      updateRemotePeersState()
      return
    }
  }, [createOfferToServer, bindPeerToMids, reconcile, renegotiate, finishRenegotiation, rebuildConnection, updateRemotePeersState])

  // When the E2EE worker is replaced after a crash, every transform still
  // points at the dead worker: bind all senders and receivers to the new one.
  const boundWorkerRef = useRef<Worker | null>(null)
  useEffect(() => {
    const previous = boundWorkerRef.current
    boundWorkerRef.current = e2eeWorker ?? null
    const pc = pcRef.current
    if (!previous || !e2eeWorker || previous === e2eeWorker || !pc || !e2eeEnabledRef.current) return

    const encrypt = { operation: 'encrypt', participantId: participantIdRef.current }
    for (const t of [localAudioTransceiverRef.current, localVideoTransceiverRef.current, screenTransceiverRef.current]) {
      if (t) t.sender.transform = new RTCRtpScriptTransform(e2eeWorker, encrypt)
    }
    const transceivers = pc.getTransceivers()
    for (const [peerId, info] of remotePeersRef.current) {
      const decrypt = { operation: 'decrypt', senderId: peerId }
      for (const mid of [info.audioMid, info.videoMid]) {
        const t = mid ? transceivers.find(tr => tr.mid === mid) : undefined
        if (t) t.receiver.transform = new RTCRtpScriptTransform(e2eeWorker, decrypt)
      }
      if (info.screenTransceiver) {
        info.screenTransceiver.receiver.transform = new RTCRtpScriptTransform(e2eeWorker, decrypt)
      }
    }
    console.log('[WebRTC] E2EE transforms re-bound to the new worker')
  }, [e2eeWorker])

  const replaceLocalTracks = useCallback(async (stream: MediaStream) => {
    const audioTrack = stream.getAudioTracks()[0] ?? null
    const videoTrack = stream.getVideoTracks()[0] ?? null
    if (localAudioTransceiverRef.current && audioTrack) {
      await localAudioTransceiverRef.current.sender.replaceTrack(audioTrack)
      console.log('[WebRTC] replaced local audio track')
    }
    if (localVideoTransceiverRef.current && videoTrack) {
      await localVideoTransceiverRef.current.sender.replaceTrack(videoTrack)
      console.log('[WebRTC] replaced local video track')
    }
    // No renegotiation needed — replaceTrack sends media on the existing transceiver.
    // Renegotiation during ICE connecting causes str0m to fail ICE.
  }, [])

  const startScreenShare = useCallback(async (screenStream: MediaStream) => {
    const pc = pcRef.current
    if (!pc) return
    const track = screenStream.getVideoTracks()[0]
    if (!track) return
    // Hint the encoder to prioritise spatial detail (text sharpness) for screen share
    track.contentHint = 'detail'
    // Use addTransceiver (NOT addTrack) to guarantee a NEW transceiver.
    const transceiver = pc.addTransceiver(track, { direction: 'sendrecv' })
    screenTransceiverRef.current = transceiver

    // Apply E2EE to screen share sender
    if (e2eeEnabledRef.current && e2eeWorkerRef.current) {
      transceiver.sender.transform = new RTCRtpScriptTransform(e2eeWorkerRef.current, {
        operation: 'encrypt', participantId: participantIdRef.current,
      })
    }

    localScreenStreamRef.current = screenStream
    setLocalScreenStream(screenStream)
    // Send signal BEFORE renegotiation so the SFU sets screen_share_active
    // before processing the renegotiation that adds the screen mid.
    // WS messages are ordered, so ScreenShareActive arrives at run_media
    // before RenegotiationOffer — the new video mid is then correctly
    // identified as own_screen_mid.
    signalingRef.current.send({
      type: 'screen_share_started',
      from: participantIdRef.current,
      room_id: roomIdRef.current,
      track_id: 0,
    })
    await renegotiate()
    console.log('[WebRTC] screen share started')
  }, [renegotiate])

  const stopScreenShare = useCallback(async () => {
    const pc = pcRef.current
    if (!pc) return
    // Send signal BEFORE renegotiation for same ordering reason.
    signalingRef.current.send({
      type: 'screen_share_stopped',
      from: participantIdRef.current,
      room_id: roomIdRef.current,
      track_id: 0,
    })
    const transceiver = screenTransceiverRef.current
    if (transceiver) {
      transceiver.sender.track?.stop()
      try {
        pc.removeTrack(transceiver.sender)
        transceiver.direction = 'inactive'
      } catch { /* ignore */ }
    }
    screenTransceiverRef.current = null
    localScreenStreamRef.current = null
    screenShareToResumeRef.current = null
    setLocalScreenStream(null)
    await renegotiate()
    console.log('[WebRTC] screen share stopped')
  }, [renegotiate])

  startScreenShareRef.current = startScreenShare

  // Process message queue sequentially (like browser-demo's await handleSignalingMessage)
  const drainQueue = useCallback(async () => {
    if (processingRef.current) return
    processingRef.current = true
    try {
      while (messageQueueRef.current.length > 0) {
        const msg = messageQueueRef.current.shift()!
        try {
          await processMessage(msg)
        } catch (e) {
          console.error('[WebRTC] processMessage error:', e)
        }
      }
    } finally {
      processingRef.current = false
      // Re-drain if messages arrived between the last while check and finally.
      if (messageQueueRef.current.length > 0) {
        queueMicrotask(() => drainQueue())
      }
    }
  }, [processMessage])

  // Public handler: enqueue message and drain
  const handleMessage = useCallback((msg: SignalingMessage) => {
    messageQueueRef.current.push(msg)
    drainQueue()
  }, [drainQueue])

  // Apply sender encoding parameters on connection and when videoSettings change
  useEffect(() => {
    if (connectionState !== 'connected') return
    const pc = pcRef.current
    if (!pc) return
    try {
      const videoSenders = pc.getSenders().filter(s => s.track?.kind === 'video')
      for (const sender of videoSenders) {
        const params = sender.getParameters()
        if (params.encodings.length > 0) {
          params.encodings[0].maxBitrate = clampToBwe(getBitrate(videoSettings.height, videoSettings.frameRate), latestBweCapRef.current)
          params.encodings[0].maxFramerate = videoSettings.frameRate
          params.degradationPreference = 'maintain-resolution'
          sender.setParameters(params)
        }
      }
    } catch (e) {
      console.warn('[WebRTC] setParameters failed:', e)
    }
  }, [videoSettings, connectionState])

  // Cleanup on unmount
  useEffect(() => {
    return () => {
      if (renegotiationTimerRef.current) {
        clearTimeout(renegotiationTimerRef.current)
      }
      if (disconnectTimerRef.current) {
        clearTimeout(disconnectTimerRef.current)
      }
      // Stop screen share track if active
      const screenTransceiver = screenTransceiverRef.current
      if (screenTransceiver) {
        screenTransceiver.sender.track?.stop()
        screenTransceiverRef.current = null
      }
      if (pcRef.current) {
        pcRef.current.close()
        pcRef.current = null
      }
    }
  }, [])

  return {
    remotePeers,
    localRole,
    localDisplayName,
    connectionState,
    handleMessage,
    startScreenShare,
    stopScreenShare,
    localScreenStream,
    replaceLocalTracks,
  }
}
