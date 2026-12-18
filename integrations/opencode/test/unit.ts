/**
 * Unit tests for the codesearch OpenCode plugin's pure helpers and the health
 * runner. Complements test/smoke.ts, which exercises the plugin end-to-end
 * against a mock OpenCode host and a mock codesearch MCP server.
 *
 * Run (Node >= 23.6 strips types natively):
 *   node test/unit.ts
 * or:
 *   npm run unit
 */

import assert from "node:assert/strict"
import http from "node:http"
import type { AddressInfo } from "node:net"
import {
  allMdLogTargets,
  astGrepToolNames,
  denyGuardMessage,
  denyGuardViolation,
  filterRestrictsToMdLog,
  HealthRunner,
  isMdLogPath,
  shellGrepTargets,
  stripJsonc,
  waitRebuildSettled,
} from "../codesearch.ts"

type Loose = Record<string, any>

/* ------------------------------------------------------------------ *
 * stripJsonc
 * ------------------------------------------------------------------ */

function testStripJsonc(): void {
  // Plain JSON passes through unchanged and still parses.
  const plain = '{"a":1,"b":[1,2],"c":"x"}'
  assert.equal(stripJsonc(plain), plain, "plain JSON is unchanged")
  assert.deepEqual(JSON.parse(stripJsonc(plain)), JSON.parse(plain))

  // Line comments (leading, trailing, at EOF) are removed.
  assert.deepEqual(JSON.parse(stripJsonc('{\n  // note\n  "a": 1 // tail\n}\n')), { a: 1 })
  assert.deepEqual(JSON.parse(stripJsonc('{"a":1} // done')), { a: 1 }, "comment at EOF without newline")

  // Block comments, including inline and multi-line.
  assert.deepEqual(JSON.parse(stripJsonc('{/* one */"a":/* two\nlines */1}')), { a: 1 })

  // Comment markers inside strings are data, not comments.
  assert.deepEqual(
    JSON.parse(stripJsonc('{"url":"http://example.com/a//b","glob":"/* literal */"}')),
    { url: "http://example.com/a//b", glob: "/* literal */" },
  )

  // Escaped quotes do not terminate the string early.
  assert.deepEqual(JSON.parse(stripJsonc('{"s":"a\\"//not-a-comment"}')), { s: 'a"//not-a-comment' })

  // Trailing commas in objects and arrays are dropped.
  assert.deepEqual(JSON.parse(stripJsonc('{\n "a": [1, 2,],\n "b": {"c": 3,},\n}')), {
    a: [1, 2],
    b: { c: 3 },
  })

  // Regression: a trailing comma may be followed by a comment before the
  // closing bracket ("a": 1, // last member \n }). Comments must be skipped
  // while looking ahead, not mistaken for the next member.
  assert.deepEqual(JSON.parse(stripJsonc('{"a": 1, // last member\n}')), { a: 1 })
  assert.deepEqual(JSON.parse(stripJsonc('{"a": [1, /* c */ ]}')), { a: [1] })

  // A comma followed by a real member is preserved.
  assert.deepEqual(JSON.parse(stripJsonc('{"a":1, "b":2}')), { a: 1, b: 2 })

  // CRLF line comments terminate at the newline, not at a literal \r.
  assert.deepEqual(JSON.parse(stripJsonc('{\r\n  // note\r\n  "a": 1\r\n}\r\n')), { a: 1 })
}

/* ------------------------------------------------------------------ *
 * astGrepToolNames
 * ------------------------------------------------------------------ */

function testAstGrepToolNames(): void {
  assert.deepEqual(astGrepToolNames(undefined), [], "no tool map is silent")
  assert.deepEqual(astGrepToolNames(null), [], "null tool map is silent")
  assert.deepEqual(astGrepToolNames("ast_grep_search"), [], "non-object maps are ignored")
  assert.deepEqual(astGrepToolNames({ grep: {}, glob: {}, read: {} }), [], "non-ast-grep tools are ignored")
  assert.deepEqual(
    astGrepToolNames({ read: {}, ast_grep_search: {}, ast_grep_edit: {}, "ast-grep_search": {} }),
    ["ast_grep_search", "ast_grep_edit", "ast-grep_search"],
    "ast-grep-shaped names are returned in tool-map order",
  )
}

/* ------------------------------------------------------------------ *
 * HealthRunner
 * ------------------------------------------------------------------ */

