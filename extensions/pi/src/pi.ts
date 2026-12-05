import { spawn } from "node:child_process"
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import type { ExtensionAPI, ExtensionContext, SessionBoundaryDraft } from "@earendil-works/pi-coding-agent"

/**
 * reaper's pi extension. Decisions come from the reaper binary (`reaper engine`, which
 * owns the rules, watcher, strikes and event log); this file carries them out with pi's
 * documented extension API:
 *
 *   1. block    — `tool_call` returns `{ block: true }`, so the tool never runs
 *   2. cut      — at `turn_end`, `context_edit` entries drop the attempt from model context.
 *                 They are append-only: the session file keeps the original, labelled. Only
 *                 the tail changes, so the provider's cached prefix stays valid.
 *   3. redirect — a `custom_message` with the rule's positive instruction, and `continue: true`;
 *                 the ones since the human's last prompt again after the context is compacted.
 *                 Rules with a reminder are told before the session's first run, once, and again
 *                 after compaction too
 *   4. stop     — at the strike limit the run is terminated instead of redirected
 *   5. reap     — a session left idle (finished, nothing typed, no dialog open) for the time
 *                 the engine names is shut down, freeing what it holds. Its conversation is
 *                 saved, and `reaper run` offers to resume it in the same terminal (a pi
 *                 started some other way is told the command that resumes it). Under
 *                 pressure (too many sessions, memory short) the engine asks the longest idle
 *                 to go sooner, through the file it keeps in reaper's list of live sessions.
 *                 Only interactive sessions: print, JSON and RPC runs end or are driven by others.
 *   6. hand on  — a session stopped in the terminal leaves its work to a fresh one: once pi has
 *                 settled, a new session opens, marked as taking over from the old one, and
 *                 starts on what the engine hands it (the human's prompts, the files changed,
 *                 and the stopping rule's redirect). Session replacement is only for commands,
 *                 so it goes through one.
 *   7. limit    — a run the provider turned away for longer than pi waits (a usage limit) is
 *                 carried on once that wait is over, unless someone carried it on first. Until
 *                 then the session isn't reaped for sitting idle, though it may still make room.
 *
 * What the agent says is checked too, at the end of each turn, by rules that list `message`
 * among their tools: a reply that breaks one is cut and redirected the same way.
 */

const HOST = "pi"

type Kill = {
  kind: "kill"
  rule: string
  redirect: string
  strike: number
  final: boolean
  reason?: "strikes" | "stop" | "together"
  /** On a final kill: what's said of the stop, with the redirect and never the rule. */
  stopped?: string
}
/** The agent asked (`reaper ask`) and made the blocked call again: the person decides, for this call only. */
type AskThePerson = { kind: "ask"; rule: string; redirect: string; why: string }
/** Something to tell the agent instead of running the call: the answer to `reaper ask`. */
type Noted = { kind: "noted"; message: string }
/** The call changes reaper itself (`reaper rules remove`, `reaper uninstall`): the person decides. */
type Confirm = { kind: "confirm"; change: string }
type Decision = ({ kind: "allow" } | Kill | AskThePerson | Noted | Confirm) & { problem?: string }
type EventReply = {
  ok: true
  reapAfterMs?: number
  live?: { file: string; mark: string }
  say?: string
  handoff?: string
  /** On agent.spawned: what the agent hears before its first run, when a rule where it works reminds. */
  remind?: string
}
export type Ask = <Reply>(request: Record<string, unknown>) => Promise<Reply>

/** The reminders a session hears before its first run, kept in its file like any message. */
const REMIND = "reaper.remind"
/** Marks a session that took over from one reaper stopped, in its file: `{ agent }` is the old one. */
const AFTER = "reaper.after"
/** Opens the session that takes over. The human can run it too, while there's work waiting. */
const TAKE_OVER = "reaper-take-over"
/** What an agent hears when it would change reaper and nobody can be asked (as the engine's). */
const FOR_THE_PERSON = "Changing what reaper guards is the person's to do. Ask them to run it themselves."
/** What reaper says to a session once the usage limit it stopped at has reset (the engine's
 *  `LIMIT_RESET`, which it knows isn't the human's prompt). */
