function isStringList(value: unknown): value is string[] {
  return Array.isArray(value) && value.every(v => typeof v === 'string')
}

function toIceServer(entry: unknown): RTCIceServer {
  if (typeof entry !== 'object' || entry === null) throw new Error('VITE_ICE_SERVERS: entry is not an object')
  const { urls, username, credential } = entry as Record<string, unknown>
  if (typeof urls !== 'string' && !isStringList(urls)) throw new Error('VITE_ICE_SERVERS: invalid urls')
  if (username !== undefined && typeof username !== 'string') throw new Error('VITE_ICE_SERVERS: invalid username')
  if (credential !== undefined && typeof credential !== 'string') throw new Error('VITE_ICE_SERVERS: invalid credential')
  const server: RTCIceServer = { urls }
  if (username !== undefined) server.username = username
  if (credential !== undefined) server.credential = credential
  return server
}

export function parseIceServers(raw: string | undefined): RTCIceServer[] {
  if (raw === undefined || raw.trim() === '') return []
  const parsed: unknown = JSON.parse(raw)
  if (!Array.isArray(parsed)) throw new Error('VITE_ICE_SERVERS: not an array')
  return parsed.map(toIceServer)
}
