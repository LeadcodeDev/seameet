import { createContext, useContext, useEffect, useCallback, useRef, useState, type ReactNode } from 'react'
import { useNavigate } from 'react-router-dom'
import { useSignaling } from '@/hooks/useSignaling'
import { useMediaDevices, type MediaKind, type VideoSettings } from '@/hooks/useMediaDevices'
import { useWebRTC, isMediaSessionEnded, type RemotePeer } from '@/hooks/useWebRTC'
import { useE2EE, type E2EEPeerState, type IdentityChange } from '@/hooks/useE2EE'
import type { ChatMessage } from '@/components/ChatPanel'
import type { SignalingMessage } from '@/types'
import { classifyIds, reduceConnectedApps, type ConnectedApps, type IdClasses } from '@/lib/connectedApps'
import { reduceRecording, isRecordingNotice, type RecordingState } from '@/lib/recording'
import { pushRecentSpeaker } from '@/lib/roomMode'
import { pausedVideoIds, VideoSubscriptionTracker } from '@/lib/videoSubscription'
import { useVerification, type VerificationStatus } from '@/hooks/useVerification'
import { appKeyStatus, parseExpectedFingerprint, type AppKeyStatus } from '@/lib/appTrust'

const FATAL_ERROR_CODES = new Set([401, 403])

const EXPECTED_APP_FINGERPRINT = parseExpectedFingerprint(import.meta.env.VITE_APP_IDENTITY_FINGERPRINT)

interface CallContextValue {
  participantId: string
  displayName: string
  roomId: string
  localStream: MediaStream | null
  remotePeers: Map<string, RemotePeer>
  localRole: 'host' | 'member'
  localDisplayName: string | null
  audioEnabled: boolean
  videoEnabled: boolean
  videoSettings: VideoSettings
  toggleAudio: () => Promise<void>
  toggleVideo: () => Promise<void>
  updateVideoSettings: (settings: VideoSettings) => void
  startScreenShare: () => Promise<void>
  stopScreenShare: () => Promise<void>
  localScreenStream: MediaStream | null
  connectionState: RTCPeerConnectionState
  signalingState: 'connecting' | 'open' | 'closed'
  /** True while the WebSocket is re-establishing after having been open, or
   *  while the media connection is failed or disconnected — used to render
   *  the "Reconnecting…" banner. */
  reconnecting: boolean
  /** Latest fatal signalling error from the SFU (e.g. 401 expired token,
   *  403 e2ee_required). Null when none. */
  fatalError: { code: number; message: string } | null
  leave: () => void
  e2eeEnabled: boolean
  e2eePeerStates: Map<string, E2EEPeerState>
  e2eeSafetyNumbers: Map<string, string>
  e2eeIdentityFingerprints: Map<string, string>
  /** Participants and apps that now present another identity key than the
   *  one first seen. No key is sent to the new identity until accepted. */
  e2eeIdentityChanges: Map<string, IdentityChange>
  /** Trust the identity key a participant or app now presents. */
  acceptPeerIdentity: (peerId: string) => void
  connectedApps: ConnectedApps
  /** Whether a server app receives this participant's E2EE keys. */
  appKeyAccess: (appId: string) => AppKeyStatus
  /** True when the deployment configured the fingerprint apps must present. */
  appFingerprintExpected: boolean
  /** Send the E2EE keys to an app, now and at every rotation. */
  allowAppKeys: (appId: string) => void
  /** Keep the E2EE keys from an app. The participant stays in the call. */
  refuseAppKeys: (appId: string) => void
  recording: RecordingState | null
  recordingNotice: string | null
  dismissRecordingNotice: () => void
  startRecording: () => void
  stopRecording: () => void
  /** Tiles whose video frames the worker is currently dropping because no
   *  E2EE key is installed yet. `local` is true when our own outbound
   *  encryption is blocked; `peers` lists peer ids whose inbound frames we
   *  cannot decrypt yet. The UI renders a "waiting for E2EE" overlay on
   *  matching tiles. */
  e2eeNotReady: { local: boolean; peers: Set<string> }
  chatMessages: ChatMessage[]
  sendChatMessage: (content: string) => void
  activeSpeakerId: string | null
  /** Most-recent-first list of speakers, capped — used by VideoGrid to
   *  decide who keeps live video when the room is too large to render
   *  every tile. */
  recentSpeakers: string[]
  /** Per-peer verification status (session-scoped). Drives the "verified"
   *  shield on tiles and the verify button in the safety-number panel. */
  verificationStatus: (peerId: string) => VerificationStatus
  /** Mark a peer as verified. The current safety number is snapshotted; if
   *  it ever changes mid-session the status flips to 'changed'. */
  markPeerVerified: (peerId: string) => void
  /** Clear a peer's verification flag (manual revoke / dismiss warning). */
  clearPeerVerification: (peerId: string) => void
  mediaError: string | null
  setVisibleVideo: (ids: ReadonlySet<string>) => void
}

