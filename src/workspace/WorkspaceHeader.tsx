import type { RefObject } from "react"
import { isTerminalPreview } from "../preview/mode"
import WorkspaceIcon from "./WorkspaceIcon"

export type Sort = "manual" | "recent" | "name"

/** Session-specific controls below the shared workspace bar. */
export default function WorkspaceHeader({
  q,
  setQ,
  sort,
  setSort,
  searchRef,
}: {
  q: string
  setQ: (q: string) => void
  sort: Sort
  setSort: (s: Sort) => void
  searchRef: RefObject<HTMLInputElement | null>
}) {
  return (
    <header>
      <div className="flex items-center gap-2">
        <h1 className="mr-auto font-serif text-[32px] leading-none tracking-tight text-white max-sm:sr-only">Sessions</h1>
        <div className="relative flex w-full items-center sm:max-w-[350px]">
          <span className="pointer-events-none absolute left-3 text-dim"><WorkspaceIcon name="search" /></span>
          <input
            ref={searchRef}
            value={q}
            onChange={(e) => setQ(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") {
                e.stopPropagation()
                setQ("")
                e.currentTarget.blur()
              }
            }}
            placeholder="Filter sessions…"
            aria-label="Search sessions"
            enterKeyHint="search"
            className={`h-9 min-w-0 flex-1 rounded-lg border border-white/10 bg-white/[0.035] pl-10 ${sort === "manual" ? "pr-8" : "pr-32"} text-[13px] text-fg transition-colors placeholder:text-dim focus:border-white/40`}
          />
          {sort !== "manual" && (
            <button type="button" onClick={() => setSort("manual")} aria-label={`Sorted by ${sort} — reset to manual`} className="absolute right-8 rounded border border-white/10 px-2 py-0.5 text-xs text-dim transition hover:border-white/25 hover:text-fg">
              {sort} ×
            </button>
          )}
          <kbd aria-hidden className="pointer-events-none absolute right-3 font-mono text-xs text-dim">/</kbd>
        </div>
        <button type="button" className="flex size-9 shrink-0 items-center justify-center rounded-lg text-dim hover:bg-white/10 hover:text-fg"
          aria-label={`Sort sessions: ${sort}`} title={`Sort: ${sort}. Cycle manual, recent, name`}
          onClick={() => setSort(sort === "manual" ? "recent" : sort === "recent" ? "name" : "manual")}>
          <WorkspaceIcon name="sort" />
        </button>
      </div>
      {isTerminalPreview() ? <p className="mt-2 text-xs text-dim">Terminal preview · local simulation</p> : null}
    </header>
  )
}
