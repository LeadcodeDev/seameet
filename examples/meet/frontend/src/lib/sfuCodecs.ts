type Codec = { mimeType: string }

export function sfuVideoCodecs<C extends Codec>(codecs: readonly C[]): C[] {
  const vp8 = codecs.filter(c => c.mimeType.toLowerCase() === 'video/vp8')
  if (vp8.length === 0) return [...codecs]
  const rtx = codecs.filter(c => c.mimeType.toLowerCase() === 'video/rtx')
  return [...vp8, ...rtx]
}

export function preferSfuVideoCodecs(transceivers: readonly (RTCRtpTransceiver | undefined)[]): void {
  let codecs: RTCRtpCodec[]
  try {
    codecs = sfuVideoCodecs(RTCRtpReceiver.getCapabilities?.('video')?.codecs ?? [])
  } catch {
    return
  }
  if (codecs.length === 0) return
  for (const transceiver of transceivers) {
    try { transceiver?.setCodecPreferences(codecs) } catch { /* not supported */ }
  }
}
