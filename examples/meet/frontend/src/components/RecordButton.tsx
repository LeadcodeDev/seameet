import { Button } from '@/components/ui/button'
import { Tooltip, TooltipContent, TooltipTrigger } from '@/components/ui/tooltip'
import { useCall } from '@/context/CallContext'
import { Circle, Square } from 'lucide-react'

export function RecordButton() {
  const { localRole, recording, startRecording, stopRecording } = useCall()
  if (localRole !== 'host') return null

  const active = recording !== null
  const label = active ? 'Stop recording' : 'Start recording'

  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          data-testid="btn-record"
          data-recording={active ? 'on' : 'off'}
          aria-label={label}
          variant={active ? 'destructive' : 'secondary'}
          size="icon"
          className="h-12 w-12 rounded-full"
          onClick={active ? stopRecording : startRecording}
        >
          {active ? <Square className="h-5 w-5" /> : <Circle className="h-5 w-5" />}
        </Button>
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  )
}
