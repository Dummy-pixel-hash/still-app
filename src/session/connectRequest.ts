import type { Session } from "../types"
import type { ConnectRequest, LocalConnectRequest } from "./connections"

export type AskSessionAuth = (session: Session) => Promise<{ secret?: string; remember: boolean } | null>

export function localConnectRequest(session: Session, cols = 80, rows = 24): LocalConnectRequest {
  return {
    localId: session.id,
    transport: "local",
    shell: session.localShell,
    workingDirectory: session.workingDirectory,
    cols,
    rows,
  }
}

/** Authentication/request construction is shared by terminal and agent entry. */
export async function buildConnectRequest(
  session: Session,
  askAuth: AskSessionAuth,
  keyTextFor: (id: string) => string | null,
  options: { localId?: string; sshOnly?: boolean; cols?: number; rows?: number } = {},
): Promise<ConnectRequest | null> {
  if (session.transport === "local") {
    return options.sshOnly ? null : localConnectRequest(session, options.cols, options.rows)
  }
  const key = session.authMethod === "key" && session.keyId ? keyTextFor(session.keyId) : null
  const answer = key ? { secret: key, remember: false } : await askAuth(session)
  if (!answer) return null
  return {
    localId: options.localId || session.id,
    host: session.host, port: session.port, username: session.username,
    authKind: session.authMethod === "key" ? "privateKey" : "password",
    secret: answer.secret, remember: answer.remember,
    tmuxSession: session.tmuxSession,
    workingDirectory: options.sshOnly ? undefined : session.workingDirectory,
    sshOnly: options.sshOnly,
    cols: options.cols || 80, rows: options.rows || 24,
  }
}