export const LIMIT_RESET = "The usage limit has reset. Carry on with the work above."
/** After the wait the provider asked for, before carrying on: its clock may be behind this one. */
const LIMIT_MARGIN = 60_000
/** The longest a timer waits. */
const LONGEST_TIMER = 2 ** 31 - 1

/** Filled in by `reaper install pi` in the copy it puts where pi finds extensions. */
const INSTALLED = undefined as { bin: string } | undefined

/** `reaper run` points REAPER_BIN at itself. */
const bin = () => process.env.REAPER_BIN || INSTALLED?.bin || "reaper"

export const askReaper: Ask = (request) =>
  new Promise((resolve, reject) => {
    const child = spawn(bin(), ["engine"], { stdio: ["pipe", "pipe", "pipe"] })
    let out = ""
    let err = ""
    child.stdout.on("data", (d) => (out += d))
    child.stderr.on("data", (d) => (err += d))
    child.on("error", (e) =>
      reject(
        new Error(`can't run the reaper binary (${e.message}); start pi with \`reaper run\` or \`reaper install pi\``),
      ),
    )
    child.on("close", (code) => {
      if (code !== 0) return reject(new Error(err.trim() || `reaper engine exited with ${code}`))
      try {
        resolve(JSON.parse(out))
      } catch {
        reject(new Error(`reaper engine sent: ${out.slice(0, 200)}`))
      }
    })
    child.stdin.end(JSON.stringify(request))
  })

/** A request nobody waits for: the engine carries on with it after pi has moved on, or exited. */
export function tell(request: Record<string, unknown>) {
  try {
    const child = spawn(bin(), ["engine"], {
      stdio: ["pipe", "ignore", "ignore"],
      detached: true,
    })
    child.on("error", () => {})
    child.stdin.on("error", () => {})
    child.stdin.end(JSON.stringify(request))
    child.unref()
  } catch {}
}

type Content = { type: string; id?: string; text?: string }

/**
 * Context edits for one turn: the killed calls' results are dropped, and the assistant
 * message keeps only its other tool calls (its text and thinking announced the attempt).
 * An assistant message left with nothing is dropped whole.
 */
export function cutDrafts(
  turn: {
    message: object
    messageEntryId: string
    toolResults: { toolCallId: string }[]
    toolResultEntryIds: string[]
  },
  killed: Set<string>,
): SessionBoundaryDraft[] {
  const raw = "content" in turn.message ? turn.message.content : undefined
  const content = (Array.isArray(raw) ? raw : []) as Content[]
  const kept = content.filter((c) => c.type === "toolCall" && !killed.has(c.id!))
  const drafts: SessionBoundaryDraft[] = [
    {
      type: "context_edit",
      targetId: turn.messageEntryId,
      replacement: kept.length ? { content: kept as never } : null,
    },
  ]
  turn.toolResults.forEach((r, i) => {
    if (killed.has(r.toolCallId) && turn.toolResultEntryIds[i])
      drafts.push({ type: "context_edit", targetId: turn.toolResultEntryIds[i]!, replacement: null })
  })
  return drafts
}

/** When a run the provider turned away for a while (a usage limit, say) can go again, in ms since
 *  the epoch: the wait it asked for, as pi words it, from the request. Undefined for any other end. */
export function limitLifts(message: unknown): number | undefined {
  const m = message as { role?: string; stopReason?: string; errorMessage?: string; timestamp?: number } | undefined
  if (m?.role !== "assistant" || m.stopReason !== "error" || !m.errorMessage || !m.timestamp) return undefined
  const seconds = /Server requested (\d+)s retry delay/.exec(m.errorMessage)?.[1]
  const minutes = /Try again in ~(\d+) min/.exec(m.errorMessage)?.[1]
  if (seconds) return m.timestamp + Number(seconds) * 1000
  if (minutes) return m.timestamp + Number(minutes) * 60_000
  return undefined
}

