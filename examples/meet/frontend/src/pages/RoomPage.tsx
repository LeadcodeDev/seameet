import { useState, useCallback, useEffect } from 'react'
import { useParams, useLocation, Navigate, useNavigate } from 'react-router-dom'
import { CallProvider, useCall } from '@/context/CallContext'
import { ErrorBoundary } from '@/components/ErrorBoundary'
import { VideoGrid } from '@/components/VideoGrid'
import { ControlBar } from '@/components/ControlBar'
import { ChatPanel } from '@/components/ChatPanel'
import { RecordingBanner } from '@/components/RecordingBanner'
import { IdentityChangeBanner } from '@/components/IdentityChangeBanner'
import { AppKeyAccessBanner } from '@/components/AppKeyAccessBanner'
import { useRoomSession } from '@/hooks/useRoomSession'
import { getAuthToken } from '@/lib/auth'
import { lobbyPath } from '@/lib/roomCode'

function SessionExpired({ onRelogin }: { onRelogin: () => void }) {
  return (
    <div className="h-dvh flex items-center justify-center bg-background">
      <div className="max-w-md w-full p-6 rounded-lg border bg-card text-card-foreground space-y-4 text-center">
        <div className="text-lg font-medium text-destructive">
          Session expirée
        </div>
        <div className="text-sm text-muted-foreground">
          Votre jeton d'authentification a été refusé. Reconnectez-vous
          pour rejoindre la room.
        </div>
        <div className="flex gap-2 justify-center">
          <button
            data-testid="btn-relogin"
            className="px-4 py-2 rounded-md bg-primary text-primary-foreground hover:bg-primary/90"
            onClick={onRelogin}
          >
            Reconnexion
          </button>
        </div>
      </div>
    </div>
  )
}

function RoomContent({ onSessionExpired }: { onSessionExpired: () => void }) {
  const {
    chatMessages,
    sendChatMessage,
    participantId,
    mediaError,
    roomId,
    reconnecting,
    fatalError,
    recordingNotice,
    dismissRecordingNotice,
  } = useCall()
  const [chatOpen, setChatOpen] = useState(false)

  const toggleChat = useCallback(() => setChatOpen(prev => !prev), [])

  const sessionExpired = fatalError?.code === 401
  useEffect(() => {
    if (sessionExpired) onSessionExpired()
  }, [sessionExpired, onSessionExpired])

  if (sessionExpired) {
    return null
  }

  return (
    <div className="h-dvh flex flex-col">
      {/* Media error banner */}
      {mediaError && (
        <div className="bg-destructive/10 border-b border-destructive/20 px-4 py-2 text-sm text-destructive">
          Camera/microphone unavailable: {mediaError}
        </div>
      )}

      {/* Reconnect banner */}
      {reconnecting && (
        <div
          data-testid="reconnect-banner"
          className="bg-amber-500/10 border-b border-amber-500/30 px-4 py-2 text-sm text-amber-700 dark:text-amber-400 text-center"
        >
          Connexion perdue, tentative de reconnexion…
        </div>
      )}

      <RecordingBanner />

      <IdentityChangeBanner />

      <AppKeyAccessBanner />

      {recordingNotice && (
        <div
          data-testid="recording-notice"
          className="flex items-center justify-center gap-3 bg-amber-500/10 border-b border-amber-500/30 px-4 py-2 text-sm text-amber-700 dark:text-amber-400"
        >
          <span>{recordingNotice}</span>
          <button
            data-testid="btn-dismiss-recording-notice"
            type="button"
            aria-label="Dismiss"
            className="underline"
            onClick={dismissRecordingNotice}
          >
            Dismiss
          </button>
        </div>
      )}

      {/* Other fatal signalling errors (403 e2ee_required, etc.) */}
      {fatalError && fatalError.code !== 401 && (
        <div
          data-testid="fatal-error-banner"
          className="bg-destructive/10 border-b border-destructive/20 px-4 py-2 text-sm text-destructive text-center"
        >
          Erreur {fatalError.code} : {fatalError.message}
        </div>
      )}

      {/* Header */}
      <div className="flex items-center px-4 py-2">
        <span className="text-sm text-muted-foreground font-mono">{roomId}</span>
      </div>

      {/* Main content area */}
      <div className="flex-1 min-h-0 flex">
        {/* Video grid */}
        <div className="flex-1 min-h-0 p-2">
          <VideoGrid />
        </div>

        {/* Chat sidebar */}
        {chatOpen && (
          <ChatPanel
            messages={chatMessages}
            onSend={sendChatMessage}
            onClose={toggleChat}
            participantId={participantId}
          />
        )}
      </div>

      {/* Controls */}
      <ControlBar onToggleChat={toggleChat} chatOpen={chatOpen} />
    </div>
  )
}

