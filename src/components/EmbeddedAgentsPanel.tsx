import { useEffect, useRef, useState, type ComponentProps } from 'react'
import type RemoteAgentWorkspace from './RemoteAgentWorkspace'
import WorkspaceBar from '../workspace/WorkspaceBar'
import { nativeBridge } from '../bridge/nativeBridge'
import { useWorkspaceLighting } from '../workspace/lighting'

type Props = ComponentProps<typeof RemoteAgentWorkspace>

// Wry maps custom protocols to virtual HTTP hosts on WebView2. Both URLs are
// private, bundled assets on a different origin from the terminal shell.
function panelUrl() {
  return /Windows/i.test(navigator.userAgent)
    ? 'http://still-agents.localhost/'
    : 'still-agents://localhost/'
}

export default function EmbeddedAgentsPanel({ session, onClose, onOpenTerminal }: Props) {
  const dialog = useRef<HTMLDialogElement>(null)
  const frame = useRef<HTMLIFrameElement>(null)
  const [attempt, setAttempt] = useState(0)
  const [phase, setPhase] = useState<'opening' | 'ready' | 'failed'>('opening')
  const [showFrame, setShowFrame] = useState(false)
  const url = panelUrl()
  const lighting = useWorkspaceLighting()
  const send = (action: 'commands' | 'settings' | 'new-thread') => {
    frame.current?.focus()
    // WebKit's custom scheme can have an opaque origin. Only send fixed UI intents.
    frame.current?.contentWindow?.postMessage(`still-host:${action}`, url.startsWith('http:') ? url.slice(0, -1) : '*')
  }
  const params = new URLSearchParams({ lighting: String(lighting) })
  if (nativeBridge.localAgents) params.set('local', '1')
  if (session) params.set('session', session.id)
  const closeRef = useRef(onClose)
  closeRef.current = onClose

  useEffect(() => {
    const surface = dialog.current
    const previous = document.activeElement
    surface?.showModal()
    return () => {
      surface?.close()
      if (previous instanceof HTMLElement && previous.isConnected) previous.focus({ preventScroll: true })
    }
  }, [])

  useEffect(() => {
    const timer = window.setTimeout(() => { setPhase('failed'); setShowFrame(false) }, 30000)
    const receive = (event: MessageEvent) => {
      if (!frame.current || event.source !== frame.current.contentWindow) return
      // WebKit may serialize a registered custom scheme as an opaque origin.
      const origin = url.slice(0, -1)
      if (event.origin !== origin && !(origin.startsWith('still-agents:') && event.origin === 'null')) return
      if (event.data === 'still-agents:ready') {
        clearTimeout(timer)
        setPhase('ready')
        frame.current.focus()
      } else if (event.data === 'still-agents:return') closeRef.current()
      else if (event.origin === 'http://still-agents.localhost' && nativeBridge.localAgents &&
        (event.data === 'still-agents:pair-local' || event.data === 'still-agents:resume-local')) {
        // Reply only over the requesting document's private channel. Never put
        // pairing credentials into frame URLs, window broadcasts or logs.
        const port = event.ports[0]
        if (!port) return
        void nativeBridge.localAgents(event.data === 'still-agents:pair-local').then(
          link => port.postMessage({ ok: true, link }),
          () => port.postMessage({ ok: false }),
        ).finally(() => port.close())
      }
    }
    window.addEventListener('message', receive)
    setPhase('opening')
    setShowFrame(true)
    return () => { clearTimeout(timer); window.removeEventListener('message', receive) }
  }, [url, attempt])

  return <dialog ref={dialog} aria-label="Agents workspace" className="fixed inset-0 m-0 h-full max-h-none w-full max-w-none border-0 bg-ink p-0 text-fg open:flex open:flex-col" onCancel={event => { event.preventDefault(); onClose() }}>
    <WorkspaceBar active="agents" onSwitch={onClose} disabled={phase !== 'ready'}
      returnSession={session ? { name: session.name, open: () => onOpenTerminal(session) } : undefined}
      onPalette={() => send('commands')} onSettings={() => send('settings')} onNew={() => send('new-thread')} />
    {phase === 'opening' && <p role="status" className="px-5 text-sm text-dim">Opening Agents…</p>}
    {phase === 'failed' && <div role="alert" className="m-auto px-5 text-sm">The bundled Agents workspace could not open. <button className="underline" onClick={() => setAttempt(n => n + 1)}>Retry</button></div>}
    {showFrame && <iframe key={attempt} ref={frame} src={`${url}?${params}`} title="Still Agents" sandbox="allow-scripts allow-same-origin allow-forms allow-downloads" allow="local-network-access 'src'; local-network 'src'; loopback-network 'src'" referrerPolicy="no-referrer" className="block min-h-0 w-full flex-1 border-0" />}
  </dialog>
}
