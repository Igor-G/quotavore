import type { On } from 'claude-code'
import { expect, mock, test } from 'claude-code/testing'
import { alike } from './register'

const out = (exitCode: number, stdout = '') => ({
  value: { exitCode, stdout, stderr: '', isStdoutTruncated: false, isStderrTruncated: false },
})

// A machine without Quotavore: the plugin asks at session start, and acts on the answer.
function machine(on: On, ask: string, answer: string) {
  const ran: string[] = []
  const submitted: string[] = []
  const asked: string[] = []
  on('session.start', (_, e) => ({ cwd: e.cwd }))
  on('session.id', () => ({ value: 'session-1' }))
  on('process.hookEnv', () => ({ value: { CLAUDE_PLUGIN_ROOT: '/plugin', CLAUDE_PLUGIN_DATA: '/data' } }))
  on('process.run', (_, e) => {
    const argv = e.argv.join(' ')
    ran.push(argv)
    if (argv.includes('suggest-install.sh --ask')) return out(0, ask)
    if (argv.includes('suggest-install.sh')) return out(0)
    return out(127) // no quotavore here
  })
  on('tool.call', { tool: 'AskUserQuestion' }, (_, e) => {
    asked.push(JSON.stringify(e))
    return { result: { questions: e.questions, answers: { [e.questions[0]!.question]: answer } } }
  })
  on('prompt.submit', (_, e) => {
    submitted.push(e.text)
    return { text: e.text }
  })
  return { ran, submitted, asked }
}

test('yes installs, by asking Claude to', async ($, on) => {
  const clock = mock.clock(on)
  const m = machine(on, 'invite', 'Yes, install it')
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(2000)
  expect(m.asked.length).toBe(1)
  expect(m.asked[0]).toContain('invite from your main machine')
  expect(m.submitted).toEqual(['Install Quotavore on this machine.'])
})

test("don't ask again records it", async ($, on) => {
  const clock = mock.clock(on)
  const m = machine(on, 'plain', "No, don't ask again")
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(2000)
  expect(m.submitted).toEqual([])
  expect(m.ran.some(a => a.endsWith('suggest-install.sh --never'))).toBe(true)
})

test('nothing to ask: no question', async ($, on) => {
  const clock = mock.clock(on)
  const m = machine(on, '', 'Yes, install it')
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(2000)
  expect(m.asked).toEqual([])
})

test('a -p run is never asked', async ($, on) => {
  const clock = mock.clock(on)
  const m = machine(on, 'invite', 'Yes, install it')
  await $.session.start({ cwd: '/', surface: null, isInteractive: false })
  await clock.advance(2000)
  expect(m.asked).toEqual([])
  expect(m.ran.some(a => a.includes('--ask'))).toBe(false)
})

test('a briefing goes only to a subagent doing the same task', () => {
  const fork = 'Review the billing exporter for retry bugs and write a report'
  expect(alike(fork, 'You are a fresh subagent. Review the billing exporter code for bugs in the retry path, then report.')).toBe(true)
  expect(alike(fork, 'Find where the sidebar colours are defined')).toBe(false)
  expect(alike('', fork)).toBe(false)
})
