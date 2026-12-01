import { useState, useEffect, useCallback, useRef } from 'react'

export interface VideoSettings {
  width: number
  height: number
  frameRate: number
}

const DEFAULT_VIDEO_SETTINGS: VideoSettings = { width: 640, height: 480, frameRate: 24 }

export interface UseMediaDevicesOptions {
  onScreenShareEnded?: () => void
  initialAudioEnabled?: boolean
  initialVideoEnabled?: boolean
}

export interface UseMediaDevicesReturn {
  localStream: MediaStream | null
  mediaReady: boolean
  audioEnabled: boolean
  videoEnabled: boolean
  videoSettings: VideoSettings
  toggleAudio: () => Promise<void>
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

/** Requests a camera track and adds it to `stream`. Returns false when none is available. */
async function addCameraTrack(stream: MediaStream, settings: VideoSettings): Promise<boolean> {
  try {
    const camera = await navigator.mediaDevices.getUserMedia({ video: videoConstraints(settings) })
    for (const track of camera.getVideoTracks()) {
      track.contentHint = 'motion'
      stream.addTrack(track)
    }
    return stream.getVideoTracks().length > 0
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

  // Cleanup on unmount: stop all tracks
  useEffect(() => {
    return () => {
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
        if (stream.getVideoTracks().length === 0) setVideoEnabled(false)
        if (stream.getAudioTracks().length === 0) setAudioEnabled(false)
        // Disable all tracks immediately — callers will enable what they need
        stream.getTracks().forEach((t) => { t.enabled = false })
        // Hint the encoder to prioritise temporal resolution (FPS) for camera video
        stream.getVideoTracks().forEach((t) => { t.contentHint = 'motion' })
        streamRef.current = stream
        setLocalStream(stream)
        setMediaReady(true)
        return stream
      } catch (e) {
        setError(e instanceof Error ? e.message : 'Failed to access media devices')
        setMediaReady(true)
        return null
      } finally {
        acquiringRef.current = null
      }
    })()

    acquiringRef.current = promise
    return promise
  }, [])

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
    if (stream.getVideoTracks().length === 0 && !(await addCameraTrack(stream, videoSettingsRef.current))) {
      setError('Camera unavailable')
      return false
    }
    stream.getVideoTracks().forEach((t) => { t.enabled = true })
    setVideoEnabled(true)
    return true
  }, [videoEnabled, acquireStream])

  const toggleAudio = useCallback(async () => {
    if (audioEnabled) {
      // Turning off
      if (streamRef.current) {
        streamRef.current.getAudioTracks().forEach((t) => { t.enabled = false })
      }
      setAudioEnabled(false)
    } else {
      // Turning on — acquire stream if needed
      const stream = await acquireStream()
      if (stream) {
        stream.getAudioTracks().forEach((t) => { t.enabled = true })
        setAudioEnabled(true)
      }
    }
  }, [audioEnabled, acquireStream])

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
