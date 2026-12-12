import WindowNav from "../components/WindowNav"
import WorkspaceIcon from "./WorkspaceIcon"

type Props = {
  active: "terminals" | "agents"
  onSwitch: () => void
  onPalette: () => void
  onSettings: () => void
  onNew: () => void
  disabled?: boolean
  returnSession?: { name: string; open: () => void }
}

export default function WorkspaceBar({ active, onSwitch, onPalette, onSettings, onNew, disabled, returnSession }: Props) {
  const agents = active === "agents"
  const action = agents ? "New thread" : "New Session"
  return (
    <header className="workspace-bar" data-tauri-drag-region>
      <div className="workspace-mark" data-tauri-drag-region>Still</div>
      <nav aria-label="Workspace">
        {(["terminals", "agents"] as const).map(key => (
          <button key={key} type="button" aria-pressed={active === key}
            aria-keyshortcuts={active === key ? undefined : "Control+Shift+a"}
            title={active === key ? undefined : "Switch workspace (Ctrl+Shift+A)"}
            onClick={active === key ? undefined : onSwitch}>
            <WorkspaceIcon name={key === "agents" ? "agents" : "terminal"} />
            {key === "agents" ? "Agents" : "Terminals"}
          </button>
        ))}
      </nav>
      <div className="h-full min-w-0 flex-1" data-tauri-drag-region />
      {returnSession && <button className="workspace-return" onClick={returnSession.open} title={`Return to ${returnSession.name}`}>
        <WorkspaceIcon name="terminal" /><span className="truncate">{returnSession.name}</span>
      </button>}
      <button type="button" className="workspace-commands" aria-label="Commands" disabled={disabled} onClick={onPalette} title="Commands (Ctrl+K)">
        <WorkspaceIcon name="search" /><span>Commands</span><kbd>Ctrl K</kbd>
      </button>
      <button type="button" disabled={disabled} onClick={onSettings} title={agents ? "Agent settings" : "Settings"} aria-label="Settings">
        <WorkspaceIcon name="settings" />
      </button>
      <button type="button" className="workspace-create" disabled={disabled} onClick={onNew} aria-label={action} title={action}>
        <WorkspaceIcon name="plus" /><span>{agents ? action : "New session"}</span>
      </button>
      <WindowNav />
    </header>
  )
}
