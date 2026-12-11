// Still M2 — product session/project model.

import type { OrbPreferences } from "../orb/types"
import type { ContrastPref, CursorBlinkPref, TerminalTheme } from "../terminal/appearance"

export type ConnectionStatus =
  | "disconnected"
  | "connecting"
  | "connected"
  | "error"

/** Typed response for the `still_ping` IPC probe. */
export interface PingResponse {
  status: string
  app: string
  version: string
}

//
// Session identity (local id, connection fields, tmux name) is persisted in
// renderer storage WITHOUT secrets. Secrets live only in transient memory
// (per-connect prompt) and in the OS keyring via the native bridge.

export type AuthMethod = "password" | "key" | "ask"

/** Where a session executes. Missing values in older saved sessions mean SSH. */
export type SessionTransport = "ssh" | "local"
export type LocalShell = "default" | "powershell" | "cmd"
export const LOCAL_SHELL_OPTIONS: Record<LocalShell, string> = {
  default: "Default shell",
  powershell: "Windows PowerShell",
  cmd: "Command Prompt (cmd.exe)",
}

export type ConnState =
  | "disconnected"
  | "connecting"
  | "connected"
  | "error"

export interface Session {
  id: string
  /** Omitted only for pre-transport records; those always remain SSH. */
  transport?: SessionTransport
  localShell?: LocalShell
  name: string
  host: string
  port: number
  username: string
  projectId: string
  workingDirectory: string
  authMethod: AuthMethod
  /** Local key-library id when authMethod === 'key'. Metadata only, never secret text. */
  keyId?: string
  /** Remember-auth flag for this session (hint for connect flow). */
  remember: boolean
  /** Stable remote tmux identity. Defaults from name; preserved on edit. */
  tmuxSession: string
  createdAt: number
  updatedAt: number
  lastOpenedAt?: number
  /** Per-session terminal theme override (a preset or custom-theme id). */
  terminalTheme?: string
  /** Per-session font size override (zoom); clamped to FONT_MIN..FONT_MAX. */
  fontSize?: number
}

export interface Project {
  id: string
  name: string
  note: string
  order: number
}

export interface TerminalPrefs {
  fontSize: number
  cursorStyle: "block" | "underline" | "bar"
  scrollback: number
  /** Default theme id (preset or custom); sessions may override it. */
  themeId: string
  /** "auto" disables blinking under prefers-reduced-motion. */
  cursorBlink: CursorBlinkPref
  /** "auto" is 1 (off) unless the OS asks for more contrast (then 4.5). */
  minimumContrastRatio: ContrastPref
  screenReaderMode: boolean
  visualBell: boolean
}

// Enforce the settings UI's existing range at the persisted/native boundary too.
export const terminalScrollback = (value: unknown) => typeof value === "number" && Number.isFinite(value) ? Math.max(1000, Math.min(50000, Math.trunc(value))) : 5000

/**
 * How an uploaded image's location is typed into an agent's input.
 * "path" (plain file path) auto-attaches in Claude Code, Codex and Pi;
 * "at" (@path) is OpenCode's reference syntax.
 */
export type ImageInsertStyle = "path" | "at"

export interface AppSettings {
  confirmRemove: boolean
  terminal: TerminalPrefs
  imageInsertStyle: ImageInsertStyle
  orb: OrbPreferences
  customThemes: TerminalTheme[]
}

/** Key-library entry: metadata only. Secret text lives in the OS keyring. */
export interface KeyEntry {
  id: string
  name: string
  createdAt: number
  updatedAt: number
}

export interface SessionDraft {
  transport?: SessionTransport
  localShell?: LocalShell
  name: string
  host: string
  port: string
  username: string
  projectId: string
  workingDirectory: string
  authMethod: AuthMethod
  keyId: string
  remember: boolean
}

export function tmuxNameFor(name: string): string {
  // Mirrors native TmuxPlan::sanitize_name: per-char allowlist, '_' fallback.
  let out = ""
  for (const c of name) {
    out += /[A-Za-z0-9._-]/.test(c) ? c : "_"
  }
  return out || "still"
}

export function newSessionId(): string {
  return `s-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`
}

export function blankDraft(projectId = ""): SessionDraft {
  return {
    name: "",
    host: "",
    port: "22",
    username: "",
    projectId,
    workingDirectory: "~",
    authMethod: "ask",
    keyId: "",
    remember: false,
  }
}
