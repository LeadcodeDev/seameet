import { useState, useRef, useEffect } from 'react'
import { useCall } from '@/context/CallContext'
import { Plug, X } from 'lucide-react'

export function ConnectedAppsPanel() {
  const { connectedApps, e2eeEnabled, e2eeIdentityFingerprints } = useCall()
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

  if (connectedApps.size === 0) return null

  return (
    <div ref={panelRef} className="relative">
      <button
        data-testid="connected-apps-button"
        onClick={() => setOpen(!open)}
        className="flex items-center justify-center gap-1 h-12 px-4 rounded-full bg-zinc-700/50 text-zinc-200 hover:bg-zinc-700 transition-colors"
        title="Connected applications"
        aria-label="Connected applications"
      >
        <Plug className="h-5 w-5" />
        <span className="text-sm">{connectedApps.size}</span>
      </button>

      {open && (
        <div
          data-testid="connected-apps"
          className="absolute bottom-full mb-2 left-1/2 -translate-x-1/2 w-80 bg-zinc-900 border border-zinc-700 rounded-lg shadow-xl z-50"
        >
          <div className="flex items-center justify-between px-4 py-3 border-b border-zinc-700">
            <h3 className="text-sm font-medium text-zinc-100">Connected applications</h3>
            <button
              onClick={() => setOpen(false)}
              aria-label="Close connected applications"
              className="text-zinc-400 hover:text-zinc-200"
            >
              <X className="h-4 w-4" />
            </button>
          </div>
          <div className="px-4 py-3 space-y-2 max-h-80 overflow-y-auto">
            {[...connectedApps.values()].map(app => {
              const fingerprint = e2eeIdentityFingerprints.get(app.id)
              return (
                <div
                  key={app.id}
                  data-testid="connected-app"
                  data-app={app.id}
                  className="bg-zinc-800 rounded-md p-2.5"
                >
                  <p className="text-xs font-medium text-zinc-200">{app.name}</p>
                  <p className="text-[11px] text-zinc-400">{app.purpose}</p>
                  {e2eeEnabled && (
                    <div className="mt-1.5">
                      <p className="text-[10px] uppercase text-zinc-500">Fingerprint</p>
                      {fingerprint ? (
                        <p
                          data-testid="app-fingerprint"
                          className="font-mono text-[11px] leading-relaxed text-zinc-400 select-all break-all"
                        >
                          {fingerprint}
                        </p>
                      ) : (
                        <p className="text-[11px] text-zinc-500 italic">Waiting for the application key…</p>
                      )}
                    </div>
                  )}
                </div>
              )
            })}
          </div>
        </div>
      )}
    </div>
  )
}
