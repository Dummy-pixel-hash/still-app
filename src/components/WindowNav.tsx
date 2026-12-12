import { nativeBridge } from "../bridge/nativeBridge"

const MIN_PATH = "M6 15h12"
const MAX_PATH = "M6 6h12v12H6z"
const CLOSE_PATH = "M7 7l10 10M17 7L7 17"

/**
 * In-app window navigation: frameless-window controls rendered as a
 * compact cluster with a wide drag target. The React renderer
 * owns the visuals; the native layer only performs the window action.
 */
export default function WindowNav() {
  const run = async (fn: () => Promise<void>) => {
    try {
      await fn()
    } catch {
      // Browser/mock path: keep the shell usable without native runtime.
    }
  }

  const btn =
    "flex h-10 w-11 items-center justify-center text-still-dim transition-colors hover:bg-white/10 hover:text-still-fg"

  const icon =
    "h-[18px] w-[18px]"

  return (
    <div className="window-controls ml-2 flex items-center" data-tauri-drag-region>
      <div
        data-tauri-drag-region
        className="pointer-events-auto h-10 flex-1 cursor-default"
        aria-hidden
      />
      <button
        type="button"
        aria-label="Minimize"
        title="Minimize"
        className={`${btn} pointer-events-auto`}
        onClick={() => void run(() => nativeBridge.windowMinimize())}
      >
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth={1.8} strokeLinecap="round" className={icon} aria-hidden>
          <path d={MIN_PATH} />
        </svg>
      </button>
      <button
        type="button"
        aria-label="Maximize or restore"
        title="Maximize / restore"
        className={`${btn} pointer-events-auto`}
        onClick={() => void run(() => nativeBridge.windowToggleMaximize())}
      >
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth={1.8} strokeLinecap="round" strokeLinejoin="round" className={icon} aria-hidden>
          <path d={MAX_PATH} />
        </svg>
      </button>
      <button
        type="button"
        aria-label="Close"
        title="Close"
        className={`${btn} pointer-events-auto hover:!bg-[#ff4a4a]/15 hover:!text-[#ff6b6b]`}
        onClick={() => void run(() => nativeBridge.windowClose())}
      >
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth={1.8} strokeLinecap="round" className={icon} aria-hidden>
          <path d={CLOSE_PATH} />
        </svg>
      </button>
    </div>
  )
}
