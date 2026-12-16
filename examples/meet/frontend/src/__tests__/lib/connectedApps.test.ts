import { describe, it, expect } from 'vitest'
import { classifyIds, reduceConnectedApps, type ConnectedApps, type IdClasses } from '@/lib/connectedApps'
import type { SignalingMessage } from '@/types'

const app = (id: string) => ({ id, name: `name-${id}`, purpose: 'notes' })
const participant = (id: string) => ({ id, audio_muted: false, video_muted: false, screen_sharing: false, e2ee: true }) as any

function apply(prev: ConnectedApps, classes: IdClasses, msg: SignalingMessage) {
  const next = classifyIds(classes, msg)
  return { apps: reduceConnectedApps(prev, msg, next), classes: next }
}

describe('reduceConnectedApps', () => {
  it('room_status replaces the app list', () => {
    const prev: ConnectedApps = new Map([['old', app('old')]])
    const { apps } = apply(prev, new Map(), {
      type: 'room_status', room_id: 'r', participants: [], apps: [app('a'), app('b')],
    })
    expect([...apps.keys()]).toEqual(['a', 'b'])
  })

  it('room_status without apps clears it', () => {
    const prev: ConnectedApps = new Map([['old', app('old')]])
    const { apps } = apply(prev, new Map(), { type: 'room_status', room_id: 'r', participants: [] })
    expect(apps.size).toBe(0)
  })

  it('app_attached adds and app_detached removes', () => {
    const added = apply(new Map(), new Map(), { type: 'app_attached', room_id: 'r', app: app('a') })
    expect(added.apps.get('a')).toEqual(app('a'))
    const removed = apply(added.apps, added.classes, { type: 'app_detached', room_id: 'r', app_id: 'a' })
    expect(removed.apps.size).toBe(0)
  })

  it('unrelated messages return the same map instance', () => {
    const prev: ConnectedApps = new Map([['a', app('a')]])
    expect(reduceConnectedApps(prev, { type: 'mute_audio', from: 'x', room_id: 'r' }, new Map())).toBe(prev)
  })

  it('an id first seen as a participant never becomes an app', () => {
    const status = apply(new Map(), new Map(), {
      type: 'room_status', room_id: 'r', participants: [participant('p1')],
    } as SignalingMessage)
    const attached = apply(status.apps, status.classes, { type: 'app_attached', room_id: 'r', app: app('p1') })
    expect(attached.apps.has('p1')).toBe(false)
    const listed = apply(attached.apps, attached.classes, {
      type: 'room_status', room_id: 'r', participants: [participant('p1')], apps: [app('p1')],
    } as SignalingMessage)
    expect(listed.apps.has('p1')).toBe(false)
    expect(listed.classes.get('p1')).toBe('participant')
  })

  it('an id first seen as an app keeps that class', () => {
    const attached = apply(new Map(), new Map(), { type: 'app_attached', room_id: 'r', app: app('a1') })
    const status = apply(attached.apps, attached.classes, {
      type: 'room_status', room_id: 'r', participants: [participant('a1')], apps: [app('a1')],
    } as SignalingMessage)
    expect(status.classes.get('a1')).toBe('app')
    expect(status.apps.has('a1')).toBe(true)
  })
})