function healthSettings(overrides: Loose = {}): Loose {
  return {
    mcpServer: "codesearch",
    health: {
      enabled: true,
      intervalMs: 40,
      initialDelayMs: 10,
      maxBackoffMs: 80,
      reconnect: true,
      reloadMinIntervalMs: 300_000,
      autoStart: false,
      startCommand: "",
      ...overrides,
    },
  }
}

async function waitFor(predicate: () => boolean, what: string, timeoutMs = 4000): Promise<void> {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (predicate()) return
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
  throw new Error(`timed out waiting for ${what}`)
}

/** Minimal /healthz server that counts probes, can stop/restart in place, and
 * can hold responses so a probe can be kept in flight deterministically. */
async function startHealthServer(port = 0) {
  let count = 0
  let hold = false
  let pending: Array<() => void> = []
  const make = () =>
    http.createServer((_req, res) => {
      count += 1
      const respond = () => {
        res.writeHead(200, { "content-type": "application/json" })
        res.end('{"status":"ok"}')
      }
      if (hold) pending.push(respond)
      else respond()
    })
  let server = make()
  await new Promise<void>((resolve) => server.listen(port, "127.0.0.1", resolve))
  const actual = (server.address() as AddressInfo).port
  return {
    url: `http://127.0.0.1:${actual}/mcp`,
    hits: () => count,
    pendingProbes: () => pending.length,
    hold: (value: boolean) => {
      hold = value
    },
    release: () => {
      const waiting = pending
      pending = []
      for (const respond of waiting) respond()
    },
    close: () => new Promise<void>((resolve) => server.close(() => resolve())),
    restart: async () => {
      server = make()
      await new Promise<void>((resolve) => server.listen(actual, "127.0.0.1", resolve))
    },
  }
}

