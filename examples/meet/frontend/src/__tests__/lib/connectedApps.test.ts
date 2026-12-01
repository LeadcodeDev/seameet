import { describe, it, expect } from 'vitest'
import { reduceConnectedApps, type ConnectedApps } from '@/lib/connectedApps'

const app = (id: string) => ({ id, name: `name-${id}`, purpose: 'notes' })

describe('reduceConnectedApps', () => {
  it('room_status replaces the app list', () => {
    const prev: ConnectedApps = new Map([['old', app('old')]])
    const next = reduceConnectedApps(prev, {
      type: 'room_status', room_id: 'r', participants: [], apps: [app('a'), app('b')],
    })
    expect([...next.keys()]).toEqual(['a', 'b'])
  })

  it('room_status without apps clears it', () => {
    const prev: ConnectedApps = new Map([['old', app('old')]])
    const next = reduceConnectedApps(prev, { type: 'room_status', room_id: 'r', participants: [] })
    expect(next.size).toBe(0)
  })

  it('app_attached adds and app_detached removes', () => {
    const added = reduceConnectedApps(new Map(), { type: 'app_attached', room_id: 'r', app: app('a') })
    expect(added.get('a')).toEqual(app('a'))
    const removed = reduceConnectedApps(added, { type: 'app_detached', room_id: 'r', app_id: 'a' })
    expect(removed.size).toBe(0)
  })

  it('unrelated messages return the same map instance', () => {
    const prev: ConnectedApps = new Map([['a', app('a')]])
    expect(reduceConnectedApps(prev, { type: 'mute_audio', from: 'x', room_id: 'r' })).toBe(prev)
  })
})
