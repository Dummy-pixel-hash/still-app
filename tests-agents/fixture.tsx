import React from "react"
import { createRoot } from "react-dom/client"
import "../src/styles/theme.css"
import AgentWorkspace from "../src/components/AgentWorkspace"
import { AGENTS, type AgentConfigOption, type AgentThreadEvent, type AgentThreadSnapshot, type SharedConversation, type SharedOperation } from "../src/agents/types"
import type { AgentGitDiff, AgentGitSnapshot, AgentGitView } from "../src/agents/git"
import type { AgentExplorerArgs } from "../src/agents/explorer"
import { nativeBridge, registerNativeBridge } from "../src/bridge/nativeBridge"
import { mockBridge } from "../src/bridge/mockBridge"
import { reattachAgentThread, refreshAgentThread, startRemoteAgent, syncRemoteAgentLibrary, useAgentThreads } from "../src/session/agentThreads"
import { reconcileTodos } from "../src/agents/todos"
import Workspace from "../src/screens/Workspace"
const MobileApp = React.lazy(() => import("../src/mobile/MobileApp"))
import { hostKey } from "../src/agents/workspace"
import { flushAgentSaves } from "../src/session/agentStorage"
import { createAgentDemo } from "./demo"
import "./demo.css"

// This bridge is installed only by this test entrypoint, never by production code.
const snapshots = new Map<string, AgentThreadSnapshot>()
const sinks = new Map<string, (event: AgentThreadEvent) => void>()
const preview = new URLSearchParams(location.search).has("demo") && !new URLSearchParams(location.search).has("workspace")
const mobilePreview = preview && new URLSearchParams(location.search).has("mobile")
const scenario = preview ? new URLSearchParams(location.search).get("scenario") : null
const explorerPreview = new URLSearchParams(location.search).has("explorer")
const libraryKey = preview ? `still.test.agent-demo-library.v2${scenario ? `.${scenario}` : ""}` : "still.test.agent-library"
const explorerDrives = new Map<string, string>()
const library = () => JSON.parse(localStorage.getItem(libraryKey) || '{"rows":[],"workspaces":{},"deleted":[]}')
const saveLibrary = (value: unknown) => { if (h.failSave) throw new Error("Local disk is unavailable"); localStorage.setItem(libraryKey, JSON.stringify(value)) }
const modelOptions = [
  { id: "model", name: "Model", category: "model", type: "select", currentValue: "a", options: [{ value: "a", name: "Model A" }, { name: "Other", options: [{ value: "b", name: "Model B" }] }] },
  { id: "mode", name: "Mode", category: "mode", type: "select", currentValue: "ask", options: [{ value: "ask", name: "Ask", description: "Answer questions before making changes." }, { value: "code", name: "Code", description: "Make changes directly." }] },
  { id: "effort", name: "Reasoning", category: "thought_level", type: "select", currentValue: "medium", options: [{ value: "medium", name: "Medium" }, { value: "high", name: "High" }] },
]
const projectCommands = [{ name: "review", description: "Review the current changes" }, { name: "compact", description: "Compact this conversation" }, ...Array.from({ length: 25 }, (_, i) => ({ name: `team/command-${i}`, description: `Project command ${i}` })), { name: "skill:security-review", description: "Audit security boundaries", route: "skill" as const, source: "Skill" }]
let counter = 0
const h = {
  checks: [] as unknown[], starts: [] as unknown[], sends: [] as string[], uploads: [] as unknown[], configs: [] as unknown[], approvals: [] as unknown[], closes: [] as string[], connects: [] as any[], disconnects: [] as string[], inputs: [] as unknown[], subagentReplies: [] as unknown[], cancels: [] as string[], deferCancel: false, rejectCancel: false, releaseCancel: () => {},
  rejectUpload: false,
  sentConfigs: [] as Array<{ agent: string; model: string | boolean | undefined }>, reverts: [] as Array<{ id: string; messageId: string }>, rejectRevert: false, unknownRevert: false, deferRevert: false,
  releaseRevert: () => {}, releaseStartups: new Map<string, () => void>(),
  external: [] as string[],
  rejectExternal: false,
  explorerCalls: [] as AgentExplorerArgs[],
  explorerInstallMissing: false,
  attaches: [] as string[],
  catalogs: [] as unknown[], resolutions: [] as string[], copied: "", failSave: false,
  snapshotReads: [] as string[],
  historyReads: [] as Array<{ id: string; before?: number; after?: number }>,
  changeReads: [] as string[],
  changeDetailReads: [] as Array<{ id: string; path: string }>,
  historyReads: [] as Array<{ id: string; before?: number }>,
  refreshThread: refreshAgentThread,
  rawTodoEvent(id: string, event: Omit<AgentThreadEvent, "sequence">) {
    const row = snapshots.get(id)!
    sinks.get(id)?.(structuredClone({ ...event, attemptId: event.attemptId || id, sequence: ++row.lastSequence }))
  },
  setSnapshotTodos(id: string, todos: AgentThreadSnapshot["todos"]) { snapshots.get(id)!.todos = todos; snapshots.get(id)!.todoSync = { state: "current" } },
  flush: flushAgentSaves,
  saved: library,
  trimSnapshot: (count: number) => { const row = snapshots.get(h.current)!; row.transcript = row.transcript.slice(-count) },
  rejectConfig: false, rejectSend: false, rejectResponse: false, deferResponse: false, deferConfig: false, unknownResponse: false, failSnapshot: false,
  releaseResponse: () => {}, releaseConfig: () => {},
  order: [] as Array<{ type: "config" | "prompt"; value: unknown }>,
  reasoningByModel: {} as Record<string, AgentConfigOption | null>,
  configOptions: () => structuredClone(snapshots.get(h.current)!.configOptions),
  closed: false, resumable: false, persistent: false, workerUnavailable: false, resumeError: "", requireAuth: false, hostKeyMode: "trusted", hostTrusted: false,
  gitStatusCalls: [] as Array<{ nativeSessionId: string; cwd: string }>,
  gitDiffCalls: [] as Array<{ nativeSessionId: string; cwd: string; snapshotId: string; entryId: string; view: AgentGitView }>,
  gitStatusState: "ready" as "ready" | "notRepository" | "gitUnavailable", gitRoot: "/srv/still", gitTruncated: false,
  gitEntries: [
    { id: "git-fixture-source", path: "src/current.ts", indexStatus: "M", worktreeStatus: "M", kind: "modified" as const, additions: 3, deletions: 1, binary: false },
    { id: "git-fixture-untracked", path: "docs/new note.md", indexStatus: "?", worktreeStatus: "?", kind: "untracked" as const, additions: null, deletions: null, binary: null },
  ],
  gitDiffState: "ready" as AgentGitDiff["state"],
  gitPatch: "diff --git a/spoofed/path.ts b/spoofed/path.ts\n--- a/spoofed/path.ts\n+++ b/spoofed/path.ts\n@@ -1,1 +1,2 @@\n old\n+new\n",
  failGitStatus: false, failGitDiff: false, deferGitStatus: false, deferGitDiff: false,
  pendingGitStatuses: [] as Array<() => void>, pendingGitDiffs: [] as Array<() => void>,
  releaseGitStatus(from: number, count: number) { for (let index = from; index < from + count; index++) h.pendingGitStatuses[index]?.() },
  releaseGitDiff(from: number, count: number) { for (let index = from; index < from + count; index++) h.pendingGitDiffs[index]?.() },
  trustCalls: 0, forgetCalls: 0, statusCalls: [] as string[], reconciles: [] as string[], adopts: [] as string[], remoteWarnings: [] as string[], remoteSkip: new Set<string>(), reconcileActive: undefined as boolean | undefined, reconcileFail: false, deferStartup: false, startupFail: false,
  releaseStartup: () => {}, startupError: "Agent startup was rejected",
  deferChecks: false,
  pendingChecks: [] as Array<() => void>,
  releaseChecks(from: number, count: number) { for (let index = from; index < from + count; index++) h.pendingChecks[index]?.() },
  replaceTransport: () => {}, setConnected: (_connected: boolean) => {},
  emit(id: string, event: Omit<AgentThreadEvent, "sequence">) {
    const row = snapshots.get(id)!
    const value = { ...event, attemptId: event.attemptId || row.executionId, sequence: ++row.lastSequence }
    if (event.recoveryReason) row.recoveryReason = event.recoveryReason
    if (event.type === "capabilities" && event.capabilities && (!event.attemptId || event.attemptId === row.executionId)
      && (!row.capabilities || event.capabilities.configGeneration >= row.capabilities.configGeneration)) row.capabilities = event.capabilities
    const apply = (events: AgentThreadEvent[]) => {
      if (event.type === "historyReverted") { const index = events.findIndex(message => message.type === "userMessage" && message.messageId === event.messageId); if (index >= 0) events.splice(index) }
      if (event.type === "messageCheckpoint") { const message = events.find(message => message.type === "userMessage" && message.messageId === event.messageId); if (message) message.checkpoint = event.checkpoint }
    }
    apply(row.transcript)
    row.transcript.push(value)
    if (event.type === "userMessage") { row.turnActive = true; row.state = "working" }
    if (event.type === "threadComplete") { row.turnActive = false; row.state = event.state || "working"; row.pendingPermission = undefined; row.pendingInput = undefined; row.lastError = undefined }
    if (event.type === "threadState" && event.state) { row.state = event.state; if (event.state === "working") { row.pendingPermission = undefined; row.pendingInput = undefined } }
    if (event.type === "threadError") { row.state = event.state || "error"; row.lastError = event.text; row.turnActive = event.turnActive ?? false; row.pendingInput = undefined; row.pendingPermission = undefined }
    if (event.type === "historyReverted") { row.state = "working"; row.lastError = undefined }
    if (event.type === "permission") { row.pendingPermission = event.permission; row.state = "inputRequired" }
    if (event.type === "input") { row.pendingInput = event.input; row.state = "inputRequired" }
    if (event.type === "requestOutcome") { if (event.requestOutcome?.kind === "question") row.pendingInput = undefined; else row.pendingPermission = undefined }
    if (event.type === "configOptions") row.configOptions = event.configOptions!
    if (event.type === "commands") row.commands = event.commands
    if (event.type === "todos" && (!event.attemptId || event.attemptId === row.executionId)) {
      const merged = reconcileTodos(row.todos, row.todoSync, event.todos, event.todoSync)
      row.todos = merged.todos; row.todoSync = merged.todoSync
    }
    value.turnActive = row.turnActive
    const data = library(), saved = data.rows.find((item: any) => item.conversationId === row.conversationId)
    if (saved) {
      const transcript = saved.transcript; apply(transcript)
      const stored = value.type === "input" || value.type === "permission" ? {
        sequence: value.sequence, attemptId: value.attemptId, type: "agentRequest",
        request: { requestId: (value.input || value.permission)!.requestId, title: (value.input || value.permission)!.title, kind: value.type === "input" ? "question" : "permission" },
      } : value
      const next = [...transcript, stored]
      row.activeMessageIds = next.filter((event: AgentThreadEvent) => event.type === "userMessage" && event.messageId).map((event: AgentThreadEvent) => event.messageId!)
      Object.assign(saved, structuredClone(row), { transcript: next, pendingInput: null, pendingPermission: null }); saveLibrary(data)
    }
    sinks.get(id)?.(structuredClone(value))
  },
  // Opt-in shared-account model: only `read.advance` is supported, which is all unread markers need. Off by default so
  // library sync keeps failing as it always did in this fixture.
  sharedMode: false, shared: new Map<string, SharedConversation>(), sharedOps: [] as SharedOperation[],
  /** Puts a child's conversation sequence ahead of the account's read position, with the local mirror caught up, so that
   * opening its chat advances the read position through the app's real read path. */
  async markUnread(executionId: string, conversationSeq = 5) {
    const row = snapshots.get(executionId)!
    h.shared.set(executionId, { serverAccountId: "acct-fixture", conversationId: row.conversationId!, executionId, generation: 1, revision: 1, catalogRevision: 1, fields: { title: 1, pinned: 1, archivedAt: 1, order: 1 },
      values: { title: "", titleSource: "prompt", pinned: false, archivedAt: null, order: Date.now() }, readThroughSeq: 0, conversationSeq, executionOffset: 0, projectId: "project-fixture" })
    h.sharedMode = true
    h.emit(executionId, { type: "commands", commands: projectCommands, remoteCursor: conversationSeq })
    await syncRemoteAgentLibrary("ssh-fixture")
  },
  /** Models a conversation whose execution migration is blocked: the native layer persisted the marker, the rest of the library syncs. */
  async blockMigration(executionId: string, reason: string, warning: string) {
    const data = library(), saved = data.rows.find((item: any) => item.executionId === executionId)
    saved.meta = { ...saved.meta, migrationBlocked: { reason, remoteExecutionId: `${executionId}-server`, remoteGeneration: 2, detectedAt: Date.now() } }
    saveLibrary(data)
    for (const [id, row] of snapshots) h.shared.set(id, { serverAccountId: "acct-fixture", conversationId: row.conversationId!, executionId: id, generation: 1, revision: 1, catalogRevision: 1, fields: { title: 1, pinned: 1, archivedAt: 1, order: 1 },
      values: { title: "", titleSource: "prompt", pinned: false, archivedAt: null, order: Date.now() }, readThroughSeq: 0, conversationSeq: 0, executionOffset: 0, projectId: "project-fixture" })
    h.remoteSkip.add(executionId); h.remoteWarnings = [warning]; h.sharedMode = true
    return syncRemoteAgentLibrary("ssh-fixture")
  },
  sync: () => syncRemoteAgentLibrary("ssh-fixture"),
  get current() { return [...snapshots.keys()].at(-1)! },
  finish() { h.emit(h.current, { type: "threadComplete", state: "working" }) },
  reconcile() {
    const row = snapshots.get(h.current)!
    if (h.reconcileActive === false) h.emit(row.executionId, { type: "threadComplete", state: "complete", turnActive: false })
    else h.emit(row.executionId, { type: "threadState", state: "working", turnActive: true })
  },
  approval() { h.emit(h.current, { type: "permission", permission: { requestId: 91, sessionId: "acp-fixture", toolCallId: "shell", title: "Run the test suite", command: "npm test", options: [{ optionId: "yes", name: "Allow once", kind: "allow_once" }, { optionId: "no", name: "Reject", kind: "reject_once" }] } }) },
  populate() {
    const id = h.current
    h.emit(id, { type: "userMessage", text: "Review the SSH reconnect flow" })
    h.emit(id, { type: "assistantChunk", text: "## Reconnect behavior\n\nI found **one race** in the " })
    h.emit(id, { type: "assistantChunk", text: "session owner. The remote tmux session is preserved.\n\n" })
    h.emit(id, { type: "assistantChunk", text: "```ts\nawait reconnect(session.id)\n```\n\n- Keep the verified host key\n- Reuse the existing tmux session" })
    h.emit(id, { type: "toolStart", toolCallId: "read", title: "Read", toolKind: "read", rawInput: { path: "src/session/connections.ts" }, status: "in_progress" })
    h.emit(id, { type: "toolUpdate", toolCallId: "read", status: "completed", content: [{ type: "content", content: { type: "text", text: "export async function reconnect(id: string) {\n  return connectSession(id)\n}" } }] })
    h.emit(id, { type: "toolStart", toolCallId: "edit", title: "Update reconnect guard", status: "completed", content: [{ type: "diff", path: "src/session/connections.ts", oldText: "connectSession(id)", newText: "await connectSession(id)" }] })
    h.emit(id, { type: "plan", plan: [{ content: "Inspect the reconnect owner", status: "completed" }, { content: "Protect the current session", status: "in_progress" }, { content: "Verify reattachment", status: "pending" }] })
    h.emit(id, { type: "commands", commands: projectCommands })
    h.finish()
  },
}
function applyFixtureConfig(id: string, configId: string, value: string | boolean) {
  const row = snapshots.get(id)!
  h.configs.push({ configId, value })
  h.order.push({ type: "config", value: { configId, value } })
  const option = row.configOptions.find(item => item.id === configId)
  if (!option) throw new Error("The setting is no longer available")
  option.currentValue = value
  if (configId === "model" && Object.prototype.hasOwnProperty.call(h.reasoningByModel, String(value))) {
    row.configOptions = row.configOptions.filter(item => item.category !== "thought_level")
    const reasoning = h.reasoningByModel[String(value)]
    if (reasoning) row.configOptions.push(structuredClone(reasoning))
  }
  h.emit(id, { type: "configOptions", configOptions: structuredClone(row.configOptions) })
}
Object.assign(window, { agentFixture: h })
registerNativeBridge({
  ...mockBridge,
  agentExplorer: explorerPreview ? async args => {
    h.explorerCalls.push(args)
    const key = JSON.stringify([args.nativeSessionId, args.hostKey, args.cwd])
    if (args.action === "mount") {
      if (h.explorerInstallMissing) throw { code: "explorer_install", message: "Install WinFsp and SSHFS-Win, then try again." }
      explorerDrives.set(key, `${String.fromCharCode(90 - explorerDrives.size)}:`)
    }
    if (args.action === "disconnect") explorerDrives.delete(key)
    const drive = explorerDrives.get(key) || null
    if (args.action === "open" && !drive) throw { code: "explorer_needs_mount" }
    if (args.path === "src/gone.ts") throw { code: "explorer_missing", message: "This path no longer exists on the server." }
    return { drive }
  } : undefined,
  agentLibrary: async () => ({ ...library(), storagePath: "Fixture native-store boundary", warnings: [], liveExecutions: preview && scenario ? [...snapshots.keys()] : [] }),
  agentHistory: async (id, before) => {
    h.historyReads.push({ id, before })
    const saved = library().rows.find((row: any) => (row.conversationId || row.executionId) === id)
    const transcript: AgentThreadEvent[] = JSON.parse(localStorage.getItem(`still.test.agent-history:${id}`) || "null") || saved.transcript
    const end = Math.min(before ?? transcript.length, transcript.length), start = Math.max(0, end - 200)
    return { executionId: saved.executionId, lastSequence: saved.lastSequence, transcript: transcript.slice(start, end), before: start || null, after: end < transcript.length ? end : null, total: transcript.length, latest: end === transcript.length }
  },
  agentHistoryWindow: async (id, before, after) => {
    h.historyReads.push({ id, before, after })
    const saved = library().rows.find((row: any) => (row.conversationId || row.executionId) === id)
    const transcript: AgentThreadEvent[] = JSON.parse(localStorage.getItem(`still.test.agent-history:${id}`) || "null") || saved.transcript
    const start = after ?? Math.max(0, Math.min(before ?? transcript.length, transcript.length) - 200)
    const end = Math.min(start + 200, before ?? transcript.length)
    return { executionId: saved.executionId, lastSequence: saved.lastSequence, transcript: transcript.slice(start, end), before: start || null, after: end < transcript.length ? end : null, total: transcript.length, latest: end === transcript.length }
  },
  agentChangeHistory: async id => {
    h.changeReads.push(id)
    return { executionId: id, changes: JSON.parse(localStorage.getItem(`still.test.agent-changes:${id}`) || "null") || [] }
  },
  agentChangeDetails: async (id, path) => {
    h.changeDetailReads.push({ id, path })
    return { executionId: id, path, events: JSON.parse(localStorage.getItem(`still.test.agent-change-details:${id}:${path}`) || "[]") }
  },
  agentHistory: async (id, before) => {
    h.historyReads.push({ id, before })
    const saved = library().rows.find((row: any) => (row.conversationId || row.executionId) === id)
    const transcript: AgentThreadEvent[] = JSON.parse(localStorage.getItem(`still.test.agent-history:${id}`) || "null") || saved.transcript
    const end = Math.min(before ?? transcript.length, transcript.length), start = Math.max(0, end - 200)
    return { executionId: saved.executionId, lastSequence: saved.lastSequence, transcript: transcript.slice(start, end), before: start || null, total: transcript.length, latest: end === transcript.length }
  },
  agentMigrate: async (rows, deleted, workspaces) => {
    const data = library(); data.deleted.push(...deleted)
    for (const value of rows) { const row = value as any; const id = row.meta.id; if (!data.deleted.includes(id) && !data.rows.some((item: any) => item.meta.id === id)) data.rows.push({ ...row, conversationId: id }) }
    data.workspaces = { ...workspaces, ...data.workspaces }; saveLibrary(data); return []
  },
  agentSaveMetadata: async (id, meta) => { const data = library(); const row = data.rows.find((item: any) => item.meta.id === id); if (!row) throw new Error("Conversation missing"); row.meta = meta; saveLibrary(data) },
  agentSaveWorkspace: async (key, value) => { const data = library(); data.workspaces[key] = value; saveLibrary(data) },
  agentDeleteSaved: async id => { const data = library(); data.rows = data.rows.filter((item: any) => item.meta.id !== id); data.deleted.push(id); saveLibrary(data) },
  agentCatalog: async (_native, agentId, cwd, executable) => { h.catalogs.push({ agentId, cwd, executable }); return { configOptions: structuredClone(modelOptions), commands: projectCommands, version: "2.fixture" } },
  agentResolveFolder: async (_native, cwd) => { h.resolutions.push(cwd); if (cwd.includes("missing")) throw new Error("The remote folder does not exist"); return cwd.replace(/^~\//, "/home/dev/") },
  agentGitStatus: async (nativeSessionId, cwd) => {
    h.gitStatusCalls.push({ nativeSessionId, cwd })
    if (h.failGitStatus) throw new Error("Git status is unavailable")
    const snapshot = mockGitStatus(nativeSessionId, cwd)
    return await new Promise<AgentGitSnapshot>(resolve => {
      const finish = () => resolve(snapshot)
      if (h.deferGitStatus) h.pendingGitStatuses.push(finish)
      else finish()
    })
  },
  agentGitDiff: async (nativeSessionId, cwd, request) => {
    h.gitDiffCalls.push({ nativeSessionId, cwd, ...request })
    if (h.failGitDiff) throw new Error("Git diff is unavailable")
    return await new Promise<AgentGitDiff>(resolve => {
      const finish = () => resolve(mockGitDiff(request.snapshotId, request.entryId, request.view))
      if (h.deferGitDiff) h.pendingGitDiffs.push(finish)
      else finish()
    })
  },
  clipboardWriteText: async text => { h.copied = text },
  async openExternal(url) { if (h.rejectExternal) throw new Error("Browser unavailable"); h.external.push(url) },
  agentCheck: async (_native, agentId, executable) => {
    h.checks.push({ agentId, executable })
    const result = (agentId ? AGENTS.filter(a => a.id === agentId) : AGENTS).map(a => {
      const path = executable || `/home/dev/.local/bin/${a.executable}`
      const transport = ({ opencode: "http-v2+sse", codex: "codex-app-server", claude: "claude-stream-json", pi: "pi-rpc", gemini: "acp-v1" } as const)[a.id]
      return { agentId: a.id, available: true, installed: true, runtime: a.id === "gemini" ? "acp" as const : "native" as const, runtimeAvailable: true, executable: path, checkedAt: Date.now(), providerRuntime: { transport, executable: path, version: `${a.label} fixture`, versionSource: "executable" as const, versionObservedAt: Date.now() } }
    })
    return h.deferChecks ? new Promise(resolve => h.pendingChecks.push(() => resolve(result))) : result
  },
  agentStart: async (_native, localId, agentId, options) => {
    h.starts.push({ agentId, options })
    if (options?.resumeSessionId && h.resumeError) throw new Error(h.resumeError)
     const row: AgentThreadSnapshot = { executionId: `fixture-${Date.now()}-${++counter}`, localSessionId: localId, agentId, agentName: AGENTS.find(a => a.id === agentId)!.label, agentSessionId: "acp-fixture", resumable: h.resumable, cwd: (options?.cwd || "/srv/still").replace(/^~\//,"/home/dev/"), parentConversationId: options?.parentConversationId, state: h.deferStartup ? "connecting" : "working", lastSequence: 0, transcript: [], turnActive: false,
      configOptions: h.deferStartup ? [] : structuredClone(modelOptions), commands: h.deferStartup ? [] : projectCommands, todos:{protocolVersion:3,revision:0,items:[],toolAvailable:true,available:true}, persistent:h.persistent, historyCapabilities: { revert: ["pi", "codex", "opencode"].includes(agentId), retry: ["pi", "codex", "opencode"].includes(agentId) } }
    row.conversationId = options?.conversationId || row.executionId
    row.hostKey = hostKey(session)
    snapshots.set(row.executionId, row)
    const data = library(), prior = data.rows.find((item: any) => item.conversationId === row.conversationId)
    if (prior) { row.todos = prior.todos; row.todoSync = { state: "current" }; row.activeMessageIds = prior.transcript.filter((event: AgentThreadEvent) => event.type === "userMessage" && event.messageId).map((event: AgentThreadEvent) => event.messageId!); Object.assign(prior, row, { meta: prior.meta, transcript: prior.transcript }) }
    else data.rows.push({ ...row, meta: { id: row.conversationId, hostKey: row.hostKey, folder: row.cwd, title: "", pinned: false, createdAt: Date.now(), activityAt: Date.now(), order: Date.now(), draft: "" }, touchedAt: Date.now() })
    saveLibrary(data)
    h.releaseStartup = () => {
      const current = snapshots.get(row.executionId)!
      current.state = h.startupFail ? "error" : "working"
      if (h.startupFail) current.lastError = h.startupError
      else { h.emit(current.executionId, { type: "configOptions", configOptions: structuredClone(modelOptions) }); h.emit(current.executionId, { type: "commands", commands: projectCommands }) }
      h.emit(current.executionId, h.startupFail ? { type: "threadError", text: h.startupError } : { type: "threadState", state: "working" })
    }
    h.releaseStartups.set(row.executionId, h.releaseStartup)
    return structuredClone(row)
  },
  agentSnapshot: async id => { h.snapshotReads.push(id); if (h.failSnapshot) throw new Error("Agent connection unavailable"); const row = snapshots.get(id) || library().rows.find((item: AgentThreadSnapshot) => item.executionId === id); if (!row) throw new Error("Agent execution unavailable"); snapshots.set(id, row); return structuredClone(row) },
  agentReconcile: async id => { h.reconciles.push(id); if (h.reconcileFail) throw new Error("Remote status check failed"); const row = snapshots.get(id); if (!row) throw new Error("Agent execution unavailable"); h.reconcile() },
  agentAttach: async (_native, id) => { h.attaches.push(id); const row = snapshots.get(id) || library().rows.find((item: AgentThreadSnapshot) => item.executionId === id); if (!row?.persistent) throw new Error("Persistent worker unavailable"); snapshots.set(id, row); if (h.workerUnavailable) h.emit(id, { type: "threadError", state: "error", recoveryReason: "workerUnavailable", text: "The server-side worker is no longer available. Resume the saved provider session; no prompt has been resent." }); else { if (row.todos) row.todoSync = { state: "current" }; h.emit(id,{ type:"threadState",state:row.pendingInput || row.pendingPermission ? "inputRequired" : "working" }) } return structuredClone(row) },
  subscribeToAgent: async (id, callback) => { sinks.set(id, callback); return () => { sinks.delete(id) } },
    agentSend: async (id, message, options) => {
     if (h.rejectSend && !h.completeBeforeReject) throw new Error("SSH disconnected. Submission is uncertain.")
     const row = snapshots.get(id)!
     if (options?.config?.length && h.rejectConfig) throw Object.assign(new Error("The agent rejected the staged settings. No prompt was sent."), { code: "agent_config_failed" })
     for (const setting of options?.config || []) applyFixtureConfig(id, setting.configId, setting.value)
     h.order.push({ type: "prompt", value: message })
     h.sends.push(message)
    h.sentConfigs.push({ agent: row.agentId, model: row.configOptions.find(option => option.category === "model")?.currentValue })
     const messageId = options?.messageId || `${id}:message:${row.lastSequence + 1}`
     h.emit(id, { type: "userMessage", text: message, messageId, source: options?.source })
    h.emit(id, { type: "assistantChunk", text: "First " }); h.emit(id, { type: "assistantChunk", text: "second " }); h.emit(id, { type: "assistantChunk", text: "third." })
    if (row.historyCapabilities?.revert) h.emit(id, { type: "messageCheckpoint", messageId, checkpoint: { provider: row.agentId, id: messageId } })
    if (h.completeBeforeReject) { h.emit(id, { type: "threadComplete", state: "complete" }); throw new Error("The reply arrived before its transport acknowledgement was lost.") }
  },
  agentUploadAttachment: async (nativeSessionId, conversationId, attachmentId, fileName, base64Data) => {
    if (h.rejectUpload) throw new Error("SFTP disconnected during upload")
    h.uploads.push({ nativeSessionId, conversationId, attachmentId, fileName, bytes: atob(base64Data).length })
    return { remotePath: `/home/dev/still-uploads/agents/${attachmentId}/${attachmentId}-${fileName.replace(/[^A-Za-z0-9._-]/g, "_")}` }
  },
  agentRevert: async (id, messageId, expectedSequence) => {
    const row = snapshots.get(id)!
    if (!row.historyCapabilities?.revert || row.turnActive || row.lastSequence !== expectedSequence) throw new Error("History is not ready to change")
    const saved = library().rows.find((row: any) => row.executionId === id)
    const message = saved?.transcript.find((event: AgentThreadEvent) => event.type === "userMessage" && event.messageId === messageId)
    if (!message?.checkpoint) throw new Error("The provider checkpoint is missing")
    h.reverts.push({ id, messageId })
    const previous = row.state
    h.emit(id, { type: "threadState", state: "rewinding" })
    if (h.deferRevert) await new Promise<void>(resolve => { h.releaseRevert = resolve })
    if (h.rejectRevert || h.unknownRevert) {
      h.emit(id, { type: "threadError", state: h.unknownRevert ? "submissionUnknown" : previous, text: h.unknownRevert ? "History acknowledgement was lost" : "Provider rejected the history change" })
      throw new Error(h.unknownRevert ? "History acknowledgement was lost" : "Provider rejected the history change")
    }
    h.emit(id, { type: "historyReverted", messageId, text: message.text })
    return structuredClone(row)
  },
   agentSetConfig: async (id, configId, value) => {
    if (h.rejectConfig) throw new Error("The agent rejected that setting.")
    if (h.deferConfig) await new Promise<void>(resolve => { h.releaseConfig = resolve })
    applyFixtureConfig(id, configId, value)
   },
  agentRespondPermission: async (id, requestId, optionId) => {
    const row = snapshots.get(id)!, request = row.pendingPermission, option = request?.options.find(value => value.optionId === optionId)
    if (!request || request.requestId !== requestId || !option) throw new Error("This permission is no longer pending")
    if (h.rejectResponse) throw new Error("Response could not be sent. Check the connection and retry.")
    if (h.deferResponse) await new Promise<void>(resolve => { h.releaseResponse = resolve })
    h.approvals.push({ requestId, optionId }); row.pendingPermission = undefined
    if (request) h.emit(id, { type: "requestOutcome", requestOutcome: { requestId, kind: "permission", title: request.title, outcome: /reject|deny|decline/i.test(`${option?.kind} ${option?.name}`) ? "rejected" : "approved", responseLabel: option?.name } })
    h.emit(id, { type: "threadState", state: "working" })
    if (h.unknownResponse) throw new Error("Response acknowledgement was lost")
  },
  agentCancel: async id => {
    h.cancels.push(id)
    if (h.rejectCancel) throw new Error("Cancellation could not be delivered.")
    if (h.deferCancel) { await new Promise<void>(resolve => { h.releaseCancel = resolve }); return }
    h.emit(id, { type: "threadStopped", text: "Cancellation requested" }); await new Promise<void>(resolve => setTimeout(resolve, 0)); h.emit(id, { type: "threadComplete", state: "working" })
  },
  agentAdoptRemoteExecution: async (_native, conversationId) => {
    h.adopts.push(conversationId)
    const data = library(), saved = data.rows.find((item: any) => item.conversationId === conversationId)
    if (saved) { const { migrationBlocked: _cleared, ...meta } = saved.meta; saved.meta = meta; saveLibrary(data) }
    h.remoteSkip.clear(); h.remoteWarnings = []
    return { protocolVersion: 4, catalogVersion: 1, serverAccountId: "acct-fixture", revision: 1, hostKey: hostKey(session), projects: [], warnings: [], next: null, rows: [] }
  },
  agentRemoteLibrary: async () => {
    if (!h.sharedMode) throw new Error("Remote library is unavailable in this fixture.")
    return { protocolVersion: 1, catalogVersion: 1, serverAccountId: "acct-fixture", revision: 1, hostKey: hostKey(session), projects: [], warnings: [...h.remoteWarnings], next: null,
      rows: [...h.shared.values()].filter(shared => !h.remoteSkip.has(shared.executionId)).map(shared => ({ conversationId: shared.conversationId, executionId: shared.executionId, cwd: "/srv/still", protocolVersion: 1, shared: structuredClone(shared) })) }
  },
  agentSharedOperation: async (_native, operation) => {
    h.sharedOps.push(structuredClone(operation))
    const current = h.shared.get(operation.executionId || "")
    if (operation.kind !== "read.advance" || !current) return { ok: false, code: "unsupported", message: "This fixture only models read.advance." }
    current.readThroughSeq = Math.max(current.readThroughSeq, Math.min(operation.readThroughSeq || 0, current.conversationSeq))
    current.revision += 1
    return { ok: true, current: structuredClone(current) }
  },
  agentSubagentReply: async (executionId, requestId, result, error) => { h.subagentReplies.push({ executionId, requestId, result, error }); if (!error) h.emit(executionId, { type: "subagentReply", subagentRequest: { requestId, input: {} } }) },
  agentClose: async id => { h.closes.push(id); snapshots.delete(id); sinks.delete(id) },
  agentRespondInput: async (id, requestId, answers) => {
    const row = snapshots.get(id)!, request = row.pendingInput
    if (!request || request.requestId !== requestId) throw new Error("This question is no longer pending")
    if (h.rejectResponse) throw new Error("Response could not be sent. Check the connection and retry.")
    if (h.deferResponse) await new Promise<void>(resolve => { h.releaseResponse = resolve })
    h.inputs.push({ requestId, answers }); row.pendingInput = undefined
    if (request) h.emit(id, { type: "requestOutcome", requestOutcome: { requestId, kind: "question", title: request.title, outcome: answers ? "answered" : "dismissed" } })
    h.emit(id, { type: "threadState", state: "working" })
    if (h.unknownResponse) throw new Error("Response acknowledgement was lost")
  },
  hasCredential: async () => !h.requireAuth,
  connect: async args => {
    h.connects.push(args)
    return { sessionId: `ssh-${h.connects.length}`, status: h.hostKeyMode !== "trusted" && !h.hostTrusted ? "connecting" : "connected" }
  },
  disconnect: async id => { h.disconnects.push(id); await mockBridge.disconnect(id) },
  subscribeToSession: async (_id, callback) => {
    if (h.hostKeyMode !== "trusted" && !h.hostTrusted) callback({ type: "hostKeyPrompt", prompt: { host: "dev.example.test", port: 22, keyType: "ssh-ed25519", fingerprint: "SHA256:explicit-test-fingerprint", opensshKey: "ssh-ed25519 synthetic-test-key", changed: h.hostKeyMode === "changed" } })
    return () => {}
  },
  status: async id => { h.statusCalls.push(id); return { status: h.hostKeyMode !== "trusted" && !h.hostTrusted ? "error" : "connected", lastError: h.hostKeyMode !== "trusted" && !h.hostTrusted ? { code: "host_key_unknown", message: "Verify the server identity" } : null } },
  trustHost: async () => { h.trustCalls++; h.hostTrusted = true },
  forgetHost: async () => { h.forgetCalls++; h.hostKeyMode = "unknown" },
})

const session = { id: "agent-fixture", name: "Development", host: "dev.example.test", port: 22, username: "dev", projectId: "still", workingDirectory: "/srv/still", authMethod: "ask" as const, remember: false, tmuxSession: "still-dev", createdAt: 0, updatedAt: 0 }
let gitSnapshotSequence = 0
function mockGitStatus(_nativeSessionId: string, cwd: string): AgentGitSnapshot {
  const base = { schemaVersion: 1 as const, snapshotId: `git-fixture-${++gitSnapshotSequence}`, hostKey: hostKey(session), cwd, observedAt: Date.now() }
  const result: AgentGitSnapshot = h.gitStatusState === "notRepository" ? { ...base, state: "notRepository", reason: "This folder is not inside a Git working tree." }
    : h.gitStatusState === "gitUnavailable" ? { ...base, state: "gitUnavailable", reason: "Git is unavailable on this server." }
      : { ...base, state: "ready", root: h.gitRoot, headOid: "a".repeat(40), branch: "main", detached: false, unborn: false, entries: structuredClone(h.gitEntries), truncated: h.gitTruncated }
  return result
}
function mockGitDiff(snapshotId: string, entryId: string, view: AgentGitView): AgentGitDiff {
  const state = h.gitDiffState
  const reason = state === "binary" ? "Binary content is not rendered as a text diff."
    : state === "stale" ? "The repository changed."
      : state === "conflict" ? "Resolve this merge conflict before reviewing a text diff."
        : state === "submodule" ? "Submodule contents are not traversed."
          : state === "symlink" ? "Symbolic link content is not followed."
            : state === "unsupportedPath" ? "This path cannot be safely opened as UTF-8 content."
              : "This diff exceeds the safe preview limit."
  return { snapshotId, entryId, view, observedAt: Date.now(), state,
    ...(state === "ready" ? { path: "spoofed/from/patch-header.ts", patch: h.gitPatch } : { path: "spoofed/from/patch-header.ts", reason }) }
}
if (preview && !localStorage.getItem(libraryKey)) saveLibrary(createAgentDemo(session))
if (preview && scenario) {
  const demo = createAgentDemo(session), row = demo.rows[0]
  row.configOptions = [
    { id:"model",name:"Model",type:"select",category:"model",currentValue:"anthropic/claude-sonnet-4",options:[{name:"Anthropic",options:[{value:"anthropic/claude-sonnet-4",name:"Claude Sonnet 4",description:"Everyday coding and collaboration"},{value:"anthropic/claude-opus-4",name:"Claude Opus 4",description:"Complex reasoning and architecture"}]},{name:"OpenAI",options:[{value:"openai/gpt-5",name:"GPT-5"}]},{name:"Google",options:[{value:"google/gemini-2.5-pro",name:"Gemini 2.5 Pro"}]}] },
    { id:"mode",name:"Agent",type:"select",category:"mode",currentValue:"build",options:[{value:"build",name:"Build",description:"Implement changes in your project"},{value:"plan",name:"Plan",description:"Explore and plan before making changes"}] },
    { id:"effort",name:"Reasoning",type:"select",category:"thought_level",currentValue:"medium",options:[{value:"low",name:"Low"},{value:"medium",name:"Medium"},{value:"high",name:"High"}] },
  ]
  row.state = "working"; row.turnActive = false
  if (explorerPreview) {
    const saved = demo.rows[4]
    saved.transcript.push({ type: "assistantChunk", sequence: ++saved.lastSequence, attemptId: saved.executionId, text: [
      "See [the guide](file:///srv/documentation/docs/New%20note.md#L12), `src/gone.ts:5`, and [the website](https://example.com/docs).",
      "Also see [`docs/label.md`](docs/actual.md) and [`src/web.ts`](https://example.com/source).",
      "Not a path: [network share](//somewhere/share), [other host](file://somewhere/share), [traversal](src/%2e%2e/%2e%2e/nope), or `cat src/file.ts`.",
      "```\nsrc/not-a-link.ts\n```",
    ].join("\n\n") })
  }
  if (scenario === "question") {
    row.meta.title = "Choose the implementation approach"
    const input = { requestId:"demo-question",title:"A couple of choices before I start",schema:{ properties:{ approach:{type:"string",title:"How should authentication work?",description:"I found an existing session layer. Which direction should I take?",oneOf:[{const:"existing",title:"Extend the existing session",description:"Keep the current sign-in flow and add token refresh."},{const:"oauth",title:"Add an OAuth provider",description:"Use a hosted identity provider instead."}]},checks:{type:"array",title:"What should I include?",items:{enum:["Unit tests","Integration tests","Setup documentation"]}},note:{type:"string",title:"Anything else I should know?"}},required:["approach"]} }
    row.pendingInput = input; row.state = "inputRequired"; row.turnActive = true
    row.transcript.push({type:"input",input,sequence:++row.lastSequence,attemptId:row.executionId})
  }
  if (scenario === "approval") {
    row.meta.title = "Review the requested operation"
    const permission = {requestId:"demo-permission",sessionId:row.agentSessionId!,toolCallId:"demo-checks",title:"Run the project’s checks",description:"The implementation is ready. I’d like to run the build and tests to check for regressions.",command:"npm run build\nnpm test",rawInput:{command:"npm run build && npm test",cwd:"/srv/still"},options:[{optionId:"reject",name:"Reject",kind:"reject_once"},{optionId:"allow",name:"Allow once",kind:"allow_once"}]}
    row.pendingPermission = permission; row.state = "inputRequired"; row.turnActive = true
    row.transcript.push({type:"permission",permission,sequence:++row.lastSequence,attemptId:row.executionId})
  }
  if (scenario === "todos") {
    const now=Date.now()
    row.meta.title = "Ship shared conversation Todos"
    row.state = "complete"; row.turnActive = false
    row.transcript.push(
      {type:"userMessage",messageId:"demo-todos-request",sequence:++row.lastSequence,attemptId:row.executionId,text:"Create a shared task list for this conversation and mark tasks Done as you complete them."},
      {type:"assistantChunk",messageId:"demo-todos-reply",sequence:++row.lastSequence,attemptId:row.executionId,text:"I added the ordered checklist below. The `still_todos` tool updates this list as I work; the app keeps it read-only. Todo completion tracks checklist progress, not whether a turn, test suite, or code change has finished."},
      {type:"threadComplete",sequence:++row.lastSequence,attemptId:row.executionId,state:"complete"},
    )
    row.todos = {protocolVersion:3,revision:6,activeId:"demo-todo-3",toolAvailable:true,available:true,items:[
      {id:"demo-todo-1",title:"Store todos durably per conversation",status:"completed",createdBy:"agent",updatedBy:"agent",startedAt:now-12000,completedAt:now,durationMs:12000},
      {id:"demo-todo-2",title:"Expose the shared list as `still_todos`",status:"completed",createdBy:"agent",updatedBy:"agent",startedAt:now-28000,completedAt:now,durationMs:28000},
      {id:"demo-todo-3",title:"Verify stale updates cannot overwrite newer work",status:"pending",createdBy:"agent",updatedBy:"agent",startedAt:now-64000,detail:"Checking revision conflicts and reconnect replay…"},
      {id:"demo-todo-4",title:"Run provider and Windows release checks",status:"pending",createdBy:"agent",updatedBy:"agent"},
    ]}
  }
  snapshots.set(row.executionId,structuredClone(row)); saveLibrary(demo)
}
const fullWorkspace = new URLSearchParams(location.search).has("workspace")
if (fullWorkspace) localStorage.setItem("still.m2.store.v1", JSON.stringify({ projects: [{id:"still",name:"Still",note:"",order:0}],sessions: new URLSearchParams(location.search).has("empty") ? [] : [session],order:{still:[session.id]},keys:[],settings:{confirmRemove:true,terminal:{fontSize:14,cursorStyle:"block",scrollback:5000}} }))
function AgentThreadProbe() {
  const rows = useAgentThreads()
  React.useEffect(() => { (window as any).agentThreadRows = rows }, [rows])
  return null
}
function PreviewLayoutControl() {
  const [layout, setLayout] = React.useState(() => {
    const requested = new URLSearchParams(location.search).get("layout")
    return requested === "chapters" || requested === "timeline" || requested === "split"
      ? requested
      : localStorage.getItem("still.agent-activity-layout") || "timeline"
  })
  React.useEffect(() => {
    document.documentElement.dataset.agentActivityLayout = layout
    localStorage.setItem("still.agent-activity-layout", layout)
  }, [layout])
  return <label className="agent-demo-layout-control">Chain layout
    <select aria-label="Choose activity layout" value={layout} onChange={event => setLayout(event.target.value)}>
      <option value="chapters">Chapters</option>
      <option value="timeline">Timeline</option>
      <option value="split">Split view</option>
    </select>
  </label>
}
function FixtureWorkspace() {
  const [transportId, setTransportId] = React.useState("ssh-fixture")
  const [connected, setConnected] = React.useState(true)
  const rows = useAgentThreads()
  const blockedId = React.useRef<string | undefined>(undefined)
  if (new URLSearchParams(location.search).has("blocked-sync") && !blockedId.current && rows.length) blockedId.current = rows[0].meta.id
  const syncIssues = blockedId.current ? [{ conversationId: blockedId.current, executionId: "server-replacement", reason: "The original history and draft were kept." }] : undefined
  h.replaceTransport = () => setTransportId(id => `${id}-replaced`)
  h.setConnected = setConnected
  return <><AgentThreadProbe /><AgentWorkspace session={session} sessions={[session]} transportId={transportId} connected={connected} syncIssues={syncIssues} syncNotice={syncIssues && <span>Library sync details fixture</span>} onReattach={row => reattachAgentThread(row.executionId,transportId)} onClose={() => { h.closed = true }} onStart={(id, options, onCreated) => startRemoteAgent("ssh-fixture", session.id, id, options, session, onCreated)} onCheck={(id, path) => mockCheck(id, path)} onCatalog={(agent, cwd, executable) => nativeBridge.agentCatalog("ssh-fixture", agent, cwd, executable)} onResolveFolder={cwd => nativeBridge.agentResolveFolder("ssh-fixture", cwd)} /></>
}
createRoot(document.getElementById("root")!).render(<React.StrictMode>{mobilePreview
  ? <React.Suspense fallback={<div className="mobile-loading">Opening the mobile preview…</div>}><MobileApp /></React.Suspense>
  : <>{preview && <header className="agent-demo-banner"><strong>Still · interactive preview</strong><span>Synthetic · no server connection</span><nav aria-label="Preview scenarios"><a href="?demo&scenario=models">Models</a><a href="?demo&scenario=question">Questions</a><a href="?demo&scenario=approval">Approvals</a><a href="?demo&scenario=todos">Todos</a><a href="/tests-agents/fixture.html">Blank workspace</a><PreviewLayoutControl /></nav></header>}{fullWorkspace ? <Workspace /> : <FixtureWorkspace />}</>}
</React.StrictMode>)
if (preview && scenario) {
  const observer = new MutationObserver(() => {
    const row = document.querySelector<HTMLButtonElement>('.agent-thread-open')
    if (!row) return
    observer.disconnect(); row.click()
    if (scenario === "models") requestAnimationFrame(() => document.querySelector<HTMLButtonElement>('.agent-model-trigger')?.click())
  })
  observer.observe(document.getElementById("root")!,{childList:true,subtree:true})
}
async function mockCheck(id?: string, path?: string) {
  const { nativeBridge } = await import("../src/bridge/nativeBridge")
  return nativeBridge.agentCheck("ssh-fixture", id, path)
}
