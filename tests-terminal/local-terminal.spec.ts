import { expect, test } from "@playwright/test"

test("a Windows local terminal opens without SSH and receives its first prompt", async ({ page }) => {
  await page.goto("/tests-terminal/fixture.html?workspace&empty&local-terminal")
  await page.getByRole("button", { name: /new session/i }).first().click()
  const wizard = page.getByRole("dialog", { name: "New session" })
  await wizard.getByRole("button", { name: /local terminal on this pc/i }).click()
  await wizard.getByLabel("Shell", { exact: true }).selectOption("cmd")
  await wizard.getByLabel("Name (optional)").fill("Local CMD")
  await wizard.getByLabel("Working directory").fill("C:\\Users\\Test User")
  await wizard.getByRole("button", { name: /continue/i }).click()
  await expect(wizard.getByRole("button", { name: /save preset/i })).toHaveCount(0)
  await wizard.getByRole("button", { name: "Create & open" }).click()

  const textarea = page.locator('[data-overlay-root="solo"] .xterm-helper-textarea')
  await expect(textarea).toBeFocused()
  await expect.poll(() => page.evaluate(() => (window as any).harness.localCalls)).toEqual([
    { action: "connect", args: { shell: "cmd", workingDirectory: "C:\\Users\\Test User", cols: expect.any(Number), rows: expect.any(Number) } },
    { action: "start", id: "local-fixture" },
  ])
  await expect.poll(() => page.evaluate(() => (window as any).harness.term.buffer.active.getLine(0)?.translateToString(true).trimEnd())).toBe("Fixture local prompt>")
  await page.keyboard.type("ver")
  await expect.poll(() => page.evaluate(() => (window as any).harness.writesBySession.filter((write: { id: string }) => write.id === "local-fixture").flatMap((write: { bytes: number[] }) => write.bytes))).toEqual([118, 101, 114])
  const saved = await page.evaluate(() => JSON.parse(localStorage.getItem("still.m2.store.v1")!).sessions[0])
  expect(saved).toMatchObject({ name: "Local CMD", transport: "local", localShell: "cmd", host: "" })
})

test("an existing localhost session remains SSH and explains the local alternative", async ({ page }) => {
  await page.goto("/tests-terminal/fixture.html?workspace&local-terminal")
  await page.getByRole("button", { name: "Open Terminal A on localhost", exact: true }).click()
  await page.evaluate(() => (window as any).harness.fail("terminal-a", "TCP connect to localhost:22 failed: actively refused (os error 10061)"))
  await expect(page.getByText(/use New session → Local terminal on this PC/)).toBeVisible()
  expect(await page.evaluate(() => (window as any).harness.localCalls)).toEqual([])
})
