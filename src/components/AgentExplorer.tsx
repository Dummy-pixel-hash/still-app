import { useCallback, useEffect, useRef, useState } from "react"
import { nativeBridge } from "../bridge/nativeBridge"
import { nativeErrorMessage } from "../bridge/errors"
import { openExternalUrl } from "../bridge/external"
import { hostLabel, type AgentProject } from "../agents/workspace"
import AgentIcon from "./AgentIcon"

const failureText = (error: unknown) => nativeErrorMessage(error, "Could not open the remote folder in Explorer.")
const codeOf = (error: unknown) => error && typeof error === "object" && "code" in error ? error.code : undefined

type ExplorerDialog = { key: string; kind: "mount" | "disconnect"; path?: string }

export function useAgentExplorer(project: AgentProject | null, nativeSessionId: string | undefined) {
  const invoke = project?.folder.startsWith("/") && project.host !== '["local","this-device"]' ? nativeBridge.agentExplorer : undefined
  const hostKey = project?.host || "", cwd = project?.folder || ""
  const key = JSON.stringify([hostKey, cwd, nativeSessionId])
  const activeKey = useRef(key)
  activeKey.current = key
  const operation = useRef(0)
  const pending = useRef(false)
  const [busy, setBusy] = useState(false)
  const [drive, setDrive] = useState<{ key: string; name: string | null }>()
  const [dialog, setDialog] = useState<ExplorerDialog>()
  const [failure, setFailure] = useState<{ key: string; text: string }>()

  useEffect(() => { setDialog(undefined); setFailure(undefined); setDrive(undefined) }, [key])

  useEffect(() => {
    if (!invoke || !nativeSessionId) return
    const version = operation.current
    let disposed = false
    void invoke({ action: "status", nativeSessionId, hostKey, cwd }).then(({ drive }) => {
      if (!disposed && operation.current === version && !pending.current) setDrive({ key, name: drive })
    }).catch(() => {})
    return () => { disposed = true }
  }, [invoke, nativeSessionId, hostKey, cwd, key])

  const act = useCallback(async (action: "open" | "mount" | "disconnect", path?: string) => {
    if (!invoke || activeKey.current !== key) return
    if (!nativeSessionId) throw new Error("Connect to this project’s server before opening Explorer.")
    if (pending.current) throw new Error("Wait for the current Explorer action to finish.")
    operation.current++
    pending.current = true
    setBusy(true)
    setFailure(undefined)
    try {
      const { drive } = await invoke({ action, nativeSessionId, hostKey, cwd, path })
      if (activeKey.current === key) {
        setDrive({ key, name: drive })
        setDialog(undefined)
      }
    } catch (error) {
      if (activeKey.current !== key) return
      if (action === "open" && ["explorer_needs_mount", "explorer_drive_gone"].includes(String(codeOf(error)))) {
        setDrive({ key, name: null })
        setDialog({ key, kind: "mount", path })
      } else throw error
    } finally {
      pending.current = false
      setBusy(false)
    }
  }, [invoke, nativeSessionId, hostKey, cwd, key])

  const openFile = useCallback((path: string) => act("open", path), [act])
  const report = (error: unknown) => { if (activeKey.current === key) setFailure({ key, text: failureText(error) }) }
  const currentDialog = dialog?.key === key && invoke ? dialog : undefined
  return {
    available: !!invoke,
    busy,
    drive: drive?.key === key ? drive.name : null,
    dialog: currentDialog,
    failure: failure?.key === key ? failure.text : "",
    openFile: invoke ? openFile : undefined,
    openProject: () => { if (!pending.current) void act("open").catch(report) },
    askDisconnect: () => { if (!pending.current) { setFailure(undefined); setDialog({ key, kind: "disconnect" }) } },
    closeDialog: () => { if (!pending.current) { setFailure(undefined); setDialog(undefined) } },
    confirm: () => { if (currentDialog && !pending.current) void act(currentDialog.kind, currentDialog.path).catch(report) },
  }
}

const installers = [
  ["WinFsp", "https://github.com/winfsp/winfsp/releases/latest"],
  ["SSHFS-Win", "https://github.com/winfsp/sshfs-win/releases/latest"],
] as const

export function AgentExplorerDialog({ explorer, project }: { explorer: ReturnType<typeof useAgentExplorer>; project: AgentProject }) {
  const [linkError, setLinkError] = useState("")
  const mounting = explorer.dialog?.kind === "mount"
  return <div className="agent-confirm-backdrop"><section className="agent-modal agent-explorer-dialog" role="dialog" aria-modal="true" aria-labelledby="agent-explorer-title">
    <h2 id="agent-explorer-title">{mounting ? "Open in Explorer" : "Disconnect remote drive?"}</h2>
    <div className="agent-explorer-scope"><strong>{hostLabel(project.host)}</strong><code>{project.folder}</code></div>
    {mounting ? <>
      <p>Mount this project as a drive other apps on this device can use. Saving, moving or deleting files on the drive changes them on the server.</p>
      {explorer.dialog?.path && <p>Show <code>{explorer.dialog.path}</code> after mounting.</p>}
      <div className="agent-explorer-installers">Requires {installers.map(([label, href]) => <button key={label} className="agent-link-button" type="button" onClick={() => {
        setLinkError(""); void openExternalUrl(href).then(opened => { if (!opened) setLinkError("Could not open the installer page.") }).catch(() => setLinkError("Could not open the installer page."))
      }}>{label} <AgentIcon name="expand" size={12} /></button>)}</div>
    </> : <p>Save and close files on <strong>{explorer.drive}</strong> before disconnecting. The SSH connection and your agent will stay running.</p>}
    {explorer.busy && <p role="status">{mounting ? "Mounting the remote drive…" : "Disconnecting the drive…"}</p>}
    {(explorer.failure || linkError) && <p className="agent-error" role="alert">{explorer.failure || linkError}</p>}
    <div className="agent-inline-actions">
      <button className="agent-button" type="button" data-explorer-cancel aria-disabled={explorer.busy} onClick={explorer.closeDialog}>Cancel</button>
      <button className="agent-primary" type="button" aria-disabled={explorer.busy} onClick={explorer.confirm}>{mounting ? "Mount and open" : "Disconnect drive"}</button>
    </div>
  </section></div>
}
