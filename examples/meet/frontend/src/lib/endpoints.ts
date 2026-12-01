type PageLocation = Pick<Location, 'protocol' | 'hostname'>

/** Signaling URL on port 3001, `wss://` when the page is served over HTTPS. */
export function defaultWsUrl(location: PageLocation): string {
  const scheme = location.protocol === 'https:' ? 'wss' : 'ws'
  return `${scheme}://${location.hostname}:3001`
}

/** HTTP API URL on port 3002, `https://` when the page is served over HTTPS. */
export function defaultHttpUrl(location: PageLocation): string {
  const scheme = location.protocol === 'https:' ? 'https' : 'http'
  return `${scheme}://${location.hostname}:3002`
}
