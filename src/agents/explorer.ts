export interface AgentExplorerArgs {
  nativeSessionId: string
  hostKey: string
  cwd: string
  path?: string
  action: "status" | "open" | "mount" | "disconnect"
}

export type ShowAgentFile = (path: string) => Promise<void>

/** Markdown references are remote POSIX paths, not URLs for the OS to open. */
export function explorerReference(value: string | undefined, markdown: boolean): string | undefined {
  if (!value || value.length > 4096 || /[\x00-\x1f\x7f\\]/.test(value)) return
  let path = value
  if (markdown && /^file:\/\/\//i.test(path)) path = path.slice(7)
  if (path.startsWith("//") || path.startsWith("~/") || path.startsWith("#")) return
  if (!markdown && !/^[\p{L}\p{N}\p{M}_./@+\-]+(?::\d+(?::\d+)?)?$/u.test(path)) return
  // Strip familiar source line/column annotations; Explorer selects the file,
  // not a line in an editor. Unknown URL fragments are not file references.
  path = path.replace(/#L\d+(?:-L?\d+)?$/i, "")
  if (/[/.]/.test(path)) path = path.replace(/:\d+(?::\d+)?$/, "")
  if (/[#:?]/.test(path) || /%(?:2f|5c)/i.test(path)) return
  if (markdown) {
    try { path = decodeURIComponent(path) } catch { return }
  } else if (!path.includes("/") && !/^(?:README\.md|Dockerfile|Makefile|package\.json|Cargo\.toml)$/i.test(path)) return
  if (!path || /[\x00-\x1f\x7f\\:<>|"?*]/.test(path) || path.startsWith("//") || path.split("/").includes("..")) return
  return path
}
