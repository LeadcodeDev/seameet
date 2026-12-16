import type { AppStatus, SignalingMessage } from '@/types'

export type ConnectedApps = ReadonlyMap<string, AppStatus>

export type IdClass = 'participant' | 'app'
export type IdClasses = ReadonlyMap<string, IdClass>

export function classifyIds(prev: IdClasses, msg: SignalingMessage): IdClasses {
  const seen: Array<[string, IdClass]> = []
  if (msg.type === 'room_status') {
    for (const p of msg.participants) seen.push([p.id, 'participant'])
    for (const app of msg.apps ?? []) seen.push([app.id, 'app'])
  } else if (msg.type === 'app_attached') {
    seen.push([msg.app.id, 'app'])
  }
  const fresh = seen.filter(([id]) => !prev.has(id))
  if (fresh.length === 0) return prev
  const next = new Map(prev)
  for (const [id, cls] of fresh) if (!next.has(id)) next.set(id, cls)
  return next
}

const isApp = (classes: IdClasses, id: string) => classes.get(id) === 'app'

export function reduceConnectedApps(prev: ConnectedApps, msg: SignalingMessage, classes: IdClasses): ConnectedApps {
  switch (msg.type) {
    case 'room_status':
      return new Map((msg.apps ?? []).filter(app => isApp(classes, app.id)).map(app => [app.id, app]))
    case 'app_attached':
      if (!isApp(classes, msg.app.id)) return prev
      return new Map(prev).set(msg.app.id, msg.app)
    case 'app_detached': {
      if (!prev.has(msg.app_id)) return prev
      const next = new Map(prev)
      next.delete(msg.app_id)
      return next
    }
    default:
      return prev
  }
}
