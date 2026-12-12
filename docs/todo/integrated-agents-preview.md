# Still Workspace Preview — T3 inside Still

The desktop preview embeds the branded T3 web client **inside the terminal window**. Switch between **Agents** and **Terminals** in the top bar or press **Ctrl+Shift+A**. The terminal workspace stays mounted. When opened from a terminal card, a separate session button opens that terminal and a previously visited T3 thread is remembered per card. On first use, choose the environment and project explicitly; an SSH alias is not a T3 environment ID.

Commands and Settings open the current workspace's controls. **New thread** uses T3's sidebar action; without a paired computer it opens Connections first. Change **Terminals → Settings → General → Workspace lighting** to adjust the silk and particles on both default dark surfaces. Custom agent themes keep their own backgrounds.

## Getting started (Windows ARM64)

Extract the entire integrated ZIP to its own folder. Keep `still-agents/`, `still-local/` and `WebView2Loader.dll` (if present) beside `still-workspace-preview.exe`. This unsigned preview requires Microsoft Edge WebView2 and uses a separate profile. It is an unofficial integration based on T3 Code, not affiliated with T3 Tools, Inc.

1. Open **Agents → This machine** to start and pair the included local host. Allow local network access if prompted. You can also choose **Settings → Environments → Add environment → Local environment → This machine**. Use **Remote link** there for a separate computer with a running T3 server and its own pairing URL. Both can be saved together.
2. Open a project on the paired host. Under the right panel choose **Files**, then open a file. No drive mapping needed.
3. Start a thread. Drag the small handle at the sidebar's right edge. Keyboard: Tab to **Resize Sidebar**, use Left/Right (16px) or Shift+Left/Right (48px); double-click restores the default. On phones and narrow windows the existing drawer is used instead.
4. Return to Terminals, then open Agents the same way again. Check the previous thread, its history and your chosen width. Disconnect and reconnect the laptop network and repeat.

Local mode starts the included T3 CLI v0.1.14 on `127.0.0.1` only and stores its data under the preview's local app data directory. Install and sign into the coding provider you want to use. Switching to Terminals leaves the local host running. Closing Still stops the local host and its running agents; remote jobs stay on their own computer. Opening Agents again starts the saved local host unless you disabled or removed its environment. If local startup fails, check the extracted `still-local` folder and close other running copies of the preview.

## Build

Use sibling `still-app` and branded `still-t3` checkouts (or `STILL_T3_SOURCE` to point at the fork). Install Still's usual Tauri/Rust platform prerequisites plus Node and pnpm as pinned by the T3 checkout. Install T3 dependencies (`vp i --frozen-lockfile`) and Still dependencies (`npm ci`). From `still-app` run `npm run desktop:agents`. The build hook compiles the real `still-panel` Vite target and stages only its output and license as resources. For development run `npm run agents:prepare` then `npm run tauri -- dev --config src-tauri/tauri.agents-preview.conf.json`.

Windows ARM64 CI checks the pinned host archive digest, exercises the native launcher, verifies both executable architectures and places the extracted runtime next to Still. For a manual Windows build, place the matching `t3.exe` and its adjacent runtime files in `still-local/` beside the executable. Only the preview configuration selects the embedded panel. Do not publish it through the stable Still updater.
