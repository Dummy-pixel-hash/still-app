import { expect, test, type Page } from "@playwright/test"

const project = { cwd: "/srv/still", hostKey: JSON.stringify(["dev.example.test", 22, "dev"]), nativeSessionId: "ssh-fixture" }
const actions = (page: Page) => page.evaluate(() => (window as any).agentFixture.explorerCalls.filter((call: { action: string }) => call.action !== "status"))

test.beforeEach(async ({ page }) => {
  await page.route("**/live.js?*", route => route.abort())
  await page.emulateMedia({ reducedMotion: "reduce" })
  await page.goto("/tests-agents/fixture.html?demo&scenario=conversation&explorer")
  await expect(page.locator(".agent-message-assistant").first()).toBeVisible()
})

test("confirms the project drive, reuses it, and disconnects only that drive", async ({ page }) => {
  const open = page.getByRole("button", { name: "Open in Explorer", exact: true })
  await open.click()
  const setup = page.getByRole("dialog", { name: "Open in Explorer" })
  await expect(setup).toContainText("dev@dev.example.test")
  await expect(setup).toContainText("/srv/still")
  await expect(setup).toContainText("changes them on the server")
  expect(await actions(page)).toEqual([{ ...project, action: "open", path: undefined }])
  await page.keyboard.press("Escape")
  await expect(setup).toHaveCount(0)
  await expect(open).toBeFocused()

  await open.press("Enter")
  await page.evaluate(() => { (window as any).agentFixture.explorerInstallMissing = true })
  await setup.getByRole("button", { name: "Mount and open" }).click()
  await expect(setup.getByRole("alert")).toHaveText("Install WinFsp and SSHFS-Win, then try again.")
  await page.evaluate(() => { (window as any).agentFixture.explorerInstallMissing = false })
  await setup.getByRole("button", { name: "Mount and open" }).click()
  await expect(setup).toHaveCount(0)
  const disconnect = page.getByRole("button", { name: "Disconnect remote drive Z:" })
  await expect(disconnect).toBeVisible()
  await open.click()
  await expect(setup).toHaveCount(0)
  await disconnect.click()
  const eject = page.getByRole("dialog", { name: "Disconnect remote drive?" })
  await expect(eject).toContainText("Save and close files on Z:")
  await eject.getByRole("button", { name: "Disconnect drive" }).click()
  await expect(disconnect).toHaveCount(0)
  expect((await actions(page)).map((call: { action: string }) => call.action)).toEqual(["open", "open", "mount", "mount", "open", "disconnect"])
  expect(await page.evaluate(() => (window as any).agentFixture.disconnects)).toEqual([])
})

test("uses the saved conversation's folder for chat paths and never opens arbitrary URLs as files", async ({ page }) => {
  await page.getByRole("button", { name: /^Write the setup guide ·/ }).click()
  const file = page.getByRole("button", { name: "the guide", exact: true })
  await file.click()
  const setup = page.getByRole("dialog", { name: "Open in Explorer" })
  await expect(setup).toContainText("/srv/documentation/docs/New note.md")
  await setup.getByRole("button", { name: "Mount and open" }).click()
  await expect(setup).toHaveCount(0)
  expect((await actions(page)).at(-1)).toEqual({ ...project, cwd: "/srv/documentation", action: "mount", path: "/srv/documentation/docs/New note.md" })

  const missing = page.getByRole("button", { name: "src/gone.ts:5", exact: true })
  await missing.press("Enter")
  await expect(page.locator(".agent-link-feedback")).toContainText("This path no longer exists on the server.")
  expect((await actions(page)).at(-1)).toEqual({ ...project, cwd: "/srv/documentation", action: "open", path: "src/gone.ts" })
  await expect(page.getByRole("button", { name: /network share|other host|traversal|not-a-link|cat src/ })).toHaveCount(0)
  await page.getByRole("link", { name: "the website" }).click({ modifiers: ["Control"] })
  expect(await page.evaluate(() => (window as any).agentFixture.external)).toEqual(["https://example.com/docs"])

  await page.evaluate(() => (window as any).agentFixture.setConnected(false))
  await file.click()
  await expect(page.getByText("Connect to this project’s server before opening Explorer.")).toBeVisible()
  expect((await actions(page)).length).toBe(3)
})

test("formatted link labels never override their destination or start a second action", async ({ page }) => {
  await page.getByRole("button", { name: /^Write the setup guide ·/ }).click()
  await page.getByText("src/web.ts", { exact: true }).click({ modifiers: ["Control"] })
  expect(await page.evaluate(() => (window as any).agentFixture.external)).toEqual(["https://example.com/source"])
  expect(await actions(page)).toEqual([])
  await page.getByText("docs/label.md", { exact: true }).click()
  await expect(page.getByRole("dialog", { name: "Open in Explorer" })).toContainText("docs/actual.md")
  expect((await actions(page)).map((call: { path: string }) => call.path)).toEqual(["docs/actual.md"])
})

test("the normal browser preview does not advertise the native drive", async ({ page }) => {
  await page.goto("/tests-agents/fixture.html?demo&scenario=conversation")
  await expect(page.locator(".agent-message-assistant").first()).toBeVisible()
  await expect(page.getByRole("button", { name: "Open in Explorer", exact: true })).toHaveCount(0)
})
