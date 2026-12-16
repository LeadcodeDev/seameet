export function pausedVideoIds(peerIds: readonly string[], visible: ReadonlySet<string>): string[] {
  return peerIds.filter(id => !visible.has(id)).sort()
}

export function sameIds(a: readonly string[], b: readonly string[]): boolean {
  if (a.length !== b.length) return false
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false
  return true
}

export class VideoSubscriptionTracker {
  private last: string[] | null = null

  next(paused: string[]): string[] | null {
    if (this.last !== null && sameIds(this.last, paused)) return null
    this.last = paused
    return paused
  }

  reset(): void {
    this.last = null
  }
}
