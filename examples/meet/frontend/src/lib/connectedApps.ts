import type { AppStatus, SignalingMessage } from '@/types'

export type ConnectedApps = ReadonlyMap<string, AppStatus>

export function reduceConnectedApps(prev: ConnectedApps, msg: SignalingMessage): ConnectedApps {
  switch (msg.type) {
    case 'room_status':
      return new Map((msg.apps ?? []).map(app => [app.id, app]))
    case 'app_attached':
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
