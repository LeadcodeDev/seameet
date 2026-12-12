import { useState, useEffect, useCallback, useRef } from 'react'

export interface VideoSettings {
  width: number
  height: number
  frameRate: number
}

const DEFAULT_VIDEO_SETTINGS: VideoSettings = { width: 640, height: 480, frameRate: 24 }

export type MediaKind = 'audio' | 'video'

export interface UseMediaDevicesOptions {
  onScreenShareEnded?: () => void
  onDeviceLost?: (kind: MediaKind) => void
  initialAudioEnabled?: boolean
  initialVideoEnabled?: boolean
}

export interface UseMediaDevicesReturn {
  localStream: MediaStream | null
  mediaReady: boolean
  audioEnabled: boolean
  videoEnabled: boolean
  videoSettings: VideoSettings
  toggleAudio: () => Promise<boolean>
  /** Resolves to whether video is on afterwards. */
  toggleVideo: () => Promise<boolean>
  updateVideoSettings: (settings: VideoSettings) => void
  startScreenShare: () => Promise<MediaStream>
  stopScreenShare: () => void
  screenStream: MediaStream | null
  error: string | null
}

function videoConstraints(settings: VideoSettings): MediaTrackConstraints {
  return {
    width: { ideal: settings.width },
    height: { ideal: settings.height },
    frameRate: { ideal: settings.frameRate, max: 60 },
  }
}

/**
 * Microphone and camera in one stream. When the combined request fails (no
 * camera, camera busy or denied), each kind is requested on its own so a
 * missing camera does not also cost the microphone. Rejects only when
 * neither kind is available.
 */
async function getUserMediaPerKind(video: MediaTrackConstraints): Promise<MediaStream> {
  try {
    return await navigator.mediaDevices.getUserMedia({ audio: true, video })
  } catch (combinedError) {
    const tracks: MediaStreamTrack[] = []
    for (const constraints of [{ audio: true }, { video }]) {
      try {
        const partial = await navigator.mediaDevices.getUserMedia(constraints)
        tracks.push(...partial.getTracks())
      } catch {
        // This kind is unavailable; keep the other one.
      }
    }
    if (tracks.length === 0) throw combinedError
    return new MediaStream(tracks)
  }
}

/** Stops the camera and removes its tracks from `stream`, which turns the camera light off. */
function stopCameraTracks(stream: MediaStream): void {
  for (const track of stream.getVideoTracks()) {
    track.stop()
    stream.removeTrack(track)
  }
}

async function addDeviceTrack(
  stream: MediaStream,
  kind: MediaKind,
  settings: VideoSettings,
  watch: (track: MediaStreamTrack) => void,
  released: () => boolean,
): Promise<boolean> {
  try {
    const device = await navigator.mediaDevices.getUserMedia(
      kind === 'video' ? { video: videoConstraints(settings) } : { audio: true },
    )
    if (released()) {
      device.getTracks().forEach((t) => t.stop())
      return false
    }
    for (const track of device.getTracks()) {
      if (track.kind !== kind) {
        track.stop()
        continue
      }
      if (kind === 'video') track.contentHint = 'motion'
      watch(track)
      stream.addTrack(track)
    }
    return stream.getTracks().some((t) => t.kind === kind)
  } catch {
    return false
  }
}

