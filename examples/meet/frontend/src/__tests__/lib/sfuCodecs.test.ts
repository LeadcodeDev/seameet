import { describe, expect, it } from 'vitest'
import { sfuVideoCodecs } from '@/lib/sfuCodecs'

const codec = (mimeType: string, sdpFmtpLine?: string) => ({ mimeType, clockRate: 90000, sdpFmtpLine })

describe('sfuVideoCodecs', () => {
  it('keeps only VP8 and rtx', () => {
    const all = [
      codec('video/H264', 'profile-level-id=42e01f'),
      codec('video/rtx'),
      codec('video/VP8'),
      codec('video/VP9', 'profile-id=0'),
      codec('video/AV1'),
      codec('video/red'),
      codec('video/ulpfec'),
      codec('video/rtx'),
    ]
    expect(sfuVideoCodecs(all).map(c => c.mimeType)).toEqual(['video/VP8', 'video/rtx', 'video/rtx'])
  })

  it('leaves the list unchanged when VP8 is missing', () => {
    const all = [codec('video/H264'), codec('video/rtx')]
    expect(sfuVideoCodecs(all)).toEqual(all)
  })
})
