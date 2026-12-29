// ACP pass-through in front of each vendor app: node acp-guard.js <cli> <command> [args...]
//
// 1. Owner gate. A subscription is one person's, so the app runs only turns
//    that the owner asked for. buzz-acp's owner-only mode also admits
//    "sibling" agents (any agent the owner authorized), which could relay
//    someone else's request. So every `session/prompt` is checked here: each
//    triggering event block the harness wrote (queue.rs format_event_block:
//    "Event ID / Channel / Kind / From: ... hex: <64 hex>)") must be signed
//    by the owner from BUZZ_AUTH_TAG. Otherwise the turn ends as a refusal
//    without reaching the app. Message text can add fake blocks but cannot
//    remove the harness's own, so any non-owner block refuses the turn.
// 2. Grok wants `authenticate {methodId: "cached_token"}` before the first
//    session (docs.grok.com/build/cli/headless-scripting#acp), which buzz-acp
//    does not send. When Grok's `initialize` answer offers it, this sends it.
// 3. No steering. buzz-acp can deliver a new mention into a running turn
//    through a steering extension; those requests are refused, and the
//    apps' steering capability is removed from their initialize answer, so
//    buzz-acp sends a new, checked session/prompt instead. (agentd also runs
//    these agents in queue mode, which never steers.)
// Everything else is relayed unchanged, line by line.
'use strict'
const { spawn } = require('child_process')
const readline = require('readline')

/** The owner's hex pubkey from the NIP-OA tag ["auth", owner, conditions, sig], or null. */
function ownerOf(authTag) {
  try {
    const tag = JSON.parse(authTag ?? '')
    return Array.isArray(tag) && tag[0] === 'auth' && /^[0-9a-f]{64}$/.test(tag[1]) ? tag[1] : null
  } catch { return null }
}

const HEADER = /^Event ID: [0-9a-f]{64}\r?\nChannel: [^\r\n]*\r?\nKind: \d+\r?\nFrom: [^\r\n]*\bhex: ([0-9a-f]{64})\)\r?$/gm

/** Authors of every event block in a prompt's text. */
function authors(text) {
  return [...text.matchAll(HEADER)].map(m => m[1])
}

/** Every string inside a JSON value (prompt content blocks, resources...). */
function strings(value, out = []) {
  if (typeof value === 'string') out.push(value)
  else if (Array.isArray(value)) value.forEach(v => strings(v, out))
  else if (value && typeof value === 'object') Object.values(value).forEach(v => strings(v, out))
  return out
}

/** Whether a session/prompt may reach the app: only when the owner is known,
 * the prompt carries at least one event block, and the owner signed every
 * one. Fails closed: Hive configures no heartbeat or initial prompt, so a
 * turn without an event block is not one the owner asked for. */
function promptAllowed(params, owner) {
  if (!owner) return false
  const found = authors(strings(params?.prompt).join('\n'))
  return found.length > 0 && found.every(a => a === owner)
}

// Requests that carry someone's words to the app. Steering (the mid-turn
// extensions buzz-acp uses) is refused outright: the gate also hides the
// apps' steering capability, so buzz-acp falls back to a new session/prompt,
// which is checked like any other.
const STEER_METHODS = new Set(['_session/steering', '_goose/unstable/session/steer'])

/** What to do with one client (buzz-acp) message: `{forward: true}` or
 * `{forward: false, reply}` where `reply` answers a refused request. */
function fromClientDecision(m, owner) {
  if (!m || typeof m !== 'object' || typeof m.method !== 'string') return { forward: true }
  const refuse = (reply) => ({ forward: false, reply: m.id === undefined ? null : reply })
  if (STEER_METHODS.has(m.method)) {
    return refuse({ jsonrpc: '2.0', id: m.id, error: { code: -32601, message: 'steering is not available for this agent' } })
  }
  if (m.method === 'session/prompt' && !promptAllowed(m.params, owner)) {
    return refuse({ jsonrpc: '2.0', id: m.id, result: { stopReason: 'refusal' } })
  }
  return { forward: true }
}

