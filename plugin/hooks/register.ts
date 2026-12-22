import type { EngineInterface, Register } from 'claude-code'

// Quotavore's mod for Claude Code.
//
// - Picks each subagent's model when it starts (`agent.spawn`, after the permission check, so
//   auto mode never bounces the change), and asks Claude Haiku about a task the rules can't place.
// - When Claude forks a big conversation, offers a fresh subagent with a briefing instead of a
//   copy of the whole conversation on the main model.
//
// - On a machine without Quotavore, asks at the start of each session whether to install it, until
//   it is installed or the user says not to ask again (scripts/suggest-install.sh decides whether to).
//
// The rules and the settings are the quotavore command's (`quotavore taskmodel --from-mod`);
// without it installed the mod does nothing. Routing only happens where the user turned it on.

type Reply = {
  model?: string | null
  haiku?: boolean
  message?: string | null
  mode?: 'ask' | 'summary' | 'fresh' | 'copy'
}

// `quotavore` on PATH, else where the installer and cargo put it.
const FIND = [
  'sh',
  '-c',
  'for b in "$HOME/.local/bin/quotavore" "$HOME/.cargo/bin/quotavore"; do [ -x "$b" ] && exec "$b" "$@"; done; exit 127',
  'quotavore',
]
let bin: readonly string[] | null | undefined

async function quotavore($: EngineInterface, args: readonly string[], stdin?: string): Promise<string | undefined> {
  const tries = bin ? [bin] : bin === null ? [] : [['quotavore'], FIND]
  for (const pre of tries) {
    try {
      const r = await $.process.run([...pre, ...args], { stdin, timeoutMs: 5000 })
      if (r.exitCode === 127) continue
      bin = pre
      return r.exitCode === 0 ? r.stdout : undefined
    } catch {
      continue
    }
  }
  bin = null
  return undefined
}

async function ask($: EngineInterface, call: Record<string, unknown>): Promise<Reply> {
  const out = await quotavore($, ['taskmodel', '--from-mod'], JSON.stringify(call))
  try {
    return out ? (JSON.parse(out) as Reply) : {}
  } catch {
    return {}
  }
}

// ---- installing Quotavore here

const INSTALL = 'Yes, install it'
const LATER = 'Not now'
const NEVER = "No, don't ask again"

async function offerInstall($: EngineInterface): Promise<void> {
  const env = await $.process.hookEnv()
  const script = `${env.CLAUDE_PLUGIN_ROOT}/scripts/suggest-install.sh`
  const r = await $.process.run(['sh', script, '--ask'], { env, timeoutMs: 5000 })
  const what = r.exitCode === 0 ? r.stdout.trim() : ''
  if (what !== 'invite' && what !== 'plain') return
  const answer = await $.ui.ask(
    what === 'invite'
      ? 'Quotavore isn’t installed on this machine. Your Claude account has an invite from your main machine, ' +
          'so once it’s installed this machine sends its usage there by itself. Install Quotavore?'
      : 'Quotavore, which shows where your Claude tokens go, isn’t installed on this machine. Install it?',
    { header: 'Quotavore', options: [INSTALL, LATER, NEVER] },
  )
  if (answer === INSTALL) await $.prompt.submit({ text: 'Install Quotavore on this machine.', asUser: true })
  else if (answer === NEVER) await $.process.run(['sh', script, '--never'], { env, timeoutMs: 5000 })
}

// ---- Haiku's read of a task

const KINDS = ['gather', 'build', 'review', 'unclear']

async function haikuKind($: EngineInterface, description: string, prompt: string): Promise<string> {
  const r = await $.model.complete({
    model: 'haiku',
    system: "You sort the tasks a coding assistant gives its helper agents. Answer with one word.",
    prompt:
      'What will this helper agent mostly do?\n' +
      '- gather: look things up, search, read, research, explore, collect or summarise, without changing anything\n' +
      '- build: write, edit, fix, implement, refactor, migrate or otherwise change files or systems\n' +
      '- review: review, audit, test, debug or diagnose something and report what it finds\n' +
      "- unclear: none of these, or a mix you can't call\n\n" +
      `Description: ${description}\n<task>\n${prompt.slice(0, 4000)}\n</task>\n\n` +
      'One word: gather, build, review or unclear.',
    maxTokens: 10,
    timeoutMs: 8000,
  })
  const word = r.isAnswered ? r.text.trim().toLowerCase().replace(/[^a-z]/g, '') : ''
  return KINDS.includes(word) ? word : 'unclear'
}

// ---- forks

const SUMMARY = 'Fresh, with a briefing (Recommended)'
const COPY = 'Copy the conversation'
const ALWAYS = "Always fresh with a briefing, don't ask again"

const BRIEF =
  'A helper agent is about to do the task below without seeing this conversation. Write the briefing it needs: ' +
  'the goal, decisions and constraints that apply, file paths, names and facts already settled, and what to hand back. ' +
  "Only what bears on the task, at most 300 words, no greeting. Don't do the task yourself: say what the helper needs " +
  'to know to do it. You have no tools here: answer straight away.\n\n<task>\n'

const AGAIN =
  'Quotavore: the user starts fresh subagents instead of forking this big conversation. Call Agent again with the same ' +
  'description, subagent_type "general-purpose" and a prompt that '