export function spoken(message: object): string {
  const raw = "content" in message ? message.content : undefined
  if (typeof raw === "string") return raw.trim()
  const blocks = (Array.isArray(raw) ? raw : []) as Content[]
  return blocks
    .filter((b) => b.type === "text")
    .map((b) => b.text ?? "")
    .join("\n")
    .trim()
}

const textOf = (content: unknown) =>
  typeof content === "string"
    ? content
    : Array.isArray(content)
      ? content.map((c: Content) => (c.type === "text" ? c.text : "")).join("\n")
      : ""

export function reaper(ask: Ask = askReaper) {
  return (pi: ExtensionAPI) => {
    const seen = new Set<string>()
    /** toolCallId → decision, for kills in the current turn. */
    const kills = new Map<string, Kill>()
    let warned = false

    /** How long an idle session lives, from the engine's latest answer; unset when it isn't reaped. */
    let reapAfter: number | undefined
    let reapTimer: ReturnType<typeof setTimeout> | undefined
    /** Since the agent settled, or the human last touched a key; unset while it works. */
    let idleSince: number | undefined
    /** Open dialogs: an answer is pending, so the session isn't idle. */
    let dialogs = 0
    /** Set once this session is being reaped, for session_shutdown to record. */
    let reaping: { idle: number; file: string; reason: string } | undefined
    /** What a fresh session is to take over with, once this stopped one has settled. */
    let handoff: string | undefined
    /** This session's file in reaper's list of live sessions, and where a request to reap it appears. */
    let live: { file: string; mark: string } | undefined
    /** What this session is reminded of before its first run, from the engine. */
    let remind: string | undefined
    /** Set while the session waits out a usage limit, to carry it on once the limit resets. */
    let limitTimer: ReturnType<typeof setTimeout> | undefined
    let heartbeat: ReturnType<typeof setInterval> | undefined
    let stopListening: (() => void) | undefined

    /** Problems are the human's to fix; tell them once, and let the agent carry on. */
    function warn(ctx: ExtensionContext, message: string) {
      if (!warned && ctx.hasUI) ctx.ui.notify(`reaper: ${message}`, "warning")
      warned = true
    }

    function emit(ctx: ExtensionContext, agent: string, type: string, fields: Record<string, unknown> = {}) {
      return ask<EventReply>({ op: "event", host: HOST, agent, type, ...fields }).catch((e: Error) =>
        warn(ctx, e.message),
      )
    }

    async function agent(ctx: ExtensionContext) {
      const id = ctx.sessionManager.getSessionId()
      if (!seen.has(id)) {
        seen.add(id)
        const took = ctx.sessionManager.getEntries().find((e) => e.type === "custom" && e.customType === AFTER)
        const reply = await emit(ctx, id, "agent.spawned", {
          dir: ctx.cwd,
          model: ctx.model?.id,
          label: ctx.sessionManager.getSessionName(),
          interactive: ctx.mode === "tui",
          after: took?.type === "custom" ? (took.data as { agent?: string } | undefined)?.agent : undefined,
        })
        reapAfter = reply?.reapAfterMs
        live = reply?.live
        remind = reply?.remind
      }
      return id
    }

    function goal(ctx: ExtensionContext) {
      let latest = ""
      for (const entry of ctx.sessionManager.getBranch())
        if (entry.type === "message" && entry.message.role === "user") latest = textOf(entry.message.content)
      return latest
    }

    /** Rewritten every couple of seconds too: a file left alone means the session is gone. */
    function keepLive() {
      if (!live) return
      try {
        writeFileSync(live.file, JSON.stringify({ idleSince: idleSince ?? null }))
      } catch {}
    }

    function arm(ctx: ExtensionContext) {
      clearTimeout(reapTimer)
      reapTimer = undefined
      if (!reapAfter || ctx.mode !== "tui" || idleSince === undefined || limitTimer) return
      reapTimer = setTimeout(() => reapIdle(ctx, "idle"), Math.max(0, idleSince + reapAfter - Date.now()))
      reapTimer.unref?.() // the countdown never keeps pi running by itself
    }

    function idle(ctx: ExtensionContext) {
      idleSince = Date.now()
      keepLive()
      arm(ctx)
    }

    function busy() {
      idleSince = undefined
      keepLive()
      clearTimeout(reapTimer)
      reapTimer = undefined
    }

    /** The latest message in the session, and its entry. */
    function latest(ctx: ExtensionContext) {
      const branch = ctx.sessionManager.getBranch()
      for (let i = branch.length - 1; i >= 0; i--) if (branch[i]!.type === "message") return branch[i]
      return undefined
    }

    /** A run the provider turned away until later carries on then, as if someone had asked
     *  again. Not when someone did first, or the session is busy then. */
    function waitOutLimit(ctx: ExtensionContext) {
      clearTimeout(limitTimer)
      limitTimer = undefined
      const stopped = latest(ctx)
      const lifts = ctx.mode === "tui" && stopped?.type === "message" ? limitLifts(stopped.message) : undefined
      if (lifts === undefined) return
      const wait = Math.max(0, lifts + LIMIT_MARGIN - Date.now())
      if (wait > LONGEST_TIMER) return
      limitTimer = setTimeout(() => {
        limitTimer = undefined
        if (latest(ctx)?.id === stopped?.id && ctx.isIdle() && !ctx.hasPendingMessages() && dialogs === 0)
          pi.sendUserMessage(LIMIT_RESET)
        else arm(ctx)
      }, wait)
      limitTimer.unref?.() // never keeps pi running by itself
    }

    /** Checks and shuts down in one go, so nothing typed can slip in between. A session
     *  with nothing saved yet has nothing to resume, so it stays. */
    function reapIdle(ctx: ExtensionContext, reason: string) {
      reapTimer = undefined
      const file = ctx.sessionManager.getSessionFile()
      if (idleSince === undefined || !file || !existsSync(file)) return
      if (!ctx.isIdle() || ctx.hasPendingMessages() || dialogs > 0) return
      reaping = { idle: Date.now() - idleSince, file, reason }
      ctx.shutdown()
    }

    pi.on("session_start", async (_event, ctx) => {
      await agent(ctx)
      if (ctx.mode !== "tui") return
      // Typing counts as activity, before anything is sent: a half-written prompt is never lost.
      stopListening = ctx.ui.onTerminalInput(() => {
        if (idleSince !== undefined) {
          idleSince = Date.now()
          arm(ctx)
        }
        return undefined
      })
      if (live) {
        // The engine asks a session to make room by leaving a mark; it goes only if still idle.
        heartbeat = setInterval(() => {
          keepLive()
          if (!live || !existsSync(live.mark)) return
          let reason = "crowded"
          try {
            reason = readFileSync(live.mark, "utf8").trim() || reason
            rmSync(live.mark, { force: true })
          } catch {}
          reapIdle(ctx, reason)
        }, 2000)
        heartbeat.unref?.()
      }
      // A session starts out waiting on the human, a resumed one included.
      if (ctx.isIdle()) idle(ctx)
    })

    pi.on("input", async () => busy())
    // The human asked for something: checks are seconds away, so the watcher gets the rules
    // and this task now, while the agent's own model call runs. The console shows the prompt.
    // Its first run starts with the reminders, once: a resumed session has them already.
    pi.on("before_agent_start", async (event, ctx) => {
      if (event.messageType !== "user" || event.prompt === LIMIT_RESET) return
      tell({ op: "warm", host: HOST, agent: await agent(ctx), dir: ctx.cwd, goal: event.prompt })
      const reminded = ctx.sessionManager
        .getBranch()
        .some((e) => e.type === "custom_message" && e.customType === REMIND)
      if (remind && !reminded) return { message: { customType: REMIND, content: remind, display: true } }
    })
    pi.on("agent_start", async () => busy())
    pi.on("ui_prompt_start", async (_event, ctx) => {
      dialogs++
      busy()
      // Opened while the agent works, it's the agent asking the human. Whatever it does next
      // says it was answered.
      if (!ctx.isIdle()) await emit(ctx, await agent(ctx), "agent.asked")
    })
    pi.on("ui_prompt_end", async (_event, ctx) => {
      dialogs = Math.max(0, dialogs - 1)
      if (dialogs === 0 && ctx.isIdle()) idle(ctx)
    })

    pi.on("session_shutdown", async (event, ctx) => {
      clearTimeout(reapTimer)
      clearTimeout(limitTimer)
      clearInterval(heartbeat)
      stopListening?.()
      if (live) for (const path of [live.file, live.mark]) rmSync(path, { force: true })
      // Quit, or left for another session. A reload carries on with this one.
      if (!reaping) {
        if (event.reason !== "reload") await emit(ctx, await agent(ctx), "agent.ended")
        return
      }
      // Recorded only once the shutdown is under way, so a reap the human beat to it never shows.
      const reply = await emit(ctx, await agent(ctx), "agent.reaped", reaping)
      // Without `reaper run` to offer the resume, the human is told how, once pi has let go of the terminal.
      const say = reply?.say
      if (say) process.once("exit", () => process.stderr.write(say))
    })

    pi.on("tool_call", async (event, ctx) => {
      const id = await agent(ctx)
      let decision: Decision
      try {
        decision = await ask<Decision>({
          op: "check",
          host: HOST,
          session: id,
          agent: id,
          dir: ctx.cwd,
          tool: event.toolName,
          args: event.input,
          goal: goal(ctx),
        })
      } catch (e) {
        warn(ctx, (e as Error).message)
        return
      }
      if (decision.problem) warn(ctx, decision.problem)
      if (decision.kind === "allow") return
      if (decision.kind === "noted") return { block: true, reason: decision.message }
      if (decision.kind === "ask") {
        const message = `It breaks the rule ${decision.rule} (${decision.redirect})\n\nThe agent's reason: ${decision.why}\n\nAllow this call just once?`
        const allowed = ctx.hasUI && (await ctx.ui.confirm(`reaper: ${decision.rule}`, message))
        return allowed
          ? undefined
          : { block: true, reason: ctx.hasUI ? "The person said no." : "Nobody is here to allow it." }
      }
      if (decision.kind === "confirm") {
        if (!ctx.hasUI) return { block: true, reason: FOR_THE_PERSON }
        const allowed = await ctx.ui.confirm("reaper", `The agent wants to ${decision.change}. Allow it?`)
        return allowed ? undefined : { block: true, reason: "The person said no." }
      }
      kills.set(event.toolCallId, decision)
      // The reason is never seen by the model: the result is cut at turn_end.
      return { block: true, reason: "Interrupted.", terminate: decision.final }
    })

    pi.on("turn_end", async (event, ctx) => {
      const ids = new Set(event.toolResults.map((r) => r.toolCallId).filter((c) => kills.has(c)))
      const decisions = [...ids].map((c) => kills.get(c)!)
      for (const c of ids) kills.delete(c)

      const said = spoken(event.message)
      if (said) {
        const id = await agent(ctx)
        try {
          const verdict = await ask<Decision>({
            op: "check",
            host: HOST,
            session: id,
            agent: id,
            dir: ctx.cwd,
            tool: "message",
            args: { text: said },
            goal: goal(ctx),
          })
          if (verdict.problem) warn(ctx, verdict.problem)
          if (verdict.kind === "kill") decisions.push(verdict)
        } catch (e) {
          warn(ctx, (e as Error).message)
        }
      }
      if (decisions.length === 0) return

      const id = await agent(ctx)
      const entries = [...event.entries, ...cutDrafts(event, ids)]
      const final = decisions.find((d) => d.final)
      const rule = (final ?? decisions[0]!).rule
      // Marks the dead attempt in the session tree; labels never reach the model.
      pi.setLabel(event.messageEntryId, `reaper: ${rule}`)
      if (final) {
        const reason = final.reason ?? "strikes"
        const reply = await emit(ctx, id, "agent.died", {
          rule,
          reason,
          interactive: ctx.mode === "tui",
          goal: goal(ctx),
          dir: ctx.cwd,
        })
        handoff = reply?.handoff
        if (ctx.hasUI) {
          const next = handoff ? " A fresh session takes its work over." : ""
          ctx.ui.notify(`reaper stopped this session (rule ${rule}).${next}`, "error")
          return { entries }
        }
        // Print, JSON and RPC runs get no fresh session: the script or agent driving them carries
        // the work on, so it hears the way to go, on stderr and in the session, never the rule.
        const stopped = final.stopped ?? `reaper stopped this session. To carry on its work: ${final.redirect}`
        process.stderr.write(`${stopped}\n`)
        return {
          entries: [
            ...entries,
            { type: "custom_message", customType: "reaper.stopped", content: stopped, display: true },
          ],
        }
      }
      const redirect = [...new Set(decisions.map((d) => d.redirect))].join("\n")
      await emit(ctx, id, "agent.redirected", { rule, redirect })
      return {
        entries: [
          ...entries,
          { type: "custom_message", customType: "reaper.redirect", content: redirect, display: true },
        ],
        continue: true,
      }
    })

    // The summary can drop what the agent was told, while the rules still hold: it hears the
    // redirects again, after the summary, without starting a turn of its own.
    pi.on("session_compact", async (_event, ctx) => {
      const id = await agent(ctx)
      const reply = await ask<{ restate?: string }>({ op: "compacted", host: HOST, agent: id, dir: ctx.cwd }).catch(
        (e: Error) => warn(ctx, e.message),
      )
      if (reply?.restate)
        pi.sendMessage({ customType: "reaper.redirect", content: reply.restate, display: true }, { triggerTurn: false })
    })

    pi.on("agent_settled", async (_event, ctx) => {
      if (ctx.isIdle() && !ctx.hasPendingMessages()) {
        idleSince = Date.now()
        keepLive() // before the engine hears of it, so it can count this session as a candidate
      }
      const reply = await emit(ctx, await agent(ctx), "agent.idle")
      reapAfter = reply?.reapAfterMs
      waitOutLimit(ctx)
      if (idleSince !== undefined) arm(ctx)
      // Stopped, with nothing else coming: the fresh session opens once pi is done settling.
      if (handoff && ctx.isIdle() && !ctx.hasPendingMessages())
        pi.sendUserMessage(`/${TAKE_OVER}`, { expandPromptTemplates: true })
    })

    pi.registerCommand(TAKE_OVER, {
      description: "Open a fresh session to take over the work of the one reaper stopped",
      handler: async (_args, ctx) => {
        const work = handoff
        handoff = undefined
        if (!work) {
          ctx.ui.notify("reaper: no stopped session's work is waiting.", "info")
          return
        }
        const from = ctx.sessionManager.getSessionId()
        await ctx.newSession({
          parentSession: ctx.sessionManager.getSessionFile(),
          // Before the new session starts, so it announces whom it took over from.
          setup: async (manager) => {
            manager.appendCustomEntry(AFTER, { agent: from })
          },
          withSession: async (next) => {
            next.sendUserMessage(work).catch((e: Error) => warn(next, e.message))
          },
        })
      },
    })
  }
}

/** pi loads extensions from a default-exported factory. Under `reaper run`, which loads its own
 *  copy, an installed one stands aside. */
export default INSTALLED && process.env.REAPER_RUN ? () => {} : reaper()
