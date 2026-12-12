import { useCall } from '@/context/CallContext'
import { Button } from '@/components/ui/button'

/**
 * Consent step for server apps (a recorder, a transcriber) that ask for the
 * participant's E2EE keys, and a standing notice while one of them holds them.
 * Refusing leaves the call untouched: the app simply cannot decrypt this
 * participant.
 */
export function AppKeyAccessBanner() {
  const {
    e2eeEnabled,
    connectedApps,
    appKeyAccess,
    appFingerprintExpected,
    e2eeIdentityFingerprints,
    allowAppKeys,
    refuseAppKeys,
  } = useCall()

  if (!e2eeEnabled) return null
  const apps = [...connectedApps.values()]
    .map(app => ({ app, status: appKeyAccess(app.id), fingerprint: e2eeIdentityFingerprints.get(app.id) }))
    .filter(({ status }) => status !== 'refused')
  if (apps.length === 0) return null

  return (
    <div data-testid="app-key-access-banner">
      {apps.map(({ app, status, fingerprint }) => {
        if (status === 'accepted') {
          return (
            <div
              key={app.id}
              data-testid="app-key-notice"
              data-app={app.id}
              data-status={status}
              role="status"
              className="bg-amber-500/10 border-b border-amber-500/30 px-4 py-2 text-sm text-amber-700 dark:text-amber-400 text-center"
            >
              {app.name} ({app.purpose}) holds your encryption keys and can decrypt your audio and video.
            </div>
          )
        }
        if (status === 'mismatch') {
          return (
            <div
              key={app.id}
              data-testid="app-key-notice"
              data-app={app.id}
              data-status={status}
              role="alert"
              className="bg-destructive/10 border-b border-destructive/20 px-4 py-2 text-sm text-destructive text-center"
            >
              {app.name} presents a fingerprint that is not the one configured for this deployment. Your encryption
              keys are not sent to it.
              <span className="block font-mono text-xs break-all">{fingerprint}</span>
            </div>
          )
        }
        return (
          <div
            key={app.id}
            data-testid="app-key-request"
            data-app={app.id}
            data-status={status}
            role="alert"
            className="bg-amber-500/10 border-b border-amber-500/30 px-4 py-3 text-sm text-amber-700 dark:text-amber-400 text-center space-y-1"
          >
            <p>
              <span className="font-medium">{app.name}</span> — {app.purpose}
            </p>
            <p>
              This server application asks for your encryption keys. If you allow it, it can decrypt your audio and
              video. If you refuse, you stay in the call and it receives nothing.
            </p>
            <p className="text-xs">
              Fingerprint:{' '}
              <span data-testid="app-key-fingerprint" className="font-mono break-all">
                {fingerprint ?? 'waiting for the application key…'}
              </span>
            </p>
            {fingerprint && (
              <p className="text-xs">
                {appFingerprintExpected
                  ? 'It matches the fingerprint configured for this deployment.'
                  : 'No fingerprint is configured for this deployment: compare it with the one your operator published.'}
              </p>
            )}
            <div className="flex justify-center gap-2 pt-1">
              <Button
                data-testid="btn-app-allow"
                size="sm"
                disabled={status === 'waiting'}
                onClick={() => allowAppKeys(app.id)}
              >
                Allow
              </Button>
              <Button data-testid="btn-app-refuse" size="sm" variant="outline" onClick={() => refuseAppKeys(app.id)}>
                Refuse
              </Button>
            </div>
          </div>
        )
      })}
    </div>
  )
}
