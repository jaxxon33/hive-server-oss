// node acp-check.js <cli>: is this CLI signed in? Opens one session through
// the same adapter an agent runs (bin/<cli>-acp) and prints one JSON line:
// {"signedIn":true,"models":[...]} or {"signedIn":false,"error":"..."}.
// Claude Code opens sessions even when signed out, so for it the CLI's own
// `auth status` decides; Grok's sessions open too slowly, so its own `whoami`
// does. Exits 0 whenever it could answer; the JSON says how.
'use strict'
const { spawn, execFile, execFileSync } = require('child_process')
const readline = require('readline')
const { grokSignedIn, grokModels } = require('./grok-status.js')

const cli = process.argv[2]
const children = new Set()
let finished = false
const cleanupChildren = () => {
  for (const child of children) {
    try {
      if (typeof child?.removeAllListeners === 'function') child.removeAllListeners('exit')
      if (typeof child?.kill === 'function') child.kill()
    } catch { /* best-effort cleanup */ }
  }
  children.clear()
}
const done = (signedIn, extra) => {
  if (finished) return
  finished = true
  cleanupChildren()
  process.stdout.write(JSON.stringify({ signedIn, ...extra }) + '\n')
  process.exit(0)
}
if (!['claude', 'chatgpt', 'antigravity', 'grok'].includes(cli)) done(false, { error: 'unknown CLI' })

// 24 s by default: inside agentd's 28 s cap, inside the apps' 30 s request
// limit. `./hive login` allows longer (HIVE_CHECK_DEADLINE_MS); no app waits there.
const deadline = Math.min(Math.max(Number(process.env.HIVE_CHECK_DEADLINE_MS) || 24000, 1000), 120000)
setTimeout(() => done(false, { error: `the ${cli} app did not answer in time; try Check sign-in again` }), deadline).unref()

if (cli === 'claude') {
  let status = {}
  try {
    status = JSON.parse(execFileSync('/opt/hive-cli/node_modules/@anthropic-ai/claude-code-linux-x64/claude', ['auth', 'status', '--json'],
      { env: { ...process.env, CLAUDE_CONFIG_DIR: '/login' }, encoding: 'utf8', timeout: Math.min(30000, deadline), stdio: ['ignore', 'pipe', 'ignore'] }))
  } catch { /* signed out: non-zero exit */ }
  if (status.loggedIn !== true) done(false, { error: 'Claude is not signed in' })
  if (status.authMethod !== 'claude.ai') done(false, { error: 'Claude is signed in without a Claude subscription' })
}

if (cli === 'grok') {
  // A Grok session takes ~20 s to open in a fresh container, too slow for the
  // apps' 30 s request. Ask the CLI itself, side by side: `whoami` (~6 s)
  // decides, `models` (~15 s) lists the plan's models. Neither output leaves
  // this check except the model names (whoami prints the account's email).
  const grok = (args, timeout) => new Promise(resolve => {
    const child = execFile('/opt/hive-cli/grok/grok', ['--no-auto-update', ...args], { env: { ...process.env, GROK_HOME: '/login' }, timeout, encoding: 'utf8' },
      (error, stdout) => {
        children.delete(child)
        resolve(error ? null : stdout)
      })
    if (child) children.add(child)
  })
  const timeout = Math.max(1, deadline - 2000)
  Promise.all([grok(['whoami'], timeout), grok(['models'], timeout)]).then(([who, list]) => {
    if (!grokSignedIn(who)) done(false, { error: 'Grok is not signed in' })
    done(true, { models: grokModels(list) })
  }).catch(() => done(false, { error: 'the grok app stopped responding' }))
} else {
  session()
}

function session() {
const agent = spawn(`/opt/hive/bin/${cli}-acp`, [], { stdio: ['pipe', 'pipe', 'ignore'] })
if (agent) children.add(agent)
// A missing adapter or a closed handshake pipe should still give agentd
// a JSON answer without exposing local paths or raw process errors.
agent.on('error', () => done(false, { error: `the ${cli} app could not start` }))
agent.stdin.on('error', () => done(false, { error: `the ${cli} app stopped responding` }))
const waiting = new Map()
let next = 0
readline.createInterface({ input: agent.stdout }).on('line', line => {
  let m; try { m = JSON.parse(line) } catch { return }
  if (m && m.id !== undefined && !m.method && waiting.has(m.id)) { waiting.get(m.id)(m); waiting.delete(m.id) }
})
agent.on('exit', () => {
  children.delete(agent)
  done(false, { error: `the ${cli} app exited` })
})
const request = (method, params) => new Promise((resolve, reject) => {
  const id = ++next; waiting.set(id, resolve)
  try {
    agent.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
  } catch (err) {
    waiting.delete(id)
    reject(err)
  }
})


;(async () => {
  // The handshake the pinned buzz-acp opens with (acp.rs build_initialize_params),
  // so a check passes only if the agent's own start would.
  const init = await request('initialize', { protocolVersion: 2, clientCapabilities: { auth: { terminal: true }, _meta: { goose: { customNotifications: true }, 'terminal-auth': true } }, clientInfo: { name: 'buzz-acp', version: '0.1.0' } })
  if (init.error) done(false, { error: init.error.message })
  const session = await request('session/new', { cwd: process.cwd(), mcpServers: [] })
  if (session.error) done(false, { error: [session.error.message, session.error.data].filter(x => typeof x === 'string').join(': ') })
  const r = session.result ?? {}
  const models = new Set()
  for (const o of r.configOptions ?? []) if (o.category === 'model' || o.id === 'model') for (const v of o.options ?? []) if (v.value) models.add(v.value)
  for (const m of r.models?.availableModels ?? []) if (m.modelId) models.add(m.modelId)
  done(true, { models: [...models] })
})().catch(() => done(false, { error: `the ${cli} app stopped responding` }))
}
