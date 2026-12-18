/**
 * Smoke test for the codesearch OpenCode plugin.
 *
 * Runs the plugin against a mock OpenCode context and a mock codesearch MCP
 * server (streamable HTTP) so scope resolution, guidance injection, zero-hit
 * rescue, the nudge/prune/block guards (including prune fail-open while the
 * hub is down), compaction outlines, commands, the scope tool and the skill
 * registration are exercised end-to-end without a real model session.
 *
 * Run (Node >= 23.6 strips types natively):
 *   node test/smoke.ts
 * or:
 *   bun test/smoke.ts
 */

import assert from "node:assert/strict"
import http from "node:http"
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import plugin from "../codesearch.ts"

type Loose = Record<string, any>
type Hook = (event: Loose) => any

const HITS = [
  {
    chunk_id: 7,
    path: "my-service/src/uploader.ts",
    start_line: 41,
    end_line: 63,
    kind: "Function",
    signature: "function retryUpload(job: Job, attempt: number)",
  },
  {
    chunk_id: 9,
    path: "my-service/src/queue.ts",
    start_line: 12,
    end_line: 30,
    kind: "Class",
    signature: "class UploadQueue",
  },
]

const STATUS = {
  repos: [
    {
      alias: "my-service",
      project_path: "/work/my-service",
      total_chunks: 120,
      total_files: 30,
      model: "minilm-l6-q",
      lock_status: "warm",
    },
    {
      alias: "sibling-api",
      project_path: "/work/sibling-api",
      total_chunks: 0,
      total_files: 0,
      model: "unknown",
      lock_status: "available",
    },
  ],
  groups: { platform: ["my-service", "sibling-api"] },
  hub: { indexed: true, status: "ready" },
}

function startMockServer(): Promise<{
  url: string
  close: () => Promise<void>
  calls: Loose[]
  setIndexing: (value: boolean) => void
  indexingRequests: string[]
}> {
  const calls: Loose[] = []
  let indexing = false
  const indexingRequests: string[] = []
  const server = http.createServer((req, res) => {
    let body = ""
    req.on("data", (chunk) => (body += chunk))
    req.on("end", () => {
      if (req.url === "/healthz") {
        res.writeHead(200, { "content-type": "application/json" })
        res.end('{"status":"ok"}')
        return
      }
      if (req.url?.startsWith("/indexing")) {
        indexingRequests.push(new URL(req.url, "http://x").searchParams.get("path") ?? "")
        res.writeHead(200, { "content-type": "application/json" })
        res.end(JSON.stringify({ covered: true, alias: "my-service", indexing }))
        return
      }
      if (req.url !== "/mcp" || req.method !== "POST") {
        res.writeHead(404)
        res.end()
        return
      }
      let message: Loose
      try {
        message = JSON.parse(body) as Loose
      } catch {
        res.writeHead(400)
        res.end()
        return
      }
      const reply = (payload: Loose, session = false): void => {
        res.writeHead(200, {
          "content-type": "application/json",
          ...(session ? { "mcp-session-id": "smoke-session" } : {}),
        })
        res.end(JSON.stringify(payload))
      }
      if (message.method === "initialize") {
        reply(
          {
            jsonrpc: "2.0",
            id: message.id,
            result: {
              protocolVersion: message.params?.protocolVersion ?? "2025-06-18",
              capabilities: { tools: {} },
              serverInfo: { name: "mock-codesearch", version: "smoke" },
            },
          },
          true,
        )
        return
      }
      if (message.method === "notifications/initialized") {
        res.writeHead(202)
        res.end()
        return
      }
      if (message.method === "tools/call") {
        const name = String(message.params?.name ?? "")
        const args = (message.params?.arguments ?? {}) as Loose
        calls.push({ name, args })
        let payload: unknown = {}
        if (name === "status") {
          payload = STATUS
        } else if (name === "search") {
          const query = String(args.query ?? "").toLowerCase()
          payload = query.includes("none-at-all") ? { results: [] } : { results: HITS }
        } else if (name === "explore") {
          payload = [
            { chunk_id: 1, kind: "Function", signature: "function retryUpload(job: Job)", start_line: 40, end_line: 63 },
          ]
        }
        reply({
          jsonrpc: "2.0",
          id: message.id,
          result: { content: [{ type: "text", text: JSON.stringify(payload) }] },
        })
        return
      }
      reply({ jsonrpc: "2.0", id: message.id, result: {} })
    })
  })
  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const address = server.address()
      const port = typeof address === "object" && address ? address.port : 0
      resolve({
        url: `http://127.0.0.1:${port}/mcp`,
        close: () =>
          new Promise((done) => {
            server.close(() => done(undefined))
          }),
        calls,
        setIndexing: (value: boolean) => {
          indexing = value
        },
        indexingRequests,
      })
    })
  })
}