export function useMediaDevices(options?: UseMediaDevicesOptions): UseMediaDevicesReturn {
  const [localStream, setLocalStream] = useState<MediaStream | null>(null)
  const [mediaReady, setMediaReady] = useState(false)
  const [audioEnabled, setAudioEnabled] = useState(options?.initialAudioEnabled ?? false)
  const [videoEnabled, setVideoEnabled] = useState(options?.initialVideoEnabled ?? false)
  const [videoSettings, setVideoSettings] = useState<VideoSettings>(DEFAULT_VIDEO_SETTINGS)
  const [screenStream, setScreenStream] = useState<MediaStream | null>(null)
  const [error, setError] = useState<string | null>(null)
  const streamRef = useRef<MediaStream | null>(null)
  const acquiringRef = useRef<Promise<MediaStream | null> | null>(null)
  const videoSettingsRef = useRef(videoSettings)
  videoSettingsRef.current = videoSettings
  const onScreenShareEndedRef = useRef(options?.onScreenShareEnded)
  onScreenShareEndedRef.current = options?.onScreenShareEnded
  const onDeviceLostRef = useRef(options?.onDeviceLost)
  onDeviceLostRef.current = options?.onDeviceLost

  const dropTrack = useCallback((track: MediaStreamTrack) => {
    const stream = streamRef.current
    if (!stream || !stream.getTracks().includes(track)) return
    track.stop()
    stream.removeTrack(track)
    const kind = track.kind === 'video' ? 'video' : 'audio'
    if (kind === 'video') setVideoEnabled(false)
    else setAudioEnabled(false)
    onDeviceLostRef.current?.(kind)
  }, [])

  const watchTrack = useCallback((track: MediaStreamTrack) => {
    track.addEventListener('ended', () => dropTrack(track))
  }, [dropTrack])

  useEffect(() => {
    const devices = navigator.mediaDevices
    if (typeof devices?.addEventListener !== 'function') return
    const onDeviceChange = () => {
      streamRef.current?.getTracks()
        .filter((t) => t.readyState === 'ended')
        .forEach(dropTrack)
    }
    devices.addEventListener('devicechange', onDeviceChange)
    return () => devices.removeEventListener('devicechange', onDeviceChange)
  }, [dropTrack])

  // A device request can still be waiting on the permission prompt when the
  // hook unmounts; whatever it returns afterwards must be stopped, not kept.
  const unmountedRef = useRef(false)
  const isUnmounted = useCallback(() => unmountedRef.current, [])

  // Cleanup on unmount: stop all tracks
  useEffect(() => {
    unmountedRef.current = false
    return () => {
      unmountedRef.current = true
      if (streamRef.current) {
        streamRef.current.getTracks().forEach((t) => t.stop())
      }
    }
  }, [])

  const acquireStream = useCallback(async (): Promise<MediaStream | null> => {
    // Already have a stream
    if (streamRef.current) return streamRef.current

    // Guard against concurrent calls
    if (acquiringRef.current) return acquiringRef.current

    const promise = (async () => {
      try {
        const stream = await getUserMediaPerKind(videoConstraints(videoSettingsRef.current))
        if (unmountedRef.current) {
          stream.getTracks().forEach((t) => t.stop())
          return null
        }
        if (stream.getVideoTracks().length === 0) setVideoEnabled(false)
        if (stream.getAudioTracks().length === 0) setAudioEnabled(false)
        // Disable all tracks immediately — callers will enable what they need
        stream.getTracks().forEach((t) => { t.enabled = false })
        // Hint the encoder to prioritise temporal resolution (FPS) for camera video
        stream.getVideoTracks().forEach((t) => { t.contentHint = 'motion' })
        stream.getTracks().forEach(watchTrack)
        streamRef.current = stream
        setLocalStream(stream)
        setMediaReady(true)
        return stream
      } catch (e) {
        setError(e instanceof Error ? e.message : 'Failed to access media devices')
        setVideoEnabled(false)
        setAudioEnabled(false)
        setMediaReady(true)
        return null
      } finally {
        acquiringRef.current = null
      }
    })()

    acquiringRef.current = promise
    return promise
  }, [watchTrack])

  // Always acquire stream on mount so that localStream is available for the
  // initial WebRTC offer (real tracks, no dummy transceivers). Then enable
  // only the tracks the user selected in the lobby.
  const initialAudioRef = useRef(options?.initialAudioEnabled ?? false)
  const initialVideoRef = useRef(options?.initialVideoEnabled ?? false)
  useEffect(() => {
    let cancelled = false
    ;(async () => {
      const stream = await acquireStream()
      if (!stream || cancelled) return
      if (initialVideoRef.current) {
        stream.getVideoTracks().forEach((t) => { t.enabled = true })
      } else {
        stopCameraTracks(stream)
      }
      if (initialAudioRef.current) {
        stream.getAudioTracks().forEach((t) => { t.enabled = true })
      }
    })()
    return () => { cancelled = true }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  const toggleVideo = useCallback(async (): Promise<boolean> => {
    if (videoEnabled) {
      if (streamRef.current) stopCameraTracks(streamRef.current)
      setVideoEnabled(false)
      return false
    }
    // Turning on — acquire stream if needed, then a fresh camera track
    const stream = await acquireStream()
    if (!stream) return false
    if (stream.getVideoTracks().length === 0 && !(await addDeviceTrack(stream, 'video', videoSettingsRef.current, watchTrack, isUnmounted))) {
      setError('Camera unavailable')
      return false
    }
    stream.getVideoTracks().forEach((t) => { t.enabled = true })
    setVideoEnabled(true)
    return true
  }, [videoEnabled, acquireStream, watchTrack, isUnmounted])

  const toggleAudio = useCallback(async (): Promise<boolean> => {
    if (audioEnabled) {
      streamRef.current?.getAudioTracks().forEach((t) => { t.enabled = false })
      setAudioEnabled(false)
      return false
    }
    const stream = await acquireStream()
    if (!stream) return false
    if (stream.getAudioTracks().length === 0 && !(await addDeviceTrack(stream, 'audio', videoSettingsRef.current, watchTrack, isUnmounted))) {
      setError('Microphone unavailable')
      return false
    }
    stream.getAudioTracks().forEach((t) => { t.enabled = true })
    setAudioEnabled(true)
    return true
  }, [audioEnabled, acquireStream, watchTrack, isUnmounted])

  const updateVideoSettings = useCallback((settings: VideoSettings) => {
    setVideoSettings(settings)
    if (streamRef.current) {
      const videoTrack = streamRef.current.getVideoTracks()[0]
      if (videoTrack) {
        videoTrack.applyConstraints({
          width: { ideal: settings.width },
          height: { ideal: settings.height },
          frameRate: { ideal: settings.frameRate },
        })
      }
    }
  }, [])

  const startScreenShare = useCallback(async () => {
    const stream = await navigator.mediaDevices.getDisplayMedia({ video: true })
    setScreenStream(stream)
    // Auto-stop when user clicks "Stop sharing" in browser UI
    stream.getVideoTracks()[0]?.addEventListener('ended', () => {
      setScreenStream(null)
      onScreenShareEndedRef.current?.()
    })
    return stream
  }, [])

  const stopScreenShare = useCallback(() => {
    if (screenStream) {
      screenStream.getTracks().forEach((t) => t.stop())
      setScreenStream(null)
    }
  }, [screenStream])

  return {
    localStream,
    mediaReady,
    audioEnabled,
    videoEnabled,
    videoSettings,
    toggleAudio,
    toggleVideo,
    updateVideoSettings,
    startScreenShare,
    stopScreenShare,
    screenStream,
    error,
  }
}
