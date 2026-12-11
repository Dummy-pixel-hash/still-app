# Still Workspace Preview — T3 inside Still

The desktop preview replaces the existing Agents entry with the branded T3 web client **inside the terminal window**. Select **Agents** (or press **Ctrl+Shift+A**); use **← Terminals** or the shortcut to return. The terminal workspace stays mounted. When opened from a terminal card, the back button names that session and a previously visited T3 thread is remembered per card. On first use, choose the environment and project explicitly; an SSH alias is not a T3 environment ID.

## Laptop check (Windows x64)

Extract the entire integrated ZIP to its own folder, keep `still-agents/` and `WebView2Loader.dll` beside `still-workspace-preview.exe`, and launch the executable. Requires the Microsoft Edge WebView2 runtime. This unsigned preview has its own application identifier; update it manually.

1. Open Agents → **Open Environments** → **Add environment**. Paste a fresh direct pairing URL from the running T3 host on your private network. Allow local network access if prompted. Pair once in this WebView profile. This first embedded build uses direct server pairing, not Clerk/T3 Connect, Electron SSH provisioning, or the existing preview's credentials.
2. Open a project on the paired host. Under the right panel choose **Files**, then open a file. No drive mapping needed.
3. Start a thread. Drag the small handle at the sidebar's right edge. Keyboard: Tab to **Resize Sidebar**, use Left/Right (16px) or Shift+Left/Right (48px); double-click restores the default. On phones and narrow windows the existing drawer is used instead.
4. Return to Terminals, then open Agents the same way again. Check the previous thread, its history and your chosen width. Disconnect and reconnect the laptop network and repeat.

The renderer and fonts are local resources, loaded only on first entering the panel. Dismissing the panel removes its iframe, subscriptions and workers. No additional Electron runtime or local T3 backend is packaged or launched. Running turns belong to the remote T3 host. Legacy Still history is left in the original install, not converted.

## Build

Use sibling `still-app` and branded `still-t3` checkouts (or `STILL_T3_SOURCE` to point at the fork). Install Still's usual Tauri/Rust platform prerequisites plus Node and pnpm as pinned by the T3 checkout. Install T3 dependencies (`vp i --frozen-lockfile`) and Still dependencies (`npm ci`). From `still-app` run `npm run desktop:agents`. The build hook compiles the real `still-panel` Vite target and stages only its output and license as resources. For development run `npm run agents:prepare` then `npm run tauri -- dev --config src-tauri/tauri.agents-preview.conf.json`.

The normal desktop and mobile build configurations remain available; only this preview mode selects the embedded panel. Do not publish it through the stable Still updater. Actual laptop idle drain, OS webview compatibility and long-running session behavior must be measured on target hardware.