async function testHealthRunner(): Promise<void> {
  const hub = await startHealthServer()
  const logs: string[] = []
  const warnings: string[] = []
  const log = (...args: unknown[]) => logs.push(args.join(" "))
  const warn = (...args: unknown[]) => warnings.push(args.join(" "))

  // probe() reflects reachability in state and lastError.
  {
    const runner = new HealthRunner({} as any, hub.url, healthSettings() as any, () => {}, log, warn)
    await runner.probe()
    assert.equal(runner.state, "ok", "probe marks a reachable hub ok")
    assert.equal(runner.lastError, "", "ok state clears lastError")
    await hub.close()
    await runner.probe()
    assert.equal(runner.state, "down", "probe marks an unreachable hub down")
    assert.ok(runner.lastError.length > 0, "down state records the error")
    assert.ok(
      warnings.some((line) => /hub unreachable/.test(line)),
      "the first down transition is warned about",
    )
    runner.stop()
  }

  // start() probes after the initial delay, backs off while down, asks the
  // host to reload failed MCP servers, and reports recovery exactly once.
  {
    await hub.restart()
    let reloads = 0
    let recovered = 0
    const reloadLogPositions: number[] = []
    const ctx = {
      mcp: {
        reload: async () => {
          reloadLogPositions.push(logs.length)
          reloads += 1
        },
      },
    }
    const runner = new HealthRunner(
      ctx as any,
      hub.url,
      healthSettings() as any,
      () => {
        recovered += 1
      },
      log,
      warn,
    )
    runner.start()
    await waitFor(() => runner.state === "ok", "the initial probe to mark the hub ok")
    await hub.close()
    await waitFor(() => runner.state === "down", "the hub to be detected down")
    await waitFor(() => reloads >= 1, "the reconnect reload call")
    await hub.restart()
    await waitFor(() => runner.state === "ok", "the hub to be detected recovered")
    await waitFor(() => recovered === 1, "the recovery callback")
    assert.ok(
      logs.some((line) => /hub recovered/.test(line)),
      "recovery is logged",
    )
    // Down ticks reload on their own schedule, so a bare reload count cannot
    // pin the recovery path; a reload logged AFTER the recovery line can.
    const recoveredAt = logs.findIndex((line) => /hub recovered/.test(line))
    assert.ok(
      reloadLogPositions.some((pos) => pos > recoveredAt),
      "a reload fires after the recovery log, not just while down",
    )
    // stop() must latch: even a probe that is already in flight must not
    // reschedule another one afterwards.
    hub.hold(true)
    await waitFor(() => hub.pendingProbes() >= 1, "an in-flight probe to hold")
    const hitsAtStop = hub.hits()
    runner.stop()
    hub.release()
    await new Promise((resolve) => setTimeout(resolve, 250))
    assert.equal(hub.hits(), hitsAtStop, "stop() halts probing, including from an in-flight tick")
    hub.hold(false)
    hub.release()
  }

  // While the hub is healthy, a failed MCP server is repaired via list() +
  // reload, rate-limited; a connected server is left alone.
  {
    let reloads = 0
    let servers: Loose = { data: [{ name: "codesearch", status: { status: "failed", error: "exit 255" } }] }
    const ctx = {
      mcp: {
        list: async () => servers,
        reload: async () => {
          reloads += 1
        },
      },
    }
    const runner = new HealthRunner(ctx as any, hub.url, healthSettings() as any, () => {}, log, warn)
    runner.start()
    await waitFor(() => reloads >= 1, "a reload for the failed server status")
    assert.ok(
      warnings.some((line) => /reports failed/.test(line)),
      "the failed status is warned about",
    )
    const afterFirst = reloads
    await new Promise((resolve) => setTimeout(resolve, 250))
    assert.equal(reloads, afterFirst, "the reload rate limit blocks immediate repeats")
    runner.stop()

    let reloadsOk = 0
    const ctxOk = {
      mcp: {
        list: async () => ({ data: [{ name: "codesearch", status: { status: "connected" } }] }),
        reload: async () => {
          reloadsOk += 1
        },
      },
    }
    const runnerOk = new HealthRunner(ctxOk as any, hub.url, healthSettings() as any, () => {}, log, warn)
    runnerOk.start()
    await new Promise((resolve) => setTimeout(resolve, 250))
    assert.equal(reloadsOk, 0, "a connected server is never reloaded")
    runnerOk.stop()
  }

  // Fail-open guards: a missing server entry and a rejecting list() both
  // leave the MCP alone.
  {
    let reloadsEmpty = 0
    const ctxEmpty = {
      mcp: {
        list: async () => ({ data: [] }),
        reload: async () => {
          reloadsEmpty += 1
        },
      },
    }
    const runnerEmpty = new HealthRunner(ctxEmpty as any, hub.url, healthSettings() as any, () => {}, log, warn)
    runnerEmpty.start()
    await new Promise((resolve) => setTimeout(resolve, 250))
    assert.equal(reloadsEmpty, 0, "a missing server entry never reloads")
    runnerEmpty.stop()

    let reloadsThrow = 0
    const ctxThrow = {
      mcp: {
        list: async () => {
          throw new Error("list unavailable")
        },
        reload: async () => {
          reloadsThrow += 1
        },
      },
    }
    const runnerThrow = new HealthRunner(ctxThrow as any, hub.url, healthSettings() as any, () => {}, log, warn)
    runnerThrow.start()
    await new Promise((resolve) => setTimeout(resolve, 250))
    assert.equal(reloadsThrow, 0, "a rejecting list() fails open without reloading")
    runnerThrow.stop()
  }

  // health.reconnect=false gates the healthy-state check too: no warn, no
  // reload, even when the server reports failed.
  {
    const warnsBefore = warnings.length
    let reloadsOff = 0
    const ctxOff = {
      mcp: {
        list: async () => ({ data: [{ name: "codesearch", status: { status: "failed", error: "exit 255" } }] }),
        reload: async () => {
          reloadsOff += 1
        },
      },
    }
    const runnerOff = new HealthRunner(
      ctxOff as any,
      hub.url,
      healthSettings({ reconnect: false }) as any,
      () => {},
      log,
      warn,
    )
    runnerOff.start()
    await new Promise((resolve) => setTimeout(resolve, 250))
    assert.equal(reloadsOff, 0, "reconnect=false never reloads from the healthy check")
    assert.ok(
      !warnings.slice(warnsBefore).some((line) => /reports failed/.test(line)),
      "reconnect=false never warns about a failed server status",
    )
    runnerOff.stop()
  }

  // start() is a no-op when health probing is disabled.
  {
    // Let the previous block's last in-flight probe land before the
    // snapshot, or its hit can tick the count over after it.
    await new Promise((resolve) => setTimeout(resolve, 60))
    const hits = hub.hits()
    const runner = new HealthRunner(
      {} as any,
      hub.url,
      healthSettings({ enabled: false }) as any,
      () => {},
      log,
      warn,
    )
    runner.start()
    await new Promise((resolve) => setTimeout(resolve, 120))
    assert.equal(hub.hits(), hits, "disabled health never probes")
    assert.equal(runner.state, "unknown", "state stays unknown while disabled")
    runner.stop()
  }

  await hub.close()
}

