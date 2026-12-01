import { useEffect, useState } from 'react'
import { useCall } from '@/context/CallContext'
import { recordingBannerText } from '@/lib/recording'

export function RecordingBanner() {
  const { recording } = useCall()
  const [, setTick] = useState(0)

  useEffect(() => {
    if (!recording) return
    const id = setInterval(() => setTick(t => t + 1), 30_000)
    return () => clearInterval(id)
  }, [recording])

  if (!recording) return null

  return (
    <div
      data-testid="recording-banner"
      data-recording-id={recording.recordingId}
      role="status"
      className="flex items-center justify-center gap-2 bg-destructive/10 border-b border-destructive/20 px-4 py-2 text-sm text-destructive text-center"
    >
      <span className="h-2 w-2 rounded-full bg-destructive" aria-hidden="true" />
      {recordingBannerText(recording, Date.now())}
    </div>
  )
}
