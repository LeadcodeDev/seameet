import { useCall } from '@/context/CallContext'

/**
 * Shown while a participant presents another identity key than the one first
 * seen in this call. Keys and media stay blocked for that participant until
 * the new identity is accepted here or in the E2EE panel.
 */
export function IdentityChangeBanner() {
  const { e2eeIdentityChanges, remotePeers, connectedApps, acceptPeerIdentity } = useCall()
  const changes = [...e2eeIdentityChanges.entries()].filter(([id]) => !connectedApps.has(id))
  if (changes.length === 0) return null

  return (
    <div
      data-testid="identity-change-banner"
      role="alert"
      className="bg-destructive/10 border-b border-destructive/20 px-4 py-2 text-sm text-destructive space-y-1"
    >
      {changes.map(([peerId, change]) => {
        const name = remotePeers.get(peerId)?.displayName ?? peerId.slice(0, 8)
        return (
          <div
            key={peerId}
            data-testid="identity-change-notice"
            data-peer={peerId}
            className="flex flex-wrap items-center justify-center gap-x-3 gap-y-1 text-center"
          >
            <span>
              {change.rejoined
                ? `${name} came back with a new identity key, as happens after a page reload.`
                : `${name} now presents a different identity key.`}
              {' '}Audio and video with them are paused until you accept it. If this is unexpected, compare safety
              numbers in the E2EE panel first.
            </span>
            <button
              data-testid="btn-accept-identity-banner"
              type="button"
              className="underline"
              onClick={() => acceptPeerIdentity(peerId)}
            >
              Accept new identity
            </button>
          </div>
        )
      })}
    </div>
  )
}