/* ------------------------------------------------------------------ *
 * shellGrepTargets — which files a shell grep will read, if any
 * ------------------------------------------------------------------ */

function testShellGrepTargets(): void {
  const cases: Array<[string, string[]]> = [
    // A real code search over the working directory.
    ['grep -rn "new Uri" --include="*.cs" .', ["/repo"]],
    ["rg pattern src/", ["/repo/src"]],
    ["egrep -i foo bar.txt", ["/repo/bar.txt"]],
    ["git grep -n TODO", ["/repo"]],
    ["/usr/bin/grep -i x file", ["/repo/file"]],
    ["timeout 5 grep -r x .", ["/repo"]],
    ["sudo grep -rn x .", ["/repo"]],
    ["env FOO=1 grep -n x f", ["/repo/f"]],
    ["grep --include=*.yaml -rn image", ["/repo"]],
    ["grep -e foo -e bar src/", ["/repo/src"]],
    ["grep -f patterns.txt src/", ["/repo/src"]],
    ["grep -rn \"two words\" src/", ["/repo/src"]],
    ["grep -r foo ../other/src", ["/other/src"]],
    ["git -C sub grep todo", ["/repo"]],
    ["grep -n x C:/other/f.cs", ["C:/other/f.cs"]],
    ["for k in a b; do grep -n \"$k\" docs.md; done", ["/repo/docs.md"]],
    ["wc -l a && grep -rn \"is_(None)\" audits/", ["/repo/audits"]],
    ["cd /tmp/x && grep -n kafka docs.md", ["/tmp/x/docs.md"]],
    // Redirections are not path operands: `2>/dev/null` used to be resolved
    // as a target and blamed on a project that had nothing to do with it.
    ['grep -l "apache/druid" /repo/superset/* 2>/dev/null', ["/repo/superset/*"]],
    ["grep -rn x . > out.txt", ["/repo"]],
    ["grep -rn x . >>/tmp/log 2>&1", ["/repo"]],
    ["grep -rn x < /tmp/input.txt", []], // input redirect = a stream, like a pipe
    ["grep -rn x . 2>&1 | head -3", ["/repo"]],
    ["echo `grep -rn foo src/`", ["/repo/src"]],
    ["echo $(grep -rn foo src/)", ["/repo/src"]],
    ['echo "$(grep -rn foo src/)"', ["/repo/src"]],
    // grep behind xargs: stdin becomes file arguments, so this DOES read files.
    ["find . -name '*.cs' | xargs grep -n foo", ["/repo"]],
    // A bare grep with no operand reads stdin, but the intent is the base dir.
    ["grep -v x", ["/repo"]],
    // Pure stream filters: nothing on disk is read, so nothing is a target.
    ["cat f | grep -i bar", []],
    ["find . -type f | grep -v '^./.git/' | sort", []],
    ["git log --oneline | grep -i fix", []],
    ["echo hi | grep -q x && true", []],
    // Not grep invocations at all.
    ['echo "grep is slow, use codesearch"', []],
    ["cargo build --release", []],
    ["progress --all", []],
    ["rgx = /ab/", []],
    ["", []],
  ]
  for (const [command, expected] of cases) {
    assert.deepEqual(shellGrepTargets(command, "/repo"), expected, `targets for: ${command}`)
  }
  // Only `win32` treats mount forms as drives; on a POSIX host both are real
  // absolute paths the registry also stores as such.
  if (process.platform !== "win32") {
    assert.deepEqual(shellGrepTargets("grep -rn x /c/WorkArea/app/src", "/repo"), ["/c/WorkArea/app/src"])
    assert.deepEqual(shellGrepTargets("grep -rn x /mnt/c/WorkArea/app", "/repo"), ["/mnt/c/WorkArea/app"])
  }
  assert.deepEqual(shellGrepTargets("grep -rn x", ""), [], "no working directory means no base target")
}

