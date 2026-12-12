import { describe, it, expect, vi, beforeEach } from 'vitest'
import { renderHook, act } from '@testing-library/react'
import { useMediaDevices } from '@/hooks/useMediaDevices'
import { createMockStream, type MockMediaStreamTrack } from '../mocks/mock-media'

// ── Helpers ─────────────────────────────────────────────────────────────

async function flush(): Promise<void> {
  await act(async () => {
    await new Promise(r => setTimeout(r, 10))
  })
}

describe('useMediaDevices', () => {
  beforeEach(() => {
    // Reset getUserMedia spy between tests
    vi.restoreAllMocks()
  })

  it('acquires stream on mount and sets mediaReady', async () => {
    const { result } = renderHook(() => useMediaDevices())
    await flush()

    expect(result.current.mediaReady).toBe(true)
    expect(result.current.localStream).not.toBeNull()
  })

  it('initializes with video enabled when initialVideoEnabled=true', async () => {
    const { result } = renderHook(() => useMediaDevices({ initialVideoEnabled: true }))
    await flush()

    expect(result.current.videoEnabled).toBe(true)
    const videoTracks = result.current.localStream?.getVideoTracks() ?? []
    expect(videoTracks.length).toBeGreaterThan(0)
    expect(videoTracks[0].enabled).toBe(true)
  })

  it('initializes with audio enabled when initialAudioEnabled=true', async () => {
    const { result } = renderHook(() => useMediaDevices({ initialAudioEnabled: true }))
    await flush()

    expect(result.current.audioEnabled).toBe(true)
    const audioTracks = result.current.localStream?.getAudioTracks() ?? []
    expect(audioTracks.length).toBeGreaterThan(0)
    expect(audioTracks[0].enabled).toBe(true)
  })

  it('toggleVideo enables video track when off', async () => {
    const { result } = renderHook(() => useMediaDevices())
    await flush()

    expect(result.current.videoEnabled).toBe(false)

    await act(async () => {
      await result.current.toggleVideo()
    })

    expect(result.current.videoEnabled).toBe(true)
  })

  it('toggleVideo stops and removes the camera track when on (#42)', async () => {
    const { result } = renderHook(() => useMediaDevices({ initialVideoEnabled: true }))
    await flush()

    expect(result.current.videoEnabled).toBe(true)
    const camera = result.current.localStream!.getVideoTracks()[0]

    await act(async () => {
      await result.current.toggleVideo()
    })

    expect(result.current.videoEnabled).toBe(false)
    expect(camera.readyState).toBe('ended')
    expect(result.current.localStream!.getVideoTracks()).toHaveLength(0)
  })

  it('toggleVideo acquires a new camera track when turned back on (#42)', async () => {
    const { result } = renderHook(() => useMediaDevices({ initialVideoEnabled: true }))
    await flush()
    const first = result.current.localStream!.getVideoTracks()[0]

    await act(async () => { await result.current.toggleVideo() })
    await act(async () => { await result.current.toggleVideo() })

    const tracks = result.current.localStream!.getVideoTracks()
    expect(result.current.videoEnabled).toBe(true)
    expect(tracks).toHaveLength(1)
    expect(tracks[0].id).not.toBe(first.id)
    expect(tracks[0].readyState).toBe('live')
  })

  it('does not keep the camera running when joining with video off (#42)', async () => {
    const { result } = renderHook(() => useMediaDevices({ initialVideoEnabled: false }))
    await flush()

    expect(result.current.localStream!.getVideoTracks()).toHaveLength(0)
  })

  it('toggleAudio enables audio track when off', async () => {
    const { result } = renderHook(() => useMediaDevices())
    await flush()

    expect(result.current.audioEnabled).toBe(false)

    await act(async () => {
      await result.current.toggleAudio()
    })

    expect(result.current.audioEnabled).toBe(true)
  })

  it('toggleAudio disables audio track when on', async () => {
    const { result } = renderHook(() => useMediaDevices({ initialAudioEnabled: true }))
    await flush()

    await act(async () => {
      await result.current.toggleAudio()
    })

    expect(result.current.audioEnabled).toBe(false)
  })

  it('sets error when getUserMedia fails', async () => {
    const originalGUM = navigator.mediaDevices.getUserMedia
    navigator.mediaDevices.getUserMedia = vi.fn().mockRejectedValue(new Error('Permission denied'))

    const { result } = renderHook(() => useMediaDevices())
    await flush()

    expect(result.current.error).toBe('Permission denied')
    expect(result.current.mediaReady).toBe(true)
    expect(result.current.localStream).toBeNull()

    navigator.mediaDevices.getUserMedia = originalGUM
  })

  it('keeps the microphone when the camera is unavailable (#41)', async () => {
    const originalGUM = navigator.mediaDevices.getUserMedia
    navigator.mediaDevices.getUserMedia = vi.fn(async (c?: MediaStreamConstraints) => {
      if (c?.video) throw new Error('NotFoundError')
      return createMockStream(['audio']) as unknown as MediaStream
    })

    try {
      const { result } = renderHook(() => useMediaDevices({ initialAudioEnabled: true, initialVideoEnabled: true }))
      await flush()

      expect(result.current.error).toBeNull()
      expect(result.current.localStream?.getAudioTracks()).toHaveLength(1)
      expect(result.current.localStream?.getVideoTracks()).toHaveLength(0)
      expect(result.current.videoEnabled).toBe(false)
      expect(result.current.audioEnabled).toBe(true)

      let videoOn = true
      await act(async () => {
        videoOn = await result.current.toggleVideo()
      })
      expect(videoOn).toBe(false)
      expect(result.current.videoEnabled).toBe(false)
    } finally {
      navigator.mediaDevices.getUserMedia = originalGUM
    }
  })

  it('adds a camera track when video is turned on later (#41)', async () => {
    const originalGUM = navigator.mediaDevices.getUserMedia
    let cameraAvailable = false
    navigator.mediaDevices.getUserMedia = vi.fn(async (c?: MediaStreamConstraints) => {
      if (c?.video && !cameraAvailable) throw new Error('NotReadableError')
      return createMockStream(c?.audio ? ['audio'] : ['video']) as unknown as MediaStream
    })

    try {
      const { result } = renderHook(() => useMediaDevices())
      await flush()
      cameraAvailable = true

      await act(async () => {
        await result.current.toggleVideo()
      })
      expect(result.current.videoEnabled).toBe(true)
      expect(result.current.localStream?.getVideoTracks()).toHaveLength(1)
    } finally {
      navigator.mediaDevices.getUserMedia = originalGUM
    }
  })

  it('turns both flags off when every getUserMedia attempt fails (#99)', async () => {
    const originalGUM = navigator.mediaDevices.getUserMedia
    navigator.mediaDevices.getUserMedia = vi.fn().mockRejectedValue(new Error('NotFoundError'))

    try {
      const { result } = renderHook(() => useMediaDevices({ initialAudioEnabled: true, initialVideoEnabled: true }))
      await flush()

      expect(result.current.mediaReady).toBe(true)
      expect(result.current.videoEnabled).toBe(false)
      expect(result.current.audioEnabled).toBe(false)
    } finally {
      navigator.mediaDevices.getUserMedia = originalGUM
    }
  })

  it('toggleAudio stays off when there is no microphone (#99)', async () => {
    const originalGUM = navigator.mediaDevices.getUserMedia
    navigator.mediaDevices.getUserMedia = vi.fn(async (c?: MediaStreamConstraints) => {
      if (c?.audio) throw new Error('NotFoundError')
      return createMockStream(['video']) as unknown as MediaStream
    })

    try {
      const { result } = renderHook(() => useMediaDevices())
      await flush()

      let audioOn = true
      await act(async () => {
        audioOn = await result.current.toggleAudio()
      })
      expect(audioOn).toBe(false)
      expect(result.current.audioEnabled).toBe(false)
      expect(result.current.error).toBe('Microphone unavailable')
    } finally {
      navigator.mediaDevices.getUserMedia = originalGUM
    }
  })

  it('an ended camera track turns video off and reports it (#99)', async () => {
    const onDeviceLost = vi.fn()
    const { result } = renderHook(() => useMediaDevices({ initialVideoEnabled: true, initialAudioEnabled: true, onDeviceLost }))
    await flush()

    const camera = result.current.localStream!.getVideoTracks()[0] as unknown as MockMediaStreamTrack
    await act(async () => {
      camera.readyState = 'ended'
      camera.dispatchEvent(new Event('ended'))
    })

    expect(result.current.videoEnabled).toBe(false)
    expect(result.current.audioEnabled).toBe(true)
    expect(result.current.localStream!.getVideoTracks()).toHaveLength(0)
    expect(onDeviceLost).toHaveBeenCalledWith('video')
  })

  it('an ended microphone track turns audio off and reports it (#99)', async () => {
    const onDeviceLost = vi.fn()
    const { result } = renderHook(() => useMediaDevices({ initialVideoEnabled: true, initialAudioEnabled: true, onDeviceLost }))
    await flush()

    const mic = result.current.localStream!.getAudioTracks()[0] as unknown as MockMediaStreamTrack
    await act(async () => {
      mic.readyState = 'ended'
      mic.dispatchEvent(new Event('ended'))
    })

    expect(result.current.audioEnabled).toBe(false)
    expect(result.current.videoEnabled).toBe(true)
    expect(onDeviceLost).toHaveBeenCalledWith('audio')
  })

  it('a camera added later is also watched for ended (#99)', async () => {
    const onDeviceLost = vi.fn()
    const { result } = renderHook(() => useMediaDevices({ onDeviceLost }))
    await flush()

    await act(async () => { await result.current.toggleVideo() })
    const camera = result.current.localStream!.getVideoTracks()[0] as unknown as MockMediaStreamTrack
    await act(async () => {
      camera.readyState = 'ended'
      camera.dispatchEvent(new Event('ended'))
    })

    expect(result.current.videoEnabled).toBe(false)
    expect(onDeviceLost).toHaveBeenCalledWith('video')
  })

  it('devicechange drops a track that is no longer live (#99)', async () => {
    const listeners = new Set<EventListener>()
    const md = navigator.mediaDevices as MediaDevices
    const originalAdd = md.addEventListener
    const originalRemove = md.removeEventListener
    md.addEventListener = ((_: string, l: EventListener) => { listeners.add(l) }) as MediaDevices['addEventListener']
    md.removeEventListener = ((_: string, l: EventListener) => { listeners.delete(l) }) as MediaDevices['removeEventListener']

    try {
      const onDeviceLost = vi.fn()
      const { result, unmount } = renderHook(() => useMediaDevices({ initialVideoEnabled: true, onDeviceLost }))
      await flush()

      const camera = result.current.localStream!.getVideoTracks()[0] as unknown as MockMediaStreamTrack
      await act(async () => {
        camera.readyState = 'ended'
        listeners.forEach(l => l(new Event('devicechange')))
      })

      expect(result.current.videoEnabled).toBe(false)
      expect(result.current.localStream!.getVideoTracks()).toHaveLength(0)
      expect(onDeviceLost).toHaveBeenCalledWith('video')

      unmount()
      expect(listeners.size).toBe(0)
    } finally {
      md.addEventListener = originalAdd
      md.removeEventListener = originalRemove
    }
  })

  it('turning the camera off by hand does not report a lost device (#99)', async () => {
    const onDeviceLost = vi.fn()
    const { result } = renderHook(() => useMediaDevices({ initialVideoEnabled: true, onDeviceLost }))
    await flush()

    await act(async () => { await result.current.toggleVideo() })

    expect(onDeviceLost).not.toHaveBeenCalled()
  })

  it('concurrent acquire returns same stream', async () => {
    const gumSpy = vi.spyOn(navigator.mediaDevices, 'getUserMedia')

    const { result } = renderHook(() => useMediaDevices())
    await flush()

    // getUserMedia should only have been called once despite mount effect
    expect(gumSpy.mock.calls.length).toBe(1)
  })

  it('unmount stops all tracks', async () => {
    const { result, unmount } = renderHook(() => useMediaDevices())
    await flush()

    const tracks = result.current.localStream?.getTracks() ?? []
    expect(tracks.length).toBeGreaterThan(0)

    unmount()

    for (const track of tracks) {
      expect(track.readyState).toBe('ended')
    }
  })

  it('stops a stream granted after unmount', async () => {
    const stream = createMockStream(['audio', 'video'])
    let grant: () => void = () => {}
    vi.spyOn(navigator.mediaDevices, 'getUserMedia').mockImplementation(
      () => new Promise<MediaStream>((resolve) => {
        grant = () => resolve(stream as unknown as MediaStream)
      }),
    )
    const { result, unmount } = renderHook(() => useMediaDevices({ initialAudioEnabled: true, initialVideoEnabled: true }))
    await flush()
    expect(result.current.mediaReady).toBe(false)

    unmount()
    grant()
    await flush()

    expect(stream.getTracks()).toHaveLength(2)
    for (const track of stream.getTracks()) {
      expect(track.readyState).toBe('ended')
    }
  })

  it('stops a camera track granted after unmount', async () => {
    const { result, unmount } = renderHook(() => useMediaDevices())
    await flush()
    expect(result.current.localStream!.getVideoTracks()).toHaveLength(0)

    const camera = createMockStream(['video'])
    let grant: () => void = () => {}
    vi.spyOn(navigator.mediaDevices, 'getUserMedia').mockImplementation(
      () => new Promise<MediaStream>((resolve) => {
        grant = () => resolve(camera as unknown as MediaStream)
      }),
    )
    const stream = result.current.localStream!
    let toggled: Promise<boolean> = Promise.resolve(false)
    act(() => {
      toggled = result.current.toggleVideo()
    })
    await flush()

    unmount()
    grant()
    await flush()

    expect(await toggled).toBe(false)
    expect(camera.getVideoTracks()[0].readyState).toBe('ended')
    expect(stream.getVideoTracks()).toHaveLength(0)
  })

  it('updateVideoSettings calls applyConstraints', async () => {
    const { result } = renderHook(() => useMediaDevices({ initialVideoEnabled: true }))
    await flush()

    const videoTrack = result.current.localStream?.getVideoTracks()[0]
    const applySpy = vi.spyOn(videoTrack!, 'applyConstraints')

    act(() => {
      result.current.updateVideoSettings({ width: 1280, height: 720, frameRate: 30 })
    })

    expect(applySpy).toHaveBeenCalledWith({
      width: { ideal: 1280 },
      height: { ideal: 720 },
      frameRate: { ideal: 30 },
    })
  })

  it('startScreenShare returns a stream', async () => {
    const { result } = renderHook(() => useMediaDevices())
    await flush()

    let stream: MediaStream | null = null
    await act(async () => {
      stream = await result.current.startScreenShare()
    })

    expect(stream).not.toBeNull()
    expect(result.current.screenStream).not.toBeNull()
  })

  it('stopScreenShare stops tracks', async () => {
    const { result } = renderHook(() => useMediaDevices())
    await flush()

    await act(async () => {
      await result.current.startScreenShare()
    })

    const screenTracks = result.current.screenStream?.getTracks() ?? []

    act(() => {
      result.current.stopScreenShare()
    })

    expect(result.current.screenStream).toBeNull()
    for (const track of screenTracks) {
      expect(track.readyState).toBe('ended')
    }
  })
})