/** The app's answer to initialize, with its steering capability removed. */
function withoutSteering(m) {
  if (m?.result?._meta && 'steering' in m.result._meta) {
    const { steering, ...meta } = m.result._meta
    return { ...m, result: { ...m.result, _meta: meta } }
  }
  return m
}

const MAX_HELD_LINES = 256

function main() {
  const [cli, command, ...args] = process.argv.slice(2)
  if (!command) {
    process.stderr.write('hive: missing adapter command\n')
    process.exit(1)
  }
  const owner = ownerOf(process.env.BUZZ_AUTH_TAG)
  const app = spawn(command, args, { stdio: ['pipe', 'pipe', 'inherit'] })
  app.on('error', err => {
    process.stderr.write(`hive: ${cli || 'adapter'} failed to start: ${err.code || err.message}\n`)
    process.exit(1)
  })
  app.stdin.on('error', () => { /* child closed stdin; exit handler completes shutdown */ })
  app.on('exit', (code, signal) => process.exit(code ?? (signal ? 1 : 0)))
  process.stdin.on('end', () => { if (!app.stdin.destroyed && !app.stdin.writableEnded) app.stdin.end() })
  const toApp = line => {
    if (app.stdin.destroyed || app.stdin.writableEnded) return
    app.stdin.write(line + '\n')
  }
  const toClient = msg => process.stdout.write((typeof msg === 'string' ? msg : JSON.stringify(msg)) + '\n')

  const AUTH_ID = 'hive-grok-authenticate'
  let initId = null    // the client's initialize request id
  let held = null      // client lines held until Grok's authenticate is answered

  const fromClient = line => {
    let m = null
    try { m = JSON.parse(line) } catch { /* not JSON: relay */ }
    if (m && m.method === 'initialize' && initId === null) initId = m.id
    const decision = fromClientDecision(m, owner)
    if (!decision.forward) {
      process.stderr.write(`hive: refused ${m.method}: not asked for by the owner\n`)
      if (decision.reply) toClient(decision.reply)
      return
    }
    toApp(line)
  }
  readline.createInterface({ input: process.stdin }).on('line', line => {
    if (held) {
      if (held.length < MAX_HELD_LINES) held.push(line)
      else {
        // Reject overflowing requests explicitly so callers can retry once
        // authentication completes. Notifications never get a JSON-RPC reply.
        let request
        try { request = JSON.parse(line) } catch { /* malformed line */ }
        if (typeof request?.method === 'string' && request.id !== undefined) {
          toClient({ jsonrpc: '2.0', id: request.id, error: { code: -32000, message: 'Authentication queue full. Try again shortly.' } })
        } else {
          process.stderr.write(`hive: dropped queued line while waiting for ${cli} auth\n`)
        }
      }
      return
    }
    fromClient(line)
  })

  readline.createInterface({ input: app.stdout }).on('line', line => {
    let m = null
    try { m = JSON.parse(line) } catch { /* relay */ }
    if (m && m.id === AUTH_ID && held !== null) {
      if (m.error) process.stderr.write(`hive: ${cli} cached sign-in refused: ${m.error.message ?? ''}\n`)
      const lines = held; held = null
      lines.forEach(fromClient)
      return
    }
    const isInitAnswer = m && initId !== null && initId !== undefined && m.id === initId && !m.method
    toClient(isInitAnswer ? withoutSteering(m) : line)
    if (isInitAnswer) {
      initId = undefined
      if (cli === 'grok' && (m.result?.authMethods ?? []).some(a => a.id === 'cached_token')) {
        held = []
        toApp(JSON.stringify({ jsonrpc: '2.0', id: AUTH_ID, method: 'authenticate', params: { methodId: 'cached_token', _meta: { headless: true } } }))
      }
    }
  })
}

module.exports = { ownerOf, authors, promptAllowed, fromClientDecision, withoutSteering }
if (require.main === module) main()