/** The win32-only resolution rules, exercised on any host by pinning the
 * platform: case-preserving targets (review finding 1) and Git Bash / WSL
 * mount forms resolving to the drive they name (finding 2). */
function testShellGrepTargetsWin32(): void {
  const original = Object.getOwnPropertyDescriptor(process, "platform")
  Object.defineProperty(process, "platform", { value: "win32", configurable: true })
  try {
    const cases: Array<[string, string, string[]]> = [
      // Targets keep their case; they are shown to the user and asserted here.
      ["grep -n x C:/other/f.cs", "C:/WorkArea/app", ["C:/other/f.cs"]],
      ["grep -rn TODO src/", "C:/WorkArea/App", ["C:/WorkArea/App/src"]],
      // No operand: the printed target is the base, also case-intact.
      ["grep -rn TODO", "C:/WorkArea/App", ["C:/WorkArea/App"]],
      // Git Bash mount form.
      ["grep -rn x /c/WorkArea/app/src", "C:/WorkArea/app", ["C:/WorkArea/app/src"]],
      // The Windows extended-length prefix is stripped before resolution.
      ["grep -rn x '\\\\?\\C:/WorkArea/app'", "C:/WorkArea/app", ["C:/WorkArea/app"]],
      // WSL-style literal reaching a Windows shell.
      ["grep -rn x /mnt/d/WorkArea/app", "C:/WorkArea/app", ["D:/WorkArea/app"]],
      // A `cd` into a mount form moves the base the same way.
      ["cd /c/WorkArea/app && grep -n kafka docs.md", "C:/elsewhere", ["C:/WorkArea/app/docs.md"]],
    ]
    for (const [command, base, expected] of cases) {
      assert.deepEqual(shellGrepTargets(command, base), expected, `win32 targets for: ${command}`)
    }
  } finally {
    if (original) Object.defineProperty(process, "platform", original)
  }
}

/* ------------------------------------------------------------------ *
 * md/log exemption — grep on docs and logs is allowed outright
 * ------------------------------------------------------------------ */

function testMdLogExemption(): void {
  for (const yes of ["README.md", "C:/logs/app.LOG", "notes.Md", "/repo/build/*.log", "/repo/x.md/"]) {
    assert.ok(isMdLogPath(yes), yes)
  }
  for (const no of ["src/main.rs", "/repo", "app.log.1", "notes.md.bak", ""]) {
    assert.ok(!isMdLogPath(no), no)
  }
  assert.ok(allMdLogTargets(["a.md", "b.LOG"]))
  assert.ok(!allMdLogTargets([]), "no targets: not exempt")
  assert.ok(!allMdLogTargets(["a.md", "b.rs"]))
  for (const yes of ["*.md", "*.LOG", "**/*.md", "docs/*/*.log", "docs/notes.md"]) {
    assert.ok(filterRestrictsToMdLog(yes), yes)
  }
  for (const no of ["*.rs", "*.{md,log}", "!*.md", "!**/*.md", "!src/*.md", "Makefile", "", "**/*"]) {
    assert.ok(!filterRestrictsToMdLog(no), no)
  }
}

/* ------------------------------------------------------------------ *
 * Deny guards: the fixed self-protection rules
 * ------------------------------------------------------------------ */