const REFUSE_SUMMARY =
  AGAIN + 'stands on its own (it will not see this conversation); Quotavore adds a briefing from the conversation to it.'
const REFUSE_FRESH = AGAIN + 'holds everything it needs from this conversation: it will not see it.'

type Pending = { description: string; at: number; brief: Promise<string> }
let pending: Pending[] = []
let asking: Promise<string> | undefined
let lastChoice: { at: number; mode: string } | undefined

async function briefing($: EngineInterface, task: string): Promise<string> {
  try {
    const r = await $.model.fork({ prompt: `${BRIEF}${task.slice(0, 6000)}\n</task>` })
    return r.isAnswered ? r.text.trim() : ''
  } catch {
    return ''
  }
}

// One question for a batch of forks: forks started together share the answer.
async function choose($: EngineInterface, description: string, tokens: number): Promise<string> {
  const now = await $.clock.now()
  if (lastChoice && now - lastChoice.at < 60_000) return lastChoice.mode
  asking ??= $.ui.ask(
    `Claude wants to fork this conversation for “${description}”: the subagent would start with a copy of all ` +
      `${Math.round(tokens / 1000)}k tokens, on your main model. Start it fresh with a short briefing instead?`,
    { header: 'Fork', options: [SUMMARY, COPY, ALWAYS] },
  )
  let mode = 'copy'
  try {
    const answer = await asking
    mode = answer === SUMMARY || answer === ALWAYS ? 'summary' : 'copy'
    if (answer === ALWAYS) await quotavore($, ['config', 'route.fork', 'summary'])
  } catch {
    // nobody to ask (a -p run) or dismissed: fork as Claude asked
  } finally {
    asking = undefined
  }
  lastChoice = { at: await $.clock.now(), mode }
  return mode
}

/** Do two tasks share most of the shorter one's words (of 4 letters or more)? */
export function alike(a: string, b: string): boolean {
  const words = (t: string) => new Set(t.toLowerCase().match(/[\p{L}\p{N}]{4,}/gu) ?? [])
  const [x, y] = [words(a), words(b)].sort((p, q) => p.size - q.size)
  if (!x || !y || x.size === 0) return false
  return [...x].filter(w => y.has(w)).length / x.size >= 0.5
}

// The briefing for a subagent Claude starts in place of a fork it was refused.
function takeBriefing(description: string, prompt: string, now: number): Promise<string> | undefined {
  pending = pending.filter(p => now - p.at < 300_000)
  const i = pending.findIndex(p => p.description === description)
  // described another way: only one whose task reads much the same, not whatever starts next
  const j = i >= 0 ? i : pending.findIndex(p => now - p.at < 120_000 && alike(p.prompt, prompt))
  if (j < 0) return undefined
  const [p] = pending.splice(j, 1)
  return p?.brief
}

export const register: Register = on => {
  on('session.start', async ($, e, next) => {
    const r = await next(e)
    await ask($, { op: 'session', session_id: await $.session.id() })
    // Not awaited here: the first prompt waits for this hook, and the question shouldn't hold it up.
    if (e.isInteractive && bin === null) $.clock.after(1500, () => void offerInstall($).catch(() => {}))
    return r
  })

  // A fork of the main conversation: copy it, or refuse it so Claude starts a fresh subagent.
  // (Changing the call here would be bounced by auto mode; a refusal isn't.)
  on('tool.call', { tool: 'Agent' }, async ($, e, next) => {
    if (e.subagent_type !== 'fork' || e.agentId) return next(e)
    const session_id = await $.session.id()
    const tokens = (await $.session.usage()).context.tokens ?? 0
    const r = await ask($, { op: 'fork', session_id, description: e.description, context_tokens: tokens })
    let mode: string = r.mode ?? 'copy'
    if (mode === 'ask') {
      mode = await choose($, e.description, tokens)
      await ask($, { op: 'fork', session_id, description: e.description, choice: mode })
    }
    if (mode !== 'summary' && mode !== 'fresh') return next(e)
    const brief = mode === 'summary' ? briefing($, e.prompt) : Promise.resolve('')
    pending.push({ description: e.description, prompt: e.prompt, at: await $.clock.now(), brief })
    return { deny: mode === 'summary' ? REFUSE_SUMMARY : REFUSE_FRESH }
  }).catch(($, e, next) => next(e)) // never in the way: on any failure the call goes ahead as Claude made it

  // Every other subagent: its briefing, if it replaces a fork, and its model.
  on('agent.spawn', async ($, e, next) => {
    if (e.fork || e.resume || e.isTeammate || e.workflow) return next(e)
    let prompt = e.prompt
    const brief = await takeBriefing(e.description, e.prompt, await $.clock.now())
    if (brief) prompt = `${brief}\n\n---\n\n${e.prompt}`
    const call = {
      op: 'spawn',
      session_id: await $.session.id(),
      description: e.description,
      prompt: e.prompt,
      subagent_type: e.subagentType,
      model: e.model ?? '',
      parent_model: e.parentModel,
      cwd: e.cwd ?? '',
    }
    let r = await ask($, call)
    if (r.haiku) r = await ask($, { ...call, hint: await haikuKind($, e.description, e.prompt) })
    if (r.message) $.ui.log(r.message)
    const model = r.model ?? e.model
    return next({ ...e, prompt, ...(model ? { model } : {}) })
  }).catch(($, e, next) => next(e))
}
