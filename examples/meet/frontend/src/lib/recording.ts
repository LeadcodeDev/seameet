import type { SignalingMessage } from '@/types'

export interface RecordingState { recordingId: string; startedAtMs: number }

export function reduceRecording(prev: RecordingState | null, msg: SignalingMessage, nowMs: number): RecordingState | null {
  switch (msg.type) {
    case 'room_status':
      if (!msg.recording) return null
      if (prev?.recordingId === msg.recording.recording_id) return prev
      return { recordingId: msg.recording.recording_id, startedAtMs: nowMs - msg.recording.elapsed_ms }
    case 'recording_started':
      return { recordingId: msg.recording.recording_id, startedAtMs: nowMs - msg.recording.elapsed_ms }
    case 'recording_stopped':
      return prev?.recordingId === msg.recording_id ? null : prev
    default:
      return prev
  }
}

export function recordingBannerText(state: RecordingState, nowMs: number): string {
  const minutes = Math.floor((nowMs - state.startedAtMs) / 60000)
  return minutes < 1
    ? 'This meeting is being recorded'
    : `This meeting is being recorded · since ${minutes} min`
}

export function isRecordingNotice(msg: { code: number; message: string }): boolean {
  return msg.message.startsWith('recording:')
}