function testDenyGuards(): void {
  // Each rule fires on its own shapes, case-insensitive and quote-proof.
  const denied: Array<[string, string]> = [
    ["kill", "taskkill /F /IM codesearch.exe"],
    ["kill", "TASKKILL /F /IM CODESEARCH.EXE"],
    ["kill", "Stop-Process -Name codesearch -Force"],
    ["kill", "pkill -f 'codesearch serve'"],
    // Mid-token quoting must not bypass either: the shell strips it.
    ["kill", 'taskkill /F /IM code"search.exe"'],
    ["serve", "codesearch serv\"e\""],
    ["serve", "codesearch serve --quiet"],
    ["serve", "codesearch.exe serve"],
    ["serve", "CODESEARCH_SERVE_PORT=1 codesearch serve"],
    // Whitespace collapses before matching: the shell sees one word.
    ["serve", "codesearch  serve"],
    ["serve", "codesearch\tserve"],
    ["rm-db", 'rm ".codesearch.db"'],
    ["rm-db", "rm -rf /repo/.codesearch.db"],
    ["rm-db", "Remove-Item C:/x/.codesearch.db"],
    ["rm-db", "del /repo/.codesearch.db"],
    ["rm-db", 'rm /repo/.codesearch."db"'],
    // A backslash escape survives in PowerShell but not in bash: err on denial.
    ["rm-db", "rm .codesearch\\.db"],
    // A sanctioned phrase in another segment must not whitelist this one.
    ["rm-db", "rm /repo/.codesearch.db && codesearch index rm /other/repo"],
    ["rm-db", "echo 'codesearch index rm' ; rm /repo/.codesearch.db"],
    // The sanctioned phrase as a trailing operand does not exempt the segment.
    ["rm-db", "rm .codesearch.db codesearch index rm"],
  ]
  for (const [rule, cmd] of denied) {
    assert.equal(denyGuardViolation(cmd), rule, `${cmd} must deny as ${rule}`)
  }

  // Sanctioned and unrelated commands stay allowed.
  for (const cmd of [
    "codesearch index rm C:/work/repo",
    "codesearch index rm /repo/.codesearch.db",
    "codesearch.exe index rm /repo/.codesearch.db",
    // The sanctioned compound: index rm first, then the directory
    // (whose operand does not name the db).
    "codesearch index rm /repo/.codesearch.db && rm -rf /repo",
    "codesearch index rm /x ; rm -rf /x",
    "he rule show codesearch-serve-never-kill-or-start",
    "cargo build --release",
    "git status",
    "grep -rn TODO src/",
    "taskkill /F /IM notepad.exe",
    "rm -rf /repo/target",
    // The quote here REPLACES the dot: the target is ".codesearchdb",
    // a different file, so the rule does not fire.
    'rm ".codesearch"db',
    'git commit -m "rm the db later"',
    "",
  ]) {
    assert.equal(denyGuardViolation(cmd), null, `${cmd} must stay allowed`)
  }

  // Every denial names the rule, the instead path and the opt-out switch.
  for (const rule of ["kill", "serve", "rm-db"]) {
    const msg = denyGuardMessage(rule, "x")
    assert.match(msg, new RegExp(`deny-guard \\(${rule}\\)`), msg)
    assert.match(msg, /Instead:/, msg)
    assert.match(msg, /CODESEARCH_DENY_GUARDS=1/, msg)
  }
  assert.match(denyGuardMessage("kill", "taskkill"), /codesearch index rm/, "the kill denial names the instead path")
}

/* ------------------------------------------------------------------ *
 * waitRebuildSettled — the rebuild-wait before a guard deny
 * ------------------------------------------------------------------ */

/** Minimal /indexing server whose answer comes from a getter, so a test can
 * flip the index from mid-rebuild to settled (or keep it stuck to expire). */
