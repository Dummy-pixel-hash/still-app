import { nativeBridge } from "../bridge/nativeBridge"

/** First-run / no-sessions panel: one primary action. */
export default function EmptyState({ hasProjects, onNewSession }: { hasProjects: boolean; onNewSession: () => void }) {
  const localAvailable = Boolean(nativeBridge.localTerminal)
  return (
    <section className="mt-10 px-5 py-12 text-center">
      <p className="text-[13px] text-dim">
        {hasProjects ? "Workspace is empty" : "Welcome to Still"}
      </p>
      <p className="mt-2 font-serif text-3xl text-fg">{hasProjects ? "No sessions yet" : localAvailable ? "Open your first terminal" : "Connect your first server"}</p>
      <p className="mx-auto mt-2 max-w-md text-[13px] leading-relaxed text-dim">
        {localAvailable ? "Open a shell on this PC or connect to a remote server over SSH." : "Each card is a persistent tmux session. Close it, come back later, and reattach."}
      </p>
      <button type="button" onClick={onNewSession} className="mt-5 rounded-lg bg-[#eeebee] px-5 py-2 text-[13px] font-medium text-[#17171a] transition-colors hover:bg-white">
        New Session
      </button>
    </section>
  )
}
