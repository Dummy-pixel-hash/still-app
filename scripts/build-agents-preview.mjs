// Stage the renderer. Windows CI verifies and packages the local runtime separately.
import { execFileSync } from 'node:child_process'
import { cpSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const root = fileURLToPath(new URL('../', import.meta.url))
const t3 = path.resolve(process.env.STILL_T3_SOURCE || path.join(root, '../still-t3'))
const web = path.join(t3, 'apps/web')
const run = (cwd, entry, args, env = {}) => execFileSync(process.execPath, [path.join(cwd, 'node_modules', entry), ...args], {
  cwd, env: { ...process.env, ...env }, stdio: 'inherit',
})
const dest = path.join(root, 'src-tauri/.agents-ui')
if (process.env.STILL_AGENTS_USE_PREBUILT !== '1') {
  run(web, 'vite-plus/bin/vp', ['build', '--mode', 'still-panel'], { APP_VERSION: '0.1.14', T3CODE_WEB_SOURCEMAP: '0' })
  rmSync(dest, { recursive: true, force: true })
  mkdirSync(dest, { recursive: true })
  cpSync(path.join(web, 'dist-still-panel'), dest, { recursive: true })
  cpSync(path.join(root, 'public/workspace-silk.webp'), path.join(dest, 'still/workspace-silk.webp'))
  cpSync(path.join(root, 'public/agents/particle-aurora.svg'), path.join(dest, 'still/particle-aurora.svg'))
  cpSync(path.join(t3, 'LICENSE'), path.join(dest, 'T3-Code-MIT-LICENSE.txt'))
  for (const page of ['index.html', 'epub-preview.html']) {
    const entry = path.join(dest, page)
    let i = 0
    const html = readFileSync(entry, 'utf8').replace(/<script(\s[^>]*)?>([\s\S]*?)<\/script>/gi, (original, attrs = '', body) => {
      if (!body.trim() || /\bsrc=|type=["'](?:application\/json|importmap)/i.test(attrs)) return original
      const name = `${page.replace('.html', '')}-boot-${++i}.js`
      writeFileSync(path.join(dest, name), body)
      return `<script${attrs} src="/${name}"></script>`
    })
    writeFileSync(entry, html)
  }
} else if (!existsSync(path.join(dest, 'index.html')) || !existsSync(path.join(dest, 'T3-Code-MIT-LICENSE.txt'))) {
  throw new Error('Prebuilt Agents renderer or license is missing from src-tauri/.agents-ui')
}
if (!process.argv.includes('--assets-only')) {
  run(root, 'typescript/bin/tsc', ['--noEmit'])
  run(root, 'vite/bin/vite.js', ['build', '--mode', 'agents-preview'])
  // Preview packages must not ship remote design/dev scripts in the privileged terminal shell.
  const host = path.join(root, 'dist/index.html')
  writeFileSync(host, readFileSync(host, 'utf8').replace(/<script\b[^>]*\bsrc=["'](?:https?:)?\/\/[^"']+["'][^>]*>\s*<\/script>/gi, ''))
}
