import { describe, it, expect } from 'vitest'
import { reduceRecording, recordingBannerText, isRecordingNotice } from '@/lib/recording'
import type { SignalingMessage } from '@/types'

const status = (recording?: { recording_id: string; elapsed_ms: number }): SignalingMessage => ({
  type: 'room_status',
  room_id: 'r',
  participants: [],
  recording,
})

describe('reduceRecording', () => {
  it('room_status with recording sets the start from elapsed_ms', () => {
    const next = reduceRecording(null, status({ recording_id: 'a', elapsed_ms: 180_000 }), 1_000_000)
    expect(next).toEqual({ recordingId: 'a', startedAtMs: 820_000 })
  })

  it('room_status keeps the same state for the same recording', () => {
    const prev = { recordingId: 'a', startedAtMs: 1 }
    expect(reduceRecording(prev, status({ recording_id: 'a', elapsed_ms: 5 }), 100)).toBe(prev)
  })

  it('room_status without recording clears it', () => {
    expect(reduceRecording({ recordingId: 'a', startedAtMs: 1 }, status(), 100)).toBeNull()
  })

  it('recording_started sets it', () => {
    const msg: SignalingMessage = { type: 'recording_started', room_id: 'r', recording: { recording_id: 'b', elapsed_ms: 1000 } }
    expect(reduceRecording(null, msg, 5000)).toEqual({ recordingId: 'b', startedAtMs: 4000 })
  })

  it('recording_stopped clears only the matching id', () => {
    const prev = { recordingId: 'a', startedAtMs: 1 }
    const stop = (id: string): SignalingMessage => ({ type: 'recording_stopped', room_id: 'r', recording_id: id, reason: 'stopped' })
    expect(reduceRecording(prev, stop('a'), 10)).toBeNull()
    expect(reduceRecording(prev, stop('z'), 10)).toBe(prev)
  })

  it('unrelated messages return prev', () => {
    const prev = { recordingId: 'a', startedAtMs: 1 }
    expect(reduceRecording(prev, { type: 'bwe_update', max_bitrate_bps: 1 }, 10)).toBe(prev)
  })
})

describe('recordingBannerText', () => {
  it('banner text', () => {
    const state = { recordingId: 'a', startedAtMs: 0 }
    expect(recordingBannerText(state, 30_000)).toBe('This meeting is being recorded')
    expect(recordingBannerText(state, 239_000)).toBe('This meeting is being recorded · since 3 min')
  })
})

describe('isRecordingNotice', () => {
  it('matches the recording: prefix only', () => {
    expect(isRecordingNotice({ code: 403, message: 'recording: host role required' })).toBe(true)
    expect(isRecordingNotice({ code: 403, message: 'e2ee_required' })).toBe(false)
  })
})