function SessionGate({
  status,
  error,
  onRetry,
  onLeave,
}: {
  status: 'idle' | 'creating' | 'error'
  error: string | null
  onRetry: () => void
  onLeave: () => void
}) {
  return (
    <div className="h-dvh flex items-center justify-center bg-background">
      <div className="max-w-md w-full p-6 rounded-lg border bg-card text-card-foreground space-y-4 text-center">
        {status === 'creating' && (
          <>
            <div className="text-lg font-medium">Préparation de la room…</div>
            <div className="text-sm text-muted-foreground">
              Création de votre identité côté serveur.
            </div>
          </>
        )}
        {status === 'error' && (
          <>
            <div className="text-lg font-medium text-destructive">
              Impossible de rejoindre la room
            </div>
            <div className="text-sm text-muted-foreground">{error ?? 'Erreur inconnue'}</div>
            <div className="flex gap-2 justify-center">
              <button
                className="px-4 py-2 rounded-md bg-primary text-primary-foreground hover:bg-primary/90"
                onClick={onRetry}
              >
                Réessayer
              </button>
              <button
                className="px-4 py-2 rounded-md border hover:bg-accent"
                onClick={onLeave}
              >
                Retour
              </button>
            </div>
          </>
        )}
      </div>
    </div>
  )
}

export default function RoomPage() {
  const { code } = useParams<{ code: string }>()
  const location = useLocation()
  const navigate = useNavigate()
  const displayName = sessionStorage.getItem('seameet-display-name')

  const lobbyState = location.state as
    | { cameraOn?: boolean; micOn?: boolean; e2eeOn?: boolean }
    | null

  const [authToken, setAuthToken] = useState<string | null>(null)
  const [sessionExpired, setSessionExpired] = useState(false)
  const endSession = useCallback(() => setSessionExpired(true), [])
  useEffect(() => {
    let cancelled = false
    getAuthToken().then((t) => {
      if (!cancelled) setAuthToken(t)
    })
    return () => {
      cancelled = true
    }
  }, [])

  // Gate the REST POST on authToken being ready: we want the
  // Authorization header set on the very first request.
  const { session, status, error, retry } = useRoomSession(
    authToken !== null ? code : undefined,
    authToken !== null ? displayName ?? undefined : undefined,
    { authToken: authToken || undefined },
  )

  if (!code) {
    return <Navigate to="/" replace />
  }

  if (!displayName) {
    return <Navigate to={lobbyPath(code)} replace />
  }

  if (sessionExpired) {
    return <SessionExpired onRelogin={() => navigate(lobbyPath(code))} />
  }

  if (authToken === null || status !== 'ready' || !session) {
    return (
      <SessionGate
        status={status === 'ready' ? 'creating' : status}
        error={error}
        onRetry={retry}
        onLeave={() => navigate('/')}
      />
    )
  }

  return (
    <ErrorBoundary>
      <CallProvider
        participantId={session.participantId}
        authToken={authToken}
        displayName={displayName}
        roomId={code}
        initialAudioEnabled={lobbyState?.micOn}
        initialVideoEnabled={lobbyState?.cameraOn}
        initialE2EEEnabled={true}
      >
        <RoomContent onSessionExpired={endSession} />
      </CallProvider>
    </ErrorBoundary>
  )
}