function makeCtx(directory: string) {
  const hooks: Record<string, Hook[]> = {}
  const toolHooks: Record<string, Hook[]> = {}
  const tools: Loose[] = []
  const commands: Loose[] = []
  const skills: Loose[] = []
  const prompts: string[] = []
  const eventQueue: Loose[] = []
  let eventWake: (() => void) | undefined

  const context: Loose = {
    app: { version: "smoke" },
    location: { directory },
    session: {
      hook: async (name: string, callback: Hook) => {
        ;(hooks[name] ||= []).push(callback)
        return { dispose: async () => {} }
      },
      prompt: async (input: Loose) => {
        prompts.push(String(input.text ?? ""))
        return {}
      },
    },
    tool: {
      hook: async (name: string, callback: Hook) => {
        ;(toolHooks[name] ||= []).push(callback)
        return { dispose: async () => {} }
      },
      transform: async (callback: (editor: Loose) => void) => {
        callback({
          namespace: () => {},
          add: (tool: Loose) => tools.push(tool),
          get: () => undefined,
          update: () => {},
        })
        return { dispose: async () => {} }
      },
    },
    command: {
      transform: async (callback: (editor: Loose) => void) => {
        callback({ add: (command: Loose) => commands.push(command) })
        return { dispose: async () => {} }
      },
    },
    skill: {
      transform: async (callback: (editor: Loose) => void) => {
        callback({
          add: (skill: Loose) => skills.push(skill),
          get: () => undefined,
          update: () => {},
        })
        return { dispose: async () => {} }
      },
    },
    mcp: { list: async () => [] },
    event: {
      subscribe: async function* (options?: { signal?: AbortSignal }) {
        const signal = options?.signal
        while (!signal?.aborted) {
          if (!eventQueue.length) {
            await new Promise<void>((resolve) => {
              eventWake = resolve
              signal?.addEventListener("abort", () => resolve(), { once: true })
            })
          }
          while (eventQueue.length) yield eventQueue.shift() as Loose
        }
      },
    },
  }

  return {
    context,
    hooks,
    toolHooks,
    tools,
    commands,
    skills,
    prompts,
    emit: (event: Loose) => {
      eventQueue.push(event)
      const wake = eventWake
      eventWake = undefined
      wake?.()
    },
  }
}

async function setupPlugin(directory: string) {
  const app = makeCtx(directory)
  const cleanup = await plugin.setup(app.context as any)
  return { app, cleanup }
}

function userMessage(sessionID: string, messageID: string, text: string): Loose {
  return {
    sessionID,
    system: [],
    tools: { grep: {}, glob: {}, read: {} },
    messages: [{ info: { role: "user", id: messageID }, parts: [{ type: "text", text }] }],
  }
}