async function startIndexingHub(body: () => Loose): Promise<{ url: string; close: () => Promise<void> }> {
  const server = http.createServer((_req, res) => {
    res.writeHead(200, { "content-type": "application/json" })
    res.end(JSON.stringify(body()))
  })
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve))
  const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`
  return { url, close: () => new Promise<void>((resolve) => server.close(() => resolve())) }
}

async function testWaitRebuildSettled(): Promise<void> {
  // Cap 0 and a missing target settle immediately — legacy deny, no polling.
  assert.equal(await waitRebuildSettled({ base: "http://127.0.0.1:1", target: "x", waitMs: 0 }), true, "cap 0 = no wait")
  assert.equal(await waitRebuildSettled({ base: "http://127.0.0.1:1", target: "", waitMs: 500 }), true, "no target = no wait")

  // An unreachable hub (connection refused) keeps "polling" until the cap,
  // then opens the escape hatch.
  assert.equal(
    await waitRebuildSettled({ base: "http://127.0.0.1:1", target: "x", waitMs: 200, pollMs: 60 }),
    false,
    "an unreachable hub stays unsettled to the cap",
  )

  // covered:false is settled — the target is not a registered repo.
  {
    const hub = await startIndexingHub(() => ({ covered: false, alias: null, indexing: true }))
    assert.equal(await waitRebuildSettled({ base: hub.url, target: "x", waitMs: 5_000, pollMs: 60 }), true, "unregistered target settles")
    await hub.close()
  }

  // covered:true + indexing:true polls until the rebuild lands; a cap that
  // expires first returns false (grep is all you have).
  {
    let stuckUntil = 0
    let indexing = () => stuckUntil === 0 || Date.now() < stuckUntil
    const hub = await startIndexingHub(() => ({ covered: true, alias: "x", indexing: indexing() }))
    stuckUntil = Date.now() + 400
    const t0 = Date.now()
    assert.equal(
      await waitRebuildSettled({ base: hub.url, target: "x", waitMs: 5_000, pollMs: 60 }),
      true,
      "settles once the rebuild lands",
    )
    assert.ok(Date.now() - t0 >= 380, "the settle waited for the rebuild")
    stuckUntil = Date.now() + 60_000
    assert.equal(
      await waitRebuildSettled({ base: hub.url, target: "x", waitMs: 200, pollMs: 60 }),
      false,
      "still mid-rebuild at the cap",
    )
    await hub.close()
  }
  // A bearer token is forwarded to the probe, as McpClient does, so a
  // network-bound serve with require_auth_for_network still answers /indexing.
  {
    let sawAuth = ""
    const fetchImpl = (async (_input: any, init?: Loose) => {
      sawAuth = String((init?.headers as Loose)?.authorization ?? "")
      const res = { ok: false, status: 404, json: async () => ({}) } as Loose
      return res as unknown as Response
    }) as unknown as typeof fetch
    assert.equal(
      await waitRebuildSettled({ base: "http://127.0.0.1:1", target: "x", waitMs: 500, token: "secret", fetchImpl }),
      true,
      "token probe settles on 404",
    )
    assert.equal(sawAuth, "Bearer secret", "the probe forwards the bearer token")
  }
}

/** Minimal long-poll /indexing hub: holds every request until the repo
 * settles, then answers with the settled state and a `waited_ms`, the way the
 * real hub does when it understands `?wait=`. Counts requests, so a test can
 * prove the client did not poll. */
async function startLongPollHub(initialIndexing: boolean): Promise<{
  url: string
  hits: () => number
  setIndexing: (value: boolean) => void
  close: () => Promise<void>
}> {
  let indexing = initialIndexing
  let hits = 0
  const waiting: Array<() => void> = []
  const answer = (res: http.ServerResponse, waitedMs: number): void => {
    res.writeHead(200, { "content-type": "application/json" })
    res.end(JSON.stringify({ covered: true, alias: "x", indexing, waited_ms: waitedMs }))
  }
  const server = http.createServer((_req, res) => {
    hits += 1
    const waitedMs = Number(new URL(_req.url ?? "/", "http://x").searchParams.get("wait") ?? 0) * 1000
    if (!indexing) {
      answer(res, waitedMs)
      return
    }
    waiting.push(() => answer(res, waitedMs))
  })
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve))
  const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`
  return {
    url,
    hits: () => hits,
    setIndexing: (value) => {
      indexing = value
      if (!value) for (const release of waiting.splice(0)) release()
    },
    close: () =>
      new Promise<void>((resolve) => {
        for (const release of waiting.splice(0)) release()
        server.close(() => resolve())
      }),
  }
}

async function testWaitRebuildSettledLongPoll(): Promise<void> {
  // The hub holds the request until the markers clear: one request, no poll
  // loop, and the answer arrives the moment the index settles.
  {
    const hub = await startLongPollHub(true)
    setTimeout(() => hub.setIndexing(false), 150)
    const t0 = Date.now()
    assert.equal(
      await waitRebuildSettled({ base: hub.url, target: "x", waitMs: 5_000 }),
      true,
      "the long-poll settles when the rebuild lands",
    )
    assert.equal(hub.hits(), 1, "one request, not a poll loop")
    assert.ok(Date.now() - t0 >= 140, "the wait was real")
    await hub.close()
  }

  // Still rebuilding when the window expires: false, and still one request.
  {
    const hub = await startLongPollHub(true)
    assert.equal(
      await waitRebuildSettled({ base: hub.url, target: "x", waitMs: 150 }),
      false,
      "still mid-rebuild at the cap",
    )
    assert.equal(hub.hits(), 1, "a held wait is not re-probed")
    await hub.close()
  }
}

async function main(): Promise<void> {
  testStripJsonc()
  testAstGrepToolNames()
  testShellGrepTargets()
  testShellGrepTargetsWin32()
  testMdLogExemption()
  testDenyGuards()
  await testWaitRebuildSettled()
  await testWaitRebuildSettledLongPoll()
  await testHealthRunner()
  console.log("unit: OK")
}

await main()
