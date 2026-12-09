// ACP pass-through for the Grok Build CLI. Grok wants the client to call
// `authenticate` with its cached sign-in before the first session (see
// docs.grok.com/build/cli/headless-scripting#acp); buzz-acp does not. Once
// Grok's `initialize` answer offers `cached_token`, this sends that one call,
// then relays every message unchanged in both directions. Without that offer
// (not signed in) it only relays, and Grok answers "Authentication required".
'use strict'
const { spawn } = require('child_process')
const readline = require('readline')

const grok = spawn('/opt/hive-cli/grok/grok', ['--no-auto-update', 'agent', 'stdio'], { stdio: ['pipe', 'pipe', 'inherit'] })
grok.on('exit', (code, signal) => process.exit(code ?? (signal ? 1 : 0)))
process.stdin.on('end', () => grok.stdin.end())

const AUTH_ID = 'hive-grok-authenticate'
let initId = null      // the client's initialize request
let gate = null        // client lines held until authenticate is answered
const send = line => grok.stdin.write(line + '\n')

readline.createInterface({ input: process.stdin }).on('line', line => {
  if (gate) { gate.push(line); return }
  try {
    const m = JSON.parse(line)
    if (m.method === 'initialize' && initId === null) initId = m.id
  } catch { /* not JSON: relay as is */ }
  send(line)
})

readline.createInterface({ input: grok.stdout }).on('line', line => {
  let m = null
  try { m = JSON.parse(line) } catch { /* relay */ }
  if (m && m.id === AUTH_ID) {
    const held = gate; gate = null
    if (m.error) process.stderr.write(`grok: cached sign-in refused: ${m.error.message ?? ''}\n`)
    for (const l of held) send(l)
    return
  }
  process.stdout.write(line + '\n')
  if (m && initId !== null && m.id === initId && !m.method) {
    initId = undefined
    const offered = (m.result?.authMethods ?? []).some(a => a.id === 'cached_token')
    if (offered) {
      gate = []
      send(JSON.stringify({ jsonrpc: '2.0', id: AUTH_ID, method: 'authenticate', params: { methodId: 'cached_token', _meta: { headless: true } } }))
    }
  }
})