const CallContext = createContext<CallContextValue | null>(null)

interface CallProviderProps {
  participantId: string
  displayName: string
  roomId: string
  /**
   * Bearer credential the SFU's `on_authenticate` hook will see. In this
   * example it's a stub from `lib/auth.ts::getAuthToken()`; in production
   * pass whatever your IAM returns (typically a JWT).
   */
  authToken: string
  initialAudioEnabled?: boolean
  initialVideoEnabled?: boolean
  initialE2EEEnabled?: boolean
  children: ReactNode
}

export function CallProvider({ participantId, displayName, roomId, authToken, initialAudioEnabled, initialVideoEnabled, initialE2EEEnabled, children }: CallProviderProps) {
  const navigate = useNavigate()
  const joinedRef = useRef(false)
  const awaitingReadyRef = useRef(false)
  const [joined, setJoined] = useState(false)
  const [chatMessages, setChatMessages] = useState<ChatMessage[]>([])
  const [activeSpeakerId, setActiveSpeakerId] = useState<string | null>(null)
  const [recentSpeakers, setRecentSpeakers] = useState<string[]>([])
  const [fatalError, setFatalError] = useState<{ code: number; message: string } | null>(null)
  const everOpenRef = useRef(false)

  // Ref-based message routing: useSignaling → useWebRTC
  const webrtcHandlerRef = useRef<(msg: SignalingMessage) => void>(() => {})
  const [connectedApps, setConnectedApps] = useState<ConnectedApps>(new Map())
  const idClassesRef = useRef<IdClasses>(new Map())
  const updateConnectedApps = (msg: SignalingMessage) => {
    const classes = classifyIds(idClassesRef.current, msg)
    idClassesRef.current = classes
    setConnectedApps(prev => reduceConnectedApps(prev, msg, classes))
  }
  const [recording, setRecording] = useState<RecordingState | null>(null)
  const [recordingNotice, setRecordingNotice] = useState<string | null>(null)

  const signaling = useSignaling({
    onMessage: (msg) => {
      if (msg.type === 'ready') awaitingReadyRef.current = false
      if (msg.type === 'app_attached' || msg.type === 'app_detached') {
        updateConnectedApps(msg)
        return
      }
      if (msg.type === 'recording_started' || msg.type === 'recording_stopped') {
        setRecording(prev => reduceRecording(prev, msg, Date.now()))
        return
      }
      if (msg.type === 'room_status') {
        updateConnectedApps(msg)
        setRecording(prev => reduceRecording(prev, msg, Date.now()))
      }
      // Route E2EE signaling messages to the E2EE hook
      if (msg.type === 'e2ee_public_key' || msg.type === 'e2ee_sender_key' || msg.type === 'e2ee_key_rotation') {
        e2eeHandlerRef.current(msg)
        return
      }
      // Handle chat messages
      if (msg.type === 'chat_message') {
        ;(async () => {
          let content = msg.content
          let encrypted = false
          if (msg.encrypted) {
            const decrypted = await e2eeRef.current.decryptChat(msg.from, msg.content, msg.key_id ?? 0)
            if (decrypted !== null) {
              content = decrypted
            } else {
              content = '\u{1F512} Message chiffré'
              encrypted = true
            }
          }
          const id = `${msg.from}-${msg.timestamp}`
          setChatMessages(prev => {
            if (prev.some(m => m.id === id)) return prev
            const next = [...prev, {
              id,
              from: msg.from,
              displayName: msg.display_name ?? msg.from.slice(0, 8),
              content,
              timestamp: msg.timestamp,
              encrypted,
            }]
            // Keep only the most recent 500 messages to avoid unbounded growth
            return next.length > 500 ? next.slice(-500) : next
          })
        })()
        return
      }
      // Handle active speaker
      if (msg.type === 'active_speaker') {
        setActiveSpeakerId(msg.speaker)
        setRecentSpeakers(prev => pushRecentSpeaker(prev, msg.speaker))
        return
      }
      // Surface fatal signalling errors. 401 means the bearer was rejected
      // by `on_authenticate` — the example only checks non-empty so we
      // never see 401 in dev; integrators with a real IAM will, and should
      // bounce the user back to their login flow.
      if (msg.type === 'error' && isRecordingNotice(msg)) {
        setRecordingNotice(msg.message)
        return
      }
      if (msg.type === 'error' && isMediaSessionEnded(msg)) {
        webrtcHandlerRef.current(msg)
        return
      }
      if (msg.type === 'error') {
        console.warn(`[CallContext] signaling error ${msg.code}: ${msg.message}`)
        if (awaitingReadyRef.current || FATAL_ERROR_CODES.has(msg.code)) setFatalError({ code: msg.code, message: msg.message })
        webrtcHandlerRef.current(msg)
        return
      }
      webrtcHandlerRef.current(msg)
    },
  })

  // E2EE hook
  const e2ee = useE2EE({
    enabled: initialE2EEEnabled ?? false,
    participantId,
    roomId,
    signaling,
    joined,
    expectedAppFingerprint: EXPECTED_APP_FINGERPRINT,
  })

  const verification = useVerification(e2ee.safetyNumbers)

  // Ref for e2ee handler to avoid stale closures
  const e2eeHandlerRef = useRef<(msg: SignalingMessage) => void>(() => {})
  e2eeHandlerRef.current = e2ee.handleMessage

  // Ref for e2ee encrypt/decrypt to avoid stale closures in async chat handler
  const e2eeRef = useRef(e2ee)
  e2eeRef.current = e2ee

  // Ref to call webrtc.stopScreenShare when browser native stop fires
  const webrtcScreenStopRef = useRef<() => Promise<void>>(async () => {})
  const deviceLostRef = useRef<(kind: MediaKind) => void>(() => {})

  const media = useMediaDevices({
    onScreenShareEnded: () => {
      webrtcScreenStopRef.current()
    },
    onDeviceLost: (kind) => {
      deviceLostRef.current(kind)
    },
    initialAudioEnabled,
    initialVideoEnabled,
  })

  const webrtc = useWebRTC({
    participantId,
    roomId,
    localStream: media.localStream,
    signaling,
    videoSettings: media.videoSettings,
    e2eeWorker: e2ee.worker,
    e2eeEnabled: e2ee.enabled,
  })

  // Wire WebRTC handler — updated every render (safe, no side effects)
  webrtcHandlerRef.current = webrtc.handleMessage
  webrtcScreenStopRef.current = webrtc.stopScreenShare

  // Refs tracking the *current* media state so the join effect always sends
  // the correct mute signals — both on first join and on WS reconnection.
  const videoEnabledRef = useRef(initialVideoEnabled ?? false)
  const audioEnabledRef = useRef(initialAudioEnabled ?? false)
  videoEnabledRef.current = media.videoEnabled
  audioEnabledRef.current = media.audioEnabled

  // Join room once signaling is open AND media has been acquired (or failed) —
  // ensures createOfferToServer receives real tracks when available.
  useEffect(() => {
    if (signaling.state === 'open' && media.mediaReady && !joinedRef.current) {
      joinedRef.current = true
      awaitingReadyRef.current = true
      console.log(`[CallContext] joining room ${roomId} as ${participantId.slice(0, 8)}`)
      signaling.join(participantId, roomId, displayName, authToken || undefined)
      // Signal current mute state (correct on first join and on reconnection)
      signaling.send({ type: videoEnabledRef.current ? 'unmute_video' : 'mute_video', from: participantId, room_id: roomId })
      signaling.send({ type: audioEnabledRef.current ? 'unmute_audio' : 'mute_audio', from: participantId, room_id: roomId })
      setJoined(true)
    }
  }, [signaling.state, signaling, media.mediaReady, participantId, roomId, displayName, authToken])

  // Reset joinedRef when signaling reconnects
  useEffect(() => {
    if (signaling.state === 'closed') {
      joinedRef.current = false
      awaitingReadyRef.current = false
      setJoined(false)
    }
    if (signaling.state === 'open') {
      everOpenRef.current = true
      // Clear any stale fatal error from before the reconnect; if the error
      // persists the server will re-send it immediately after re-join.
      setFatalError(null)
    }
  }, [signaling.state])

  // When localStream transitions from null to a real stream, replace the dummy
  // transceiver tracks so the SFU receives real media without renegotiation.
  const prevLocalStreamRef = useRef<MediaStream | null>(null)
  useEffect(() => {
    if (media.localStream && !prevLocalStreamRef.current) {
      webrtc.replaceLocalTracks(media.localStream)
    }
    prevLocalStreamRef.current = media.localStream
  }, [media.localStream, webrtc])

  deviceLostRef.current = (kind) => {
    if (!joinedRef.current) return
    signaling.send({ type: kind === 'video' ? 'mute_video' : 'mute_audio', from: participantId, room_id: roomId })
  }

  const handleToggleAudio = useCallback(async () => {
    const wasOn = media.audioEnabled
    const audioOn = await media.toggleAudio()
    if (!audioOn) {
      if (wasOn) signaling.send({ type: 'mute_audio', from: participantId, room_id: roomId })
    } else {
      signaling.send({ type: 'unmute_audio', from: participantId, room_id: roomId })
      if (media.localStream) {
        await webrtc.replaceLocalTracks(media.localStream)
      }
    }
  }, [media, signaling, participantId, roomId, webrtc])

  const handleToggleVideo = useCallback(async () => {
    const videoOn = await media.toggleVideo()
    if (!videoOn) {
      signaling.send({ type: 'mute_video', from: participantId, room_id: roomId })
    } else {
      signaling.send({ type: 'unmute_video', from: participantId, room_id: roomId })
      if (media.localStream) {
        await webrtc.replaceLocalTracks(media.localStream)
      }
    }
  }, [media, signaling, participantId, roomId, webrtc])

  const handleUpdateVideoSettings = useCallback((settings: VideoSettings) => {
    media.updateVideoSettings(settings)
    signaling.send({
      type: 'video_config_changed',
      from: participantId,
      room_id: roomId,
      width: settings.width,
      height: settings.height,
      fps: settings.frameRate,
    })
  }, [media, signaling, participantId, roomId])

  const handleStartScreenShare = useCallback(async () => {
    const stream = await media.startScreenShare()
    await webrtc.startScreenShare(stream)
  }, [media, webrtc])

  const handleStopScreenShare = useCallback(async () => {
    media.stopScreenShare()
    await webrtc.stopScreenShare()
  }, [media, webrtc])

  // Track E2EE peer lifecycle via remotePeers changes.
  const prevRemotePeerIdsRef = useRef<Set<string>>(new Set())
  useEffect(() => {
    if (!e2ee.enabled) return
    const currentIds = new Set(webrtc.remotePeers.keys())
    const prevIds = prevRemotePeerIdsRef.current

    // New peers
    for (const id of currentIds) {
      if (!prevIds.has(id)) {
        e2ee.onPeerJoined(id)
      }
    }
    // Left peers
    for (const id of prevIds) {
      if (!currentIds.has(id)) {
        e2ee.onPeerLeft(id)
      }
    }
    prevRemotePeerIdsRef.current = currentIds
  }, [webrtc.remotePeers, e2ee])

  const prevAppIdsRef = useRef<Set<string>>(new Set())
  useEffect(() => {
    const currentIds = new Set(connectedApps.keys())
    const prevIds = prevAppIdsRef.current
    for (const id of currentIds) {
      if (!prevIds.has(id)) e2ee.onAppAttached(id).catch(console.error)
    }
    for (const id of prevIds) {
      if (!currentIds.has(id)) e2ee.onAppDetached(id)
    }
    prevAppIdsRef.current = currentIds
  }, [connectedApps, e2ee])

  const [visibleVideo, setVisibleVideo] = useState<ReadonlySet<string> | null>(null)
  const subscriptionRef = useRef(new VideoSubscriptionTracker())
  useEffect(() => {
    if (!joined || signaling.state !== 'open') {
      subscriptionRef.current.reset()
      return
    }
    if (visibleVideo === null) return
    const paused = subscriptionRef.current.next(pausedVideoIds(Array.from(webrtc.remotePeers.keys()), visibleVideo))
    if (paused !== null) {
      signaling.send({ type: 'video_subscription', from: participantId, room_id: roomId, paused })
    }
  }, [joined, signaling, visibleVideo, webrtc.remotePeers, participantId, roomId])

  const handleSendChatMessage = useCallback((content: string) => {
    if (signaling.state !== 'open') {
      const ts = Date.now()
      setChatMessages(prev => [...prev, {
        id: `__system-${ts}`,
        from: '__system',
        displayName: 'system',
        content: 'Message non envoyé : connexion perdue.',
        timestamp: ts,
        system: true,
      }])
      return
    }
    if (e2eeRef.current.enabled) {
      e2eeRef.current.encryptChat(content).then((result) => {
        if (result) {
          signaling.send({
            type: 'chat_message',
            from: participantId,
            room_id: roomId,
            display_name: displayName,
            content: result.ciphertext,
            timestamp: Date.now(),
            encrypted: true,
            key_id: result.keyId,
          } as SignalingMessage)
        } else {
          console.error('[chat] encryption failed; message NOT sent (no plaintext fallback)')
          const ts = Date.now()
          setChatMessages(prev => [...prev, {
            id: `__system-${ts}`,
            from: '__system',
            displayName: 'system',
            content: 'Message non envoyé : échec du chiffrement E2EE.',
            timestamp: ts,
            system: true,
          }])
        }
      })
    } else {
      signaling.sendChatMessage(participantId, roomId, content, displayName)
    }
  }, [signaling, participantId, roomId, displayName])

  const startRecording = useCallback(() => {
    signaling.send({ type: 'start_recording', from: participantId, room_id: roomId })
  }, [signaling, participantId, roomId])

  const stopRecording = useCallback(() => {
    signaling.send({ type: 'stop_recording', from: participantId, room_id: roomId })
  }, [signaling, participantId, roomId])

  const dismissRecordingNotice = useCallback(() => setRecordingNotice(null), [])

  const acceptPeerIdentity = useCallback((peerId: string) => {
    e2eeRef.current.acceptIdentity(peerId).catch(console.error)
  }, [])

  const { appAccess, identityFingerprints } = e2ee
  const appKeyAccess = useCallback((appId: string): AppKeyStatus => appKeyStatus(
    appAccess.get(appId) ?? 'pending', identityFingerprints.get(appId), EXPECTED_APP_FINGERPRINT,
  ), [appAccess, identityFingerprints])

  const allowAppKeys = useCallback((appId: string) => {
    e2eeRef.current.acceptApp(appId).catch(console.error)
  }, [])

  const refuseAppKeys = useCallback((appId: string) => {
    e2eeRef.current.refuseApp(appId)
  }, [])

  const leave = useCallback(() => {
    signaling.close()
    navigate('/')
  }, [signaling, navigate])

  const value: CallContextValue = {
    participantId,
    displayName,
    roomId,
    localStream: media.localStream,
    remotePeers: webrtc.remotePeers,
    localRole: webrtc.localRole,
    localDisplayName: webrtc.localDisplayName,
    audioEnabled: media.audioEnabled,
    videoEnabled: media.videoEnabled,
    videoSettings: media.videoSettings,
    toggleAudio: handleToggleAudio,
    toggleVideo: handleToggleVideo,
    updateVideoSettings: handleUpdateVideoSettings,
    startScreenShare: handleStartScreenShare,
    stopScreenShare: handleStopScreenShare,
    localScreenStream: webrtc.localScreenStream,
    connectionState: webrtc.connectionState,
    signalingState: signaling.state,
    reconnecting: (everOpenRef.current && signaling.state !== 'open')
      || webrtc.connectionState === 'failed'
      || webrtc.connectionState === 'disconnected',
    fatalError,
    leave,
    e2eeEnabled: e2ee.enabled,
    e2eePeerStates: e2ee.peerStates,
    e2eeSafetyNumbers: e2ee.safetyNumbers,
    e2eeIdentityFingerprints: e2ee.identityFingerprints,
    e2eeIdentityChanges: e2ee.identityChanges,
    acceptPeerIdentity,
    connectedApps,
    appKeyAccess,
    appFingerprintExpected: EXPECTED_APP_FINGERPRINT !== null,
    allowAppKeys,
    refuseAppKeys,
    recording,
    recordingNotice,
    dismissRecordingNotice,
    startRecording,
    stopRecording,
    e2eeNotReady: e2ee.e2eeNotReady,
    chatMessages,
    sendChatMessage: handleSendChatMessage,
    activeSpeakerId,
    recentSpeakers,
    verificationStatus: verification.status,
    markPeerVerified: verification.markVerified,
    clearPeerVerification: verification.clear,
    mediaError: media.error,
    setVisibleVideo,
  }

  return (
    <CallContext.Provider value={value}>
      {children}
    </CallContext.Provider>
  )
}

export function useCall(): CallContextValue {
  const ctx = useContext(CallContext)
  if (!ctx) {
    throw new Error('useCall must be used within a CallProvider')
  }
  return ctx
}
