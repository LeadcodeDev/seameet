import { useState, useRef, useEffect } from 'react'
import { useCall } from '@/context/CallContext'
import { Eye, Shield, ShieldCheck, ShieldAlert, X, Check, AlertTriangle } from 'lucide-react'

type IndicatorState = 'warning' | 'apps' | 'pending' | 'unverified' | 'verified'

const INDICATOR_STYLE: Record<IndicatorState, string> = {
  warning: 'bg-red-500/20 text-red-400 hover:bg-red-500/30',
  apps: 'bg-amber-500/20 text-amber-400 hover:bg-amber-500/30',
  pending: 'bg-orange-500/20 text-orange-400 hover:bg-orange-500/30',
  unverified: 'bg-zinc-700/50 text-zinc-200 hover:bg-zinc-700',
  verified: 'bg-green-500/20 text-green-400 hover:bg-green-500/30',
}

const INDICATOR_TITLE: Record<IndicatorState, string> = {
  warning: 'An identity key or a verified safety number has changed',
  apps: 'Encrypted — a server application holds your keys',
  pending: 'E2EE active — some participants not yet secured',
  unverified: 'End-to-end encrypted — participants not verified',
  verified: 'End-to-end encrypted — all participants verified',
}

export function SafetyNumberPanel() {
  const {
    e2eeEnabled,
    e2eePeerStates,
    e2eeSafetyNumbers,
    remotePeers,
    verificationStatus,
    markPeerVerified,
    clearPeerVerification,
    connectedApps,
    e2eeIdentityFingerprints,
    e2eeIdentityChanges,
    acceptPeerIdentity,
    appKeyAccess,
    allowAppKeys,
    refuseAppKeys,
  } = useCall()
  const [open, setOpen] = useState(false)
  const panelRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!open) return
    function handleClick(e: MouseEvent) {
      if (panelRef.current && !panelRef.current.contains(e.target as Node)) {
        setOpen(false)
      }
    }
    document.addEventListener('mousedown', handleClick)
    return () => document.removeEventListener('mousedown', handleClick)
  }, [open])

  if (!e2eeEnabled) return null

  const allReady = e2eePeerStates.size > 0 && [...e2eePeerStates.values()].every(s => s.ready)
  const allVerified = allReady && [...e2eePeerStates.keys()].every(id => verificationStatus(id) === 'verified')
  // A participant that came back with another identity has no safety number
  // until that identity is accepted, and must still be listed.
  const participantIds = [...new Set([...e2eeSafetyNumbers.keys(), ...e2eeIdentityChanges.keys()])]
    .filter(id => !connectedApps.has(id))
  const apps = [...connectedApps.values()].map(app => ({ app, access: appKeyAccess(app.id) }))
  const appsWithKeys = apps.filter(({ access }) => access === 'accepted').map(({ app }) => app.name)
  const hasWarning = e2eeIdentityChanges.size > 0
    || [...e2eeSafetyNumbers.keys()].some(id => verificationStatus(id) === 'changed')
    || apps.some(({ access }) => access === 'mismatch')
  const state: IndicatorState = hasWarning ? 'warning'
    : appsWithKeys.length > 0 ? 'apps'
    : !allReady ? 'pending'
    : allVerified ? 'verified'
    : 'unverified'

  return (
    <div className="relative">
      <button
        data-testid="e2ee-indicator"
        data-state={state}
        onClick={() => setOpen(!open)}
        className={`flex items-center justify-center h-12 w-12 rounded-full transition-colors ${INDICATOR_STYLE[state]}`}
        title={INDICATOR_TITLE[state]}
      >
        {state === 'warning' ? (
          <AlertTriangle className="h-5 w-5" />
        ) : state === 'apps' ? (
          <Eye className="h-5 w-5" />
        ) : state === 'pending' ? (
          <ShieldAlert className="h-5 w-5" />
        ) : state === 'verified' ? (
          <ShieldCheck className="h-5 w-5" />
        ) : (
          <Shield className="h-5 w-5" />
        )}
      </button>

      {open && (
        <div
          ref={panelRef}
          className="absolute bottom-full mb-2 left-1/2 -translate-x-1/2 w-80 bg-zinc-900 border border-zinc-700 rounded-lg shadow-xl z-50"
        >
          <div className="flex items-center justify-between px-4 py-3 border-b border-zinc-700">
            <h3 className="text-sm font-medium text-zinc-100">E2EE Security</h3>
            <button onClick={() => setOpen(false)} className="text-zinc-400 hover:text-zinc-200">
              <X className="h-4 w-4" />
            </button>
          </div>

          <div className="px-4 py-3 space-y-3 max-h-80 overflow-y-auto">
            <div data-testid="e2ee-summary" className="flex items-start gap-2 text-xs text-zinc-400">
              {!allReady ? (
                <>
                  <ShieldAlert className="h-3.5 w-3.5 shrink-0 text-orange-400" />
                  <span>Some participants not yet secured</span>
                </>
              ) : allVerified && appsWithKeys.length === 0 ? (
                <>
                  <ShieldCheck className="h-3.5 w-3.5 shrink-0 text-green-400" />
                  <span>All participants verified and secured with AES-256-GCM</span>
                </>
              ) : allVerified ? (
                <>
                  <Shield className="h-3.5 w-3.5 shrink-0 text-zinc-300" />
                  <span>All participants verified, encrypted with AES-256-GCM</span>
                </>
              ) : (
                <>
                  <Shield className="h-3.5 w-3.5 shrink-0 text-zinc-300" />
                  <span>
                    Encrypted with AES-256-GCM, participants not verified. Until safety numbers are compared, a
                    malicious server could still read the call.
                  </span>
                </>
              )}
            </div>

            {appsWithKeys.length > 0 && (
              <div data-testid="e2ee-apps-summary" className="flex items-start gap-2 text-xs text-amber-400">
                <Eye className="h-3.5 w-3.5 shrink-0" />
                <span>
                  A server application holds your keys and can decrypt your audio and video: {appsWithKeys.join(', ')}
                </span>
              </div>
            )}

            {participantIds.length > 0 && (
              <div className="space-y-2">
                <p className="text-xs text-zinc-500">
                  Verify safety numbers with each participant out-of-band to confirm identity.
                </p>
                {participantIds.map(peerId => {
                  const number = e2eeSafetyNumbers.get(peerId)
                  const identityChange = e2eeIdentityChanges.get(peerId)
                  const peer = remotePeers.get(peerId)
                  const displayName = peer?.displayName ?? peerId.slice(0, 8)
                  const isReady = e2eePeerStates.get(peerId)?.ready ?? false
                  const status = verificationStatus(peerId)
                  return (
                    <div
                      key={peerId}
                      data-testid="safety-entry"
                      data-peer={peerId}
                      data-verification={status}
                      className={`bg-zinc-800 rounded-md p-2.5 ${
                        status === 'changed' || identityChange ? 'ring-1 ring-red-500/60' : ''
                      }`}
                    >
                      <div className="flex items-center gap-2 mb-1.5">
                        <div className={`w-2 h-2 rounded-full ${isReady ? 'bg-green-400' : 'bg-orange-400'}`} />
                        <span className="text-xs font-medium text-zinc-200">{displayName}</span>
                        {status === 'verified' && (
                          <span
                            data-testid="verified-badge"
                            className="ml-auto inline-flex items-center gap-1 text-[10px] text-green-400"
                          >
                            <ShieldCheck className="h-3 w-3" />
                            Verified
                          </span>
                        )}
                        {status === 'changed' && (
                          <span
                            data-testid="changed-badge"
                            className="ml-auto inline-flex items-center gap-1 text-[10px] text-red-400"
                          >
                            <AlertTriangle className="h-3 w-3" />
                            Changed
                          </span>
                        )}
                        {identityChange && status !== 'changed' && (
                          <span
                            data-testid="identity-changed-badge"
                            className="ml-auto inline-flex items-center gap-1 text-[10px] text-red-400"
                          >
                            <AlertTriangle className="h-3 w-3" />
                            New identity
                          </span>
                        )}
                      </div>
                      {number && (
                        <p className="font-mono text-[11px] leading-relaxed text-zinc-400 select-all break-all">
                          {number}
                        </p>
                      )}
                      {identityChange && (
                        <div data-testid="identity-change" className="mt-2 space-y-1.5">
                          <p className="text-[11px] text-red-400">
                            {identityChange.rejoined
                              ? 'This participant came back with a different identity key, as happens after a page reload.'
                              : 'This participant now presents a different identity key.'}
                            {' '}It can also mean someone is intercepting the call. Nothing is sent to the new key and
                            their media stays hidden until you accept it.
                          </p>
                          {identityChange.safetyNumber && (
                            <>
                              <p className="text-[10px] uppercase text-zinc-500">New safety number</p>
                              <p
                                data-testid="new-safety-number"
                                className="font-mono text-[11px] leading-relaxed text-zinc-400 select-all break-all"
                              >
                                {identityChange.safetyNumber}
                              </p>
                            </>
                          )}
                          <button
                            data-testid="btn-accept-identity"
                            onClick={() => acceptPeerIdentity(peerId)}
                            className="text-[11px] px-2 py-1 rounded bg-red-600/80 text-white hover:bg-red-600"
                          >
                            Accept new identity
                          </button>
                        </div>
                      )}
                      {status === 'changed' && (
                        <p className="mt-2 text-[11px] text-red-400">
                          The safety number changed since you verified it. Re-confirm out-of-band before trusting again.
                        </p>
                      )}
                      <div className="mt-2 flex gap-2">
                        {status === 'verified' || status === 'changed' ? (
                          <button
                            data-testid="btn-unverify"
                            onClick={() => clearPeerVerification(peerId)}
                            className="text-[11px] px-2 py-1 rounded bg-zinc-700 text-zinc-200 hover:bg-zinc-600"
                          >
                            Clear verification
                          </button>
                        ) : null}
                        {status !== 'verified' && isReady && !identityChange && (
                          <button
                            data-testid="btn-verify"
                            onClick={() => markPeerVerified(peerId)}
                            className="text-[11px] px-2 py-1 rounded bg-green-600/80 text-white hover:bg-green-600 inline-flex items-center gap-1"
                          >
                            <Check className="h-3 w-3" />
                            {status === 'changed' ? 'Re-verify' : 'Mark as verified'}
                          </button>
                        )}
                      </div>
                    </div>
                  )
                })}
              </div>
            )}

            {connectedApps.size > 0 && (
              <div className="space-y-2">
                <h4 className="text-xs font-medium text-zinc-300">Applications</h4>
                {apps.map(({ app, access }) => {
                  const identityChange = e2eeIdentityChanges.get(app.id)
                  return (
                    <div
                      key={app.id}
                      data-testid="app-safety-entry"
                      data-app={app.id}
                      data-access={access}
                      className={`bg-zinc-800 rounded-md p-2.5 ${
                        identityChange || access === 'mismatch' ? 'ring-1 ring-red-500/60' : ''
                      }`}
                    >
                      <span className="text-xs font-medium text-zinc-200">{app.name}</span>
                      <p className="text-[11px] text-zinc-400">{app.purpose}</p>
                      <p className="font-mono text-[11px] leading-relaxed text-zinc-400 select-all break-all">
                        {e2eeIdentityFingerprints.get(app.id) ?? 'Waiting for the application key…'}
                      </p>
                      <p
                        data-testid="app-access"
                        className={`mt-1.5 text-[11px] ${
                          access === 'mismatch' ? 'text-red-400' : access === 'accepted' ? 'text-amber-400' : 'text-zinc-400'
                        }`}
                      >
                        {access === 'accepted' && 'Holds your keys: it can decrypt your audio and video.'}
                        {access === 'refused' && 'Refused: it receives no key and cannot decrypt you.'}
                        {access === 'mismatch'
                          && 'Its fingerprint is not the one configured for this deployment. No key is sent to it.'}
                        {(access === 'pending' || access === 'waiting') && 'Asks for your keys. Nothing is sent until you allow it.'}
                      </p>
                      {access !== 'mismatch' && (
                        <div className="mt-2 flex gap-2">
                          {access !== 'accepted' && (
                            <button
                              data-testid="btn-app-allow"
                              disabled={access === 'waiting'}
                              onClick={() => allowAppKeys(app.id)}
                              className="text-[11px] px-2 py-1 rounded bg-zinc-700 text-zinc-200 hover:bg-zinc-600 disabled:opacity-50"
                            >
                              Allow
                            </button>
                          )}
                          {access !== 'refused' && (
                            <button
                              data-testid="btn-app-refuse"
                              onClick={() => refuseAppKeys(app.id)}
                              className="text-[11px] px-2 py-1 rounded bg-zinc-700 text-zinc-200 hover:bg-zinc-600"
                            >
                              {access === 'accepted' ? 'Stop sharing' : 'Refuse'}
                            </button>
                          )}
                        </div>
                      )}
                      {identityChange && (
                        <div data-testid="identity-change" className="mt-2 space-y-1.5">
                          <p className="text-[11px] text-red-400">
                            This application now presents a different identity key. Nothing is sent to the new key
                            until you accept it.
                          </p>
                          <p className="text-[10px] uppercase text-zinc-500">New fingerprint</p>
                          <p className="font-mono text-[11px] leading-relaxed text-zinc-400 select-all break-all">
                            {identityChange.fingerprint}
                          </p>
                          <button
                            data-testid="btn-accept-identity"
                            onClick={() => acceptPeerIdentity(app.id)}
                            className="text-[11px] px-2 py-1 rounded bg-red-600/80 text-white hover:bg-red-600"
                          >
                            Accept new identity
                          </button>
                        </div>
                      )}
                    </div>
                  )
                })}
              </div>
            )}

            {participantIds.length === 0 && connectedApps.size === 0 && (
              <p className="text-xs text-zinc-500 italic">
                Waiting for key exchange to complete...
              </p>
            )}
          </div>
        </div>
      )}
    </div>
  )
}
