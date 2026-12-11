import { useEffect, useRef, useState, type ComponentProps } from 'react'
import type RemoteAgentWorkspace from './RemoteAgentWorkspace'
import { nativeBridge } from '../bridge/nativeBridge'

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
    }
    window.addEventListener('message', receive)
    setPhase('opening')
    setShowFrame(true)
    return () => { clearTimeout(timer); window.removeEventListener('message', receive) }
  }, [url, attempt])

  return <dialog ref={dialog} aria-label="Agents workspace" className="fixed inset-0 m-0 h-full max-h-none w-full max-w-none border-0 bg-ink p-0 text-fg open:flex open:flex-col" onCancel={event => { event.preventDefault(); onClose() }}>
    <header data-tauri-drag-region className="flex min-h-11 shrink-0 items-center gap-3 px-3 text-sm">
      <button autoFocus type="button" className="rounded-lg px-2 py-1.5 hover:bg-white/10" onClick={session ? () => onOpenTerminal(session) : onClose}>← {session ? session.name : 'Terminals'}</button>
      <span data-tauri-drag-region className="min-w-0 flex-1 truncate text-dim">Agents</span>
      <button type="button" aria-label="Minimize" className="px-2 py-1" onClick={() => void nativeBridge.windowMinimize()}>−</button>
      <button type="button" aria-label="Maximize or restore" className="px-2 py-1" onClick={() => void nativeBridge.windowToggleMaximize()}>□</button>
      <button type="button" aria-label="Close window" className="px-2 py-1" onClick={() => void nativeBridge.windowClose()}>×</button>
    </header>
    {phase === 'opening' && <p role="status" className="px-5 text-sm text-dim">Opening Agents…</p>}
    {phase === 'failed' && <div role="alert" className="m-auto px-5 text-sm">The bundled Agents workspace could not open. <button className="underline" onClick={() => setAttempt(n => n + 1)}>Retry</button></div>}
    {showFrame && <iframe key={attempt} ref={frame} src={session ? `${url}?session=${encodeURIComponent(session.id)}` : url} title="Still Agents" sandbox="allow-scripts allow-same-origin allow-forms allow-downloads" allow="local-network-access 'src'; local-network 'src'; loopback-network 'src'" referrerPolicy="no-referrer" className="block min-h-0 w-full flex-1 border-0" />}
  </dialog>
}
