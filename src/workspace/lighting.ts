import { useSyncExternalStore } from "react"

const key = "still.workspace.lighting"
const listeners = new Set<() => void>()

function initialLighting() {
  try {
    const stored = localStorage.getItem(key)
    if (stored && Number(stored) >= 0 && Number(stored) <= 100) return Number(stored)
  } catch { /* Storage may be disabled in the WebView. */ }
  return 78
}

let lighting = initialLighting()

export function setWorkspaceLighting(value: number) {
  lighting = value
  try { localStorage.setItem(key, String(value)) } catch { /* Use the session value. */ }
  listeners.forEach(notify => notify())
}

function subscribe(notify: () => void) {
  listeners.add(notify)
  return () => { listeners.delete(notify) }
}

export function useWorkspaceLighting() {
  return useSyncExternalStore(subscribe, () => lighting)
}