async function main(): Promise<void> {
  const mock = await startMockServer()
  const tmp = mkdtempSync(join(tmpdir(), "codesearch-plugin-smoke-"))

  // Umbrella registration fixture: a registered PARENT with a nested git repo
  // under it (the kcharts registration shape).
  const nestedParent = mkdtempSync(join(tmpdir(), "codesearch-plugin-nested-"))
  const nestedChild = join(nestedParent, "druid")
  mkdirSync(join(nestedChild, ".git"), { recursive: true })

  const reposPath = join(tmp, "repos.json")
  writeFileSync(
    reposPath,
    JSON.stringify({
      repos: { "my-service": "/work/my-service", "sibling-api": "/work/sibling-api", "nested-parent": nestedParent },
      groups: { platform: ["my-service", "sibling-api"] },
    }),
  )
  const configPath = join(tmp, "codesearch.json")
  writeFileSync(
    configPath,
    JSON.stringify({
      url: "",
      guards: { mode: "nudge" },
      log: { guards: false, rescue: false, health: false, commands: false, scope: false, recall: false },
    }),
  )

  process.env.CODESEARCH_CONFIG = configPath
  process.env.CODESEARCH_REPOS_CONFIG = reposPath
  process.env.CODESEARCH_URL = mock.url
  process.env.CODESEARCH_PLUGIN_HEALTH = "0"
  delete process.env.CODESEARCH_PLUGIN_GUARDS

  /* ---------------- nudge mode (explicit config) ---------------- */

  const one = await setupPlugin("/work/my-service")
  assert.ok(one.app.hooks.context?.length === 1, "context hook registered")
  assert.ok(one.app.toolHooks["execute.before"]?.length === 1, "execute.before hook registered")
  assert.ok(one.app.toolHooks["execute.after"]?.length === 1, "execute.after hook registered")
  assert.ok(one.app.hooks.compaction?.length === 1, "compaction hook registered")
  assert.deepEqual(
    one.app.commands.map((c) => c.name).sort(),
    ["codesearch", "codesearch-index", "codesearch-status"],
    "commands registered",
  )
  assert.equal(one.app.tools.length, 1, "scope tool registered")
  assert.equal(one.app.tools[0].name, "codesearch_scope")
  assert.equal(one.app.skills.length, 1, "skill registered")
  assert.equal(one.app.skills[0].id, "codesearch")

  // Guidance + scope injection, once per session.
  const first = userMessage("s1", "m1", "Where is the upload retried after a failure?")
  await one.app.hooks.context[0](first)
  const injected = first.system.map((p: Loose) => p.text).join("\n")
  assert.match(injected, /project "my-service"/, "scope line names the resolved project")
  assert.match(injected, /group: "platform"/, "scope line lists groups")
  assert.match(injected, /codesearch/, "guidance is injected")
  assert.ok(first.tools.grep, "nudge mode keeps grep visible")

  const second = userMessage("s1", "m2", "And where is it queued?")
  await one.app.hooks.context[0](second)
  assert.equal(second.system.length, 0, "session mode injects once per session")

  const duplicate = userMessage("s1", "m1", "Where is the upload retried after a failure?")
  await one.app.hooks.context[0](duplicate)
  assert.equal(duplicate.system.length, 0, "the same user message never injects twice")

  // ast-grep routing is gated on the request's tool map: absent tools stay
  // silent, exposed tools get one routing line.
  assert.doesNotMatch(injected, /ast[-_]grep/, "no ast-grep mention without ast-grep tools")
  const withAstGrep = userMessage("s1-ast", "ag1", "Migrate the call sites")
  withAstGrep.tools.ast_grep_search = {}
  withAstGrep.tools.ast_grep_edit = {}
  await one.app.hooks.context[0](withAstGrep)
  const astGrepGuidance = withAstGrep.system.map((p: Loose) => p.text).join("\n")
  assert.match(astGrepGuidance, /ast_grep_search/, "guidance names ast-grep tools when the host exposes them")
  assert.match(astGrepGuidance, /ast_grep_edit/, "guidance names the rewrite tool too")

  // A nested git repo under a registered umbrella project: the session must be
  // told that the index belongs to the parent and that a repo-local add fixes
  // it. This is the kcharts/druid registration mistake (parent indexed, child
  // repos below it).
  const nested = await setupPlugin(nestedChild)
  const nestedMsg = userMessage("s-nested", "n1", "Where are the Druid ingestion specs?")
  await nested.app.hooks.context[0](nestedMsg)
  const nestedInjected = nestedMsg.system.map((p: Loose) => p.text).join("\n")
  assert.match(nestedInjected, /project "nested-parent"/, "the umbrella alias still covers the child")
  assert.match(nestedInjected, /its own git repository/, "child git repo under an umbrella is called out")
  assert.match(nestedInjected, /codesearch index add \./, "the warning names the repo-local fix")
  await nested.cleanup()

  // Zero-hit rescue turns an empty grep into codesearch hits.
  const rescueEvent: Loose = {
    tool: "grep",
    status: "completed",
    sessionID: "s1",
    callID: "c1",
    input: { pattern: "retryUpload" },
    result: { output: "" },
  }
  await one.app.toolHooks["execute.after"][0](rescueEvent)
  assert.match(String(rescueEvent.result.output), /codesearch/, "rescue appends a codesearch section")
  assert.match(String(rescueEvent.result.output), /uploader\.ts/, "rescue includes index hits")

  // A successful grep gets a one-time nudge per session.
  const nudgeEvent: Loose = {
    tool: "grep",
    status: "completed",
    sessionID: "s1",
    callID: "c2",
    input: { pattern: "queue" },
    result: { output: "src/queue.ts:1:const queue = []", metadata: { count: 1 } },
  }
  await one.app.toolHooks["execute.after"][0](nudgeEvent)
  assert.match(String(nudgeEvent.result.output), /tip:/, "first successful grep is nudged")
  const nudgeAgain: Loose = { ...nudgeEvent, callID: "c3", result: { output: "hit", metadata: { count: 1 } } }
  await one.app.toolHooks["execute.after"][0](nudgeAgain)
  assert.doesNotMatch(String(nudgeAgain.result.output), /tip:/, "the nudge fires once per session")

  // Bash escape hatch in NUDGE mode: the grep runs and the after-hook appends
  // the one-time tip. The guard's job here is "try codesearch first", not
  // "block grep" — denying greps at call time was the reported friction.
  const bashBefore = one.app.toolHooks["execute.before"][0]
  await bashBefore({ tool: "bash", input: { command: 'grep -rn "new Uri" --include="*.cs" .' }, sessionID: "s1-bash" })
  const bashAfter: Loose = {
    tool: "bash",
    status: "completed",
    sessionID: "s1-bash",
    callID: "b2",
    input: { command: 'grep -rn "new Uri" --include="*.cs" .' },
    result: { output: "src/x.cs:12:new Uri(...)" },
  }
  await one.app.toolHooks["execute.after"][0](bashAfter)
  assert.match(String(bashAfter.result.output), /tip:/, "nudge mode allows the shell grep and appends the tip")
  assert.match(String(bashAfter.result.output), /project "my-service"/, "the tip names the repo that covers the target")

  // A tip aimed at another indexed repo names THAT repo, not the session's.
  const crossAfter: Loose = {
    tool: "bash",
    status: "completed",
    sessionID: "s1-bash-cross",
    callID: "b3",
    input: { command: 'grep -rn "image:" .', workdir: "/work/sibling-api" },
    result: { output: "" },
  }
  await one.app.toolHooks["execute.after"][0](crossAfter)
  assert.match(String(crossAfter.result.output), /sibling-api/, "the tip names the repo the command actually targets")
  await bashBefore({ tool: "bash", input: { command: "cargo build --release" }, sessionID: "s1" })
  await bashBefore({ tool: "read", input: { path: "x.ts" }, sessionID: "s1" })

  // Scope follows the COMMAND, not the session: a pipe filter reads no files,
  // and a grep aimed outside every index is not a code search of one. This is
  // the kcharts/druid misfire. (These pass before any deny logic runs, so they
  // hold in every mode.)
  await bashBefore({
    tool: "bash",
    input: { command: "find . -type f | grep -v '^./.git/' | sort" },
    sessionID: "s1",
  })
  await bashBefore({
    tool: "bash",
    input: { command: 'grep -rn "image:" docs/', workdir: "/tmp/opencode/codesearch-docs" },
    sessionID: "s1",
  })
  await bashBefore({
    tool: "bash",
    input: { command: "cd /tmp/opencode/codesearch-docs && grep -n kafka configuration.md" },
    sessionID: "s1",
  })
  await bashBefore({
    tool: "bash",
    input: { command: 'grep -l "apache/druid" /work/my-service/superset/* 2>/dev/null' },
    sessionID: "s1",
  })

  // Kill switch: CODESEARCH_PLUGIN_BASH_GUARD=0 disables the tip.
  process.env.CODESEARCH_PLUGIN_BASH_GUARD = "0"
  const bashOff = await setupPlugin("/work/my-service")
  await bashOff.app.toolHooks["execute.before"][0]({ tool: "bash", input: { command: "grep -rn x ." }, sessionID: "sb1" })
  const bashOffAfter: Loose = {
    tool: "bash",
    status: "completed",
    sessionID: "sb1",
    callID: "b1",
    input: { command: "grep -rn x ." },
    result: { output: "match" },
  }
  await bashOff.app.toolHooks["execute.after"][0](bashOffAfter)
  assert.doesNotMatch(String(bashOffAfter.result.output), /tip:/, "kill switch disables the bash nudge too")
  await bashOff.cleanup()
  delete process.env.CODESEARCH_PLUGIN_BASH_GUARD

  // Regression canary for the DEFAULTS leak: without resolveSettings'
  // structuredClone(DEFAULTS), the env=0 mutation above poisons the shared
  // DEFAULTS.guards for every LATER plugin in this process, silently killing
  // the bash tip. A fresh plugin with the env var gone must still nudge.
  const bashRestored = await setupPlugin("/work/my-service")
  const restoredAfter: Loose = {
    tool: "bash",
    status: "completed",
    sessionID: "sb2",
    callID: "b2",
    input: { command: "grep -rn x ." },
    result: { output: "match" },
  }
  await bashRestored.app.toolHooks["execute.after"][0](restoredAfter)
  assert.match(String(restoredAfter.result.output), /tip:/, "guards.bash is restored for later plugins (no DEFAULTS leak)")
  await bashRestored.cleanup()

  // guards.mode "off" registers no tool hooks at all — bash denial included.
  process.env.CODESEARCH_PLUGIN_GUARDS = "off"
  const guardsOff = await setupPlugin("/work/my-service")
  assert.equal(guardsOff.app.toolHooks["execute.before"], undefined, "mode off registers no execute.before hook")
  assert.equal(guardsOff.app.toolHooks["execute.after"], undefined, "mode off registers no execute.after hook")
  await guardsOff.cleanup()
  delete process.env.CODESEARCH_PLUGIN_GUARDS

  /* ---------------- deny guards (CODESEARCH_DENY_GUARDS=1) ---------------- */

  // Off by default: the same kill command passes untouched.
  const denyDefault = await setupPlugin("/work/my-service")
  await denyDefault.app.toolHooks["execute.before"][0]({
    tool: "bash",
    input: { command: "taskkill /F /IM codesearch.exe" },
    sessionID: "dg0",
  })
  await denyDefault.cleanup()

  // Switched on: the kill is denied, naming the rule and the instead path.
  process.env.CODESEARCH_DENY_GUARDS = "1"
  const denyOn = await setupPlugin("/work/my-service")
  let denyErr = ""
  try {
    await denyOn.app.toolHooks["execute.before"][0]({
      tool: "bash",
      input: { command: "taskkill /F /IM codesearch.exe" },
      sessionID: "dg1",
    })
  } catch (err) {
    denyErr = String(err)
  }
  assert.match(denyErr, /deny-guard \(kill\)/, "the kill rule denies and names itself")
  assert.match(denyErr, /codesearch index rm/, "the denial names the instead path")
  // The sanctioned removal stays allowed.
  await denyOn.app.toolHooks["execute.before"][0]({
    tool: "bash",
    input: { command: "codesearch index rm /work/my-service" },
    sessionID: "dg2",
  })
  await denyOn.cleanup()

  // The deny rules are independent of the grep-policy switches: a disabled
  // bash guard does not whitelist a serve kill.
  process.env.CODESEARCH_PLUGIN_BASH_GUARD = "0"
  const denyBashOff = await setupPlugin("/work/my-service")
  let bashOffErr = ""
  try {
    await denyBashOff.app.toolHooks["execute.before"][0]({
      tool: "bash",
      input: { command: "taskkill /F /IM codesearch.exe" },
      sessionID: "dg5",
    })
  } catch (err) {
    bashOffErr = String(err)
  }
  assert.match(bashOffErr, /deny-guard \(kill\)/, "deny rules ignore the bash kill switch")
  await denyBashOff.cleanup()
  delete process.env.CODESEARCH_PLUGIN_BASH_GUARD

  // Self-protection is independent of guards.mode: the hook registers even in
  // "off" mode and still denies, while ordinary greps stay untouched.
  process.env.CODESEARCH_PLUGIN_GUARDS = "off"
  const denyOffMode = await setupPlugin("/work/my-service")
  assert.ok(
    denyOffMode.app.toolHooks["execute.before"]?.length === 1,
    "deny guards register execute.before even in mode off",
  )
  assert.equal(
    denyOffMode.app.toolHooks["execute.after"],
    undefined,
    "mode off still registers no execute.after hook",
  )
  await denyOffMode.app.toolHooks["execute.before"][0]({
    tool: "bash",
    input: { command: "grep -rn x ." },
    sessionID: "dg3",
  })
  let serveErr = ""
  try {
    await denyOffMode.app.toolHooks["execute.before"][0]({
      tool: "bash",
      input: { command: "codesearch serve --quiet" },
      sessionID: "dg4",
    })
  } catch (err) {
    serveErr = String(err)
  }
  assert.match(serveErr, /deny-guard \(serve\)/, "the serve rule denies in mode off too")
  await denyOffMode.cleanup()
  delete process.env.CODESEARCH_PLUGIN_GUARDS
  delete process.env.CODESEARCH_DENY_GUARDS

  // Compaction assist: recently edited files become explore outlines, and the
  // target sent to the server must be project-relative. Regression guard: an
  // alias-prefix strip left absolute targets that could never match on
  // Windows, where the plugin lowercases paths but the server strips them
  // case-sensitively — a silent compaction no-op.
  one.app.emit({ type: "file.edited", data: { file: "/work/my-service/src/uploader.ts" } })
  await new Promise((resolve) => setTimeout(resolve, 150))
  const compactionEvent: Loose = { system: [] }
  await one.app.hooks.compaction[0](compactionEvent)
  const compacted = compactionEvent.system.map((p: Loose) => p.text).join("\n")
  assert.match(compacted, /src\/uploader\.ts/, "compaction outline names the relative file")
  const exploreCall = mock.calls.filter((c) => c.name === "explore").at(-1)
  assert.ok(exploreCall, "compaction asked the server for an outline")
  assert.equal(
    exploreCall!.args.target,
    "src/uploader.ts",
    "compaction passes the project-relative target, not an absolute/alias-prefixed path",
  )

  // Scope tool reports the resolved project and index state.
  const scopeResult = (await one.app.tools[0].execute({}, {})) as { content: string }
  const scopeInfo = JSON.parse(scopeResult.content)
  assert.equal(scopeInfo.project, "my-service")
  assert.equal(scopeInfo.indexed, true)
  assert.equal(scopeInfo.chunks, 120)

  // Commands resolve and deliver results through session.prompt.
  const searchCommand = one.app.commands.find((c) => c.name === "codesearch")
  assert.ok(searchCommand)
  await searchCommand.execute({ sessionID: "s1", prompt: { text: "upload retry" } })
  assert.match(one.app.prompts.at(-1) ?? "", /uploader\.ts/, "/codesearch injects hits")

  const statusCommand = one.app.commands.find((c) => c.name === "codesearch-status")
  assert.ok(statusCommand)
  await statusCommand.execute({ sessionID: "s1", prompt: { text: "" } })
  assert.match(one.app.prompts.at(-1) ?? "", /project: my-service/, "/codesearch-status reports scope")

  await one.cleanup()

  /* ---------------- prune mode ---------------- */

  process.env.CODESEARCH_PLUGIN_GUARDS = "prune"
  const pruned = await setupPlugin("/work/my-service")
  // Prune only engages once the startup health probe has confirmed the hub is
  // reachable; poll with fresh sessions instead of racing the probe (the
  // guidance is injected once per session, so each attempt needs its own).
  let prunedEvent: Loose | undefined
  for (let i = 0; i < 30 && !prunedEvent; i++) {
    const candidate = userMessage(`s2-${i}`, `p${i}`, "How does the uploader work?")
    await pruned.app.hooks.context[0](candidate)
    if (candidate.tools.grep === undefined) prunedEvent = candidate
    else await new Promise((r) => setTimeout(r, 100))
  }
  assert.ok(prunedEvent, "prune engages once the hub is reachable")
  assert.equal(prunedEvent!.tools.grep, undefined, "prune removes grep")
  assert.equal(prunedEvent!.tools.glob, undefined, "prune removes glob")
  assert.ok(prunedEvent!.tools.read, "prune keeps unrelated tools")
  assert.match(prunedEvent!.system.map((p: Loose) => p.text).join("\n"), /intentionally unavailable/)
  // Prune hides the native tools, so a shell grep is still denied: otherwise
  // the shell is a trivial bypass of the hiding.
  let pruneBash = ""
  try {
    await pruned.app.toolHooks["execute.before"][0]({ tool: "bash", input: { command: "grep -rn x ." }, sessionID: "s2" })
  } catch (err) {
    pruneBash = String(err)
  }
  assert.match(pruneBash, /shell grep is blocked/, "prune denies shell grep too (no bypass of the hiding)")
  await pruned.cleanup()

  /* ---------------- missing config file: the default is prune ---------------- */

  // The installed-but-unconfigured gap: no settings file at all must not
  // degrade the guard to advisory nudge — the plugin default enforces.
  const userConfig = process.env.CODESEARCH_CONFIG
  process.env.CODESEARCH_CONFIG = join(tmp, "absent-codesearch.json")
  delete process.env.CODESEARCH_PLUGIN_GUARDS
  const defaulted = await setupPlugin("/work/my-service")
  let defaultEvent: Loose | undefined
  for (let i = 0; i < 30 && !defaultEvent; i++) {
    const candidate = userMessage(`sd-${i}`, `dq${i}`, "How does the uploader work?")
    await defaulted.app.hooks.context[0](candidate)
    if (candidate.tools.grep === undefined) defaultEvent = candidate
    else await new Promise((r) => setTimeout(r, 100))
  }
  assert.ok(defaultEvent, "the missing-config default engages prune once the hub is reachable")
  assert.equal(defaultEvent!.tools.grep, undefined, "missing-config default removes grep")
  assert.equal(defaultEvent!.tools.glob, undefined, "missing-config default removes glob")
  assert.ok(defaultEvent!.tools.read, "missing-config default keeps unrelated tools")
  let defaultBash = ""
  try {
    await defaulted.app.toolHooks["execute.before"][0]({ tool: "bash", input: { command: "grep -rn x ." }, sessionID: "sd" })
  } catch (err) {
    defaultBash = String(err)
  }
  assert.match(defaultBash, /shell grep is blocked/, "missing-config default denies the shell bypass too")
  await defaulted.cleanup()
  process.env.CODESEARCH_CONFIG = userConfig

  /* ---------------- block mode (fail-open everywhere else) ---------------- */

  process.env.CODESEARCH_PLUGIN_GUARDS = "block"
  const blocked = await setupPlugin("/work/my-service")
  const before = blocked.app.toolHooks["execute.before"][0]
  let threw = ""
  for (let i = 0; i < 30 && !threw; i++) {
    try {
      await before({ tool: "grep", input: { pattern: "x" }, sessionID: "s3" })
    } catch (err) {
      threw = String(err)
    }
    if (!threw) await new Promise((r) => setTimeout(r, 100))
  }
  assert.match(threw, /codesearch/, "block mode denies grep once the hub is reachable")
  assert.match(threw, /project "my-service"/, "denial names the project scope to use")
  assert.doesNotMatch(threw, /ast[-_]grep/, "denial omits ast-grep when the session never exposed it")

  // Native Grep follows its own path operand, exactly like the bash guard:
  // another indexed repo is denied by ITS alias, and a path outside every
  // index is allowed even though the session sits in a covered repo.
  let nativeThrew = ""
  try {
    await before({ tool: "grep", input: { pattern: "x", path: "/work/sibling-api/src" }, sessionID: "s3" })
  } catch (err) {
    nativeThrew = String(err)
  }
  assert.match(nativeThrew, /sibling-api/, "native grep denial names the target repo, not the session repo")
  await before({ tool: "grep", input: { pattern: "x", path: "/tmp/opencode/codesearch-docs" }, sessionID: "s3" })

  // Shell grep in block mode: denied for a covered target, denied by the
  // TARGET's alias for another repo, allowed for filters and outside paths.
  let bashBlocked = ""
  try {
    await before({ tool: "bash", input: { command: "grep -rn x ." }, sessionID: "s3" })
  } catch (err) {
    bashBlocked = String(err)
  }
  assert.match(bashBlocked, /shell grep is blocked/, "block mode denies shells grep on a covered target")
  assert.match(bashBlocked, /project "my-service"/, "block-mode shell denial names the covering project")
  let blockCross = ""
  try {
    await before({ tool: "bash", input: { command: 'grep -rn "image:" .', workdir: "/work/sibling-api" }, sessionID: "s3" })
  } catch (err) {
    blockCross = String(err)
  }
  assert.match(blockCross, /sibling-api/, "block-mode shell denial follows the target, not the session")
  await before({ tool: "bash", input: { command: "find . -type f | grep -v x | sort" }, sessionID: "s3" })
  await before({ tool: "bash", input: { command: "grep -rn x .", workdir: "/tmp/elsewhere" }, sessionID: "s3" })

  // md/log exemption: a docs/log target is allowed outright — native file
  // path, md-narrowed directory search and shell operand alike — while a
  // mixed md/code command stays guarded.
  await before({ tool: "grep", input: { pattern: "x", path: "/work/my-service/README.md" }, sessionID: "s3" })
  await before({ tool: "grep", input: { pattern: "x", path: "/work/my-service/docs", include: "*.md" }, sessionID: "s3" })
  // A dot-only cwd spelling is a directory target, not a file.
  await before({ tool: "grep", input: { pattern: "x", path: "/work/my-service/.", include: "*.md" }, sessionID: "s3" })
  await before({ tool: "bash", input: { command: "grep -n TODO README.md" }, sessionID: "s3" })
  let mixedBlocked = ""
  try {
    await before({ tool: "bash", input: { command: "grep -n x README.md src/" }, sessionID: "s3" })
  } catch (err) {
    mixedBlocked = String(err)
  }
  assert.match(mixedBlocked, /shell grep is blocked/, "mixed md/code targets stay guarded")
  assert.match(mixedBlocked, /\.md\/\.log files/, "denial names the md/log allowance")

  // Sanctioned greps must not get the post-hoc bypass tip either: the
  // after-hook leaves an md/log grep's output untouched. Distinct session
  // IDs so each assertion discriminates independently of the other's
  // one-time-per-session marking.
  const mdNativeAfter: Loose = {
    tool: "grep",
    status: "completed",
    sessionID: "s3-md-native",
    callID: "g-md",
    input: { pattern: "x", path: "/work/my-service/README.md" },
    result: { output: "README.md:1: x" },
  }
  await blocked.app.toolHooks["execute.after"][0](mdNativeAfter)
  assert.doesNotMatch(String(mdNativeAfter.result.output), /tip:/, "sanctioned native md grep gets no tip")
  const mdBashAfter: Loose = {
    tool: "bash",
    status: "completed",
    sessionID: "s3-md-bash",
    callID: "b-md",
    input: { command: "grep -n TODO README.md" },
    result: { output: "README.md:1: TODO" },
  }
  await blocked.app.toolHooks["execute.after"][0](mdBashAfter)
  assert.doesNotMatch(String(mdBashAfter.result.output), /tip:/, "sanctioned md shell grep gets no bypass tip")

  // An extension-less FILE operand is guarded even with an md include: the
  // searcher reads an explicit file regardless of the glob, so the stat
  // decides file-vs-dir, not the spelling. nested-parent is a real dir.
  writeFileSync(join(nestedParent, "Makefile"), "all:\n\t@echo hi\n")
  let makefileBlocked = ""
  try {
    await before({
      tool: "grep",
      input: { pattern: "x", path: join(nestedParent, "Makefile"), include: "*.md" },
      sessionID: "s3",
    })
  } catch (err) {
    makefileBlocked = String(err)
  }
  assert.match(makefileBlocked, /codesearch/, "extension-less file operand stays guarded despite the md include")
  // Its directory stays exempt: the stat says directory.
  await before({ tool: "grep", input: { pattern: "x", path: nestedParent, include: "*.md" }, sessionID: "s3" })

  // A sanctioned docs grep that legitimately returns nothing gets no rescue
  // promotion either — empty is a normal outcome for docs. The code sibling
  // proves the promotion mechanism itself still fires.
  const mdRescueAfter: Loose = {
    tool: "grep",
    status: "completed",
    sessionID: "s3-md-rescue",
    callID: "g-md-empty",
    input: { pattern: "deprecated", path: "/work/my-service/README.md" },
    result: { output: "" },
  }
  await blocked.app.toolHooks["execute.after"][0](mdRescueAfter)
  assert.doesNotMatch(
    String(mdRescueAfter.result.output),
    /\[codesearch\]/,
    "sanctioned md grep with no hits gets no rescue promotion",
  )
  const codeRescueAfter: Loose = {
    tool: "grep",
    status: "completed",
    sessionID: "s3-code-rescue",
    callID: "g-code-empty",
    input: { pattern: "deprecated", path: "/work/my-service/src" },
    result: { output: "" },
  }
  await blocked.app.toolHooks["execute.after"][0](codeRescueAfter)
  assert.match(
    String(codeRescueAfter.result.output),
    /\[codesearch\]/,
    "code grep with no hits still gets the rescue promotion",
  )

  // The same denial names ast-grep once the session's tool map has it.
  const astBlocked = await setupPlugin("/work/my-service")
  const astContext = userMessage("s6", "agb1", "Migrate the call sites")
  astContext.tools.ast_grep_search = {}
  astContext.tools.ast_grep_edit = {}
  await astBlocked.app.hooks.context[0](astContext)
  let astThrew = ""
  for (let i = 0; i < 30 && !astThrew; i++) {
    try {
      await astBlocked.app.toolHooks["execute.before"][0]({ tool: "grep", input: { pattern: "x" }, sessionID: "s6" })
    } catch (err) {
      astThrew = String(err)
    }
    if (!astThrew) await new Promise((r) => setTimeout(r, 100))
  }
  assert.match(astThrew, /ast_grep_search/, "denial names ast-grep tools when the host exposes them")
  await astBlocked.cleanup()

  const uncovered = await setupPlugin("/work/unregistered")
  await uncovered.app.toolHooks["execute.before"][0]({ tool: "grep", input: {}, sessionID: "s4" })
  await uncovered.cleanup()
  await blocked.cleanup()

  /* ---------------- block mode waits out a rebuild ---------------- */

  // The mock answers GET /indexing: a covered, LIVE repo that is mid-rebuild
  // must not deny while the guard can wait. First past the cap (grep opens),
  // then once the rebuild lands (deny — codesearch will answer). Pins the
  // wiring: the probe must name the project path, not some other target.
  process.env.CODESEARCH_PLUGIN_REBUILD_WAIT_MS = "300"
  mock.setIndexing(true)
  const rebuild = await setupPlugin("/work/my-service")
  const rebuildBefore = rebuild.app.toolHooks["execute.before"][0]
  // Race the startup health probe: calls before it lands return instantly
  // fail-open (the guard refuses to act on an unknown hub); the first
  // /indexing hit from THIS instance (baseline = earlier sections' probes)
  // marks the guard as hot.
  const probeBaseline = mock.indexingRequests.length
  for (let i = 0; i < 30 && mock.indexingRequests.length === probeBaseline; i++) {
    await rebuildBefore({ tool: "grep", input: { pattern: "x" }, sessionID: "s7-warm" })
    await new Promise((r) => setTimeout(r, 100))
  }
  assert.ok(mock.indexingRequests.length > probeBaseline, "the guard probes /indexing once the hub probed ok")
  const rebuildStart = Date.now()
  await rebuildBefore({ tool: "grep", input: { pattern: "x" }, sessionID: "s7" })
  const waited = Date.now() - rebuildStart
  assert.ok(waited >= 250, `cap expiry opens the escape hatch mid-rebuild (took ${waited}ms)`)
  assert.ok(waited < 5000, "cap expiry does not hang the call")
  assert.equal(mock.indexingRequests.at(-1), "/work/my-service", "the probe asks /indexing for the project path")

  mock.setIndexing(false)
  let rebuildThrew = ""
  try {
    await rebuildBefore({ tool: "grep", input: { pattern: "x" }, sessionID: "s8" })
  } catch (err) {
    rebuildThrew = String(err)
  }
  assert.match(rebuildThrew, /project "my-service"/, "deny fires once the rebuild lands")
  assert.equal(mock.indexingRequests.at(-1), "/work/my-service", "the settled probe targets the project path too")
  delete process.env.CODESEARCH_PLUGIN_REBUILD_WAIT_MS
  await rebuild.cleanup()

  /* ---------------- prune fails open while the hub is down ---------------- */

  process.env.CODESEARCH_PLUGIN_GUARDS = "prune"
  process.env.CODESEARCH_URL = "http://127.0.0.1:1/mcp"
  const downPrune = await setupPlugin("/work/my-service")
  // Let the startup probe fail (connection refused) so health settles on down.
  await new Promise((resolve) => setTimeout(resolve, 300))
  const downEvent = userMessage("s5", "d1", "Where is the uploader?")
  await downPrune.app.hooks.context[0](downEvent)
  assert.ok(downEvent.tools.grep, "prune keeps grep visible while the hub is down")
  assert.ok(downEvent.tools.glob, "prune keeps glob visible while the hub is down")
  assert.match(
    downEvent.system.map((p: Loose) => p.text).join("\n"),
    /unreachable|acceptable fallback/,
    "guidance names the grep/glob fallback while the hub is down",
  )

  // Bash escape hatch fails open while the hub is down, and — matching the
  // "grep is an acceptable fallback until it recovers" guidance — no tip is
  // appended: suggesting codesearch when codesearch is unreachable is noise.
  const downBash: Loose = {
    tool: "bash",
    status: "completed",
    sessionID: "s5b",
    callID: "db1",
    input: { command: "grep -rn TODO ." },
    result: { output: "src/x.ts:1: TODO" },
  }
  await downPrune.app.toolHooks["execute.before"][0](downBash)
  await downPrune.app.toolHooks["execute.after"][0](downBash)
  assert.doesNotMatch(
    String(downBash.result.output),
    /tip: raw shell grep/,
    "no tip while the hub is down (grep is the fallback then)",
  )
  await downPrune.cleanup()
  process.env.CODESEARCH_URL = mock.url

  delete process.env.CODESEARCH_PLUGIN_GUARDS
  // Give any in-flight startup probe a moment before the mock hub disappears.
  await new Promise((resolve) => setTimeout(resolve, 200))
  await mock.close()
  console.log("smoke: OK")
}

await main()
