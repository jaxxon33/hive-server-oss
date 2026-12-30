'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const { spawnSync } = require('node:child_process')

// Run the real check in a child process, substituting only the adapter.
function check(stub) {
  const run = spawnSync(process.execPath, ['-e', `
    const cp = require('node:child_process')
    const spawn = cp.spawn
    cp.spawn = () => { ${stub} }
    require('./acp-check.js')
  `, 'check', 'chatgpt'], { cwd: __dirname, encoding: 'utf8', timeout: 5000 })
  assert.equal(run.status, 0, run.stderr)
  return JSON.parse(run.stdout)
}

test('missing adapters return one safe JSON error', () => {
  assert.deepEqual(check("return spawn('/missing-hive-test-adapter')"),
    { signedIn: false, error: 'the chatgpt app could not start' })
})

test('a broken input pipe returns a JSON error', () => {
  const result = check(`
    const child = new (require('node:events').EventEmitter)()
    child.stdout = new (require('node:stream').PassThrough)()
    child.stdin = new (require('node:stream').Writable)({
      write(chunk, enc, cb) { cb(new Error('pipe closed')) }
    })
    return child
  `)
  assert.deepEqual(result, { signedIn: false, error: 'the chatgpt app stopped responding' })
})

test('synchronous write failures return one safe JSON error without crashing', () => {
  const result = check(`
    const child = new (require('node:events').EventEmitter)()
    child.stdout = new (require('node:stream').PassThrough)()
    child.stdin = new (require('node:stream').Writable)({ write(c, e, cb) { cb() } })
    child.stdin.write = () => { throw new Error('sync EPIPE') }
    let killed = false
    child.kill = () => { killed = true }
    return child
  `)
  assert.deepEqual(result, { signedIn: false, error: 'the chatgpt app stopped responding' })
})

test('deadline timeout terminates the spawned adapter before exiting', () => {
  const run = spawnSync(process.execPath, ['-e', `
    const fs = require('node:fs')
    const cp = require('node:child_process')
    cp.spawn = () => {
      const child = new (require('node:events').EventEmitter)()
      child.stdout = new (require('node:stream').PassThrough)()
      child.stdin = new (require('node:stream').Writable)({ write(c, e, cb) { cb() } })
      const keepAlive = setInterval(() => {}, 10000)
      child.kill = () => { clearInterval(keepAlive); fs.writeFileSync(process.env.KILL_MARKER, 'killed') }
      return child
    }
    require('./acp-check.js')
  `, 'check', 'chatgpt'], {
    cwd: __dirname,
    encoding: 'utf8',
    timeout: 5000,
    env: { ...process.env, HIVE_CHECK_DEADLINE_MS: '1000', KILL_MARKER: require('node:path').join(require('node:os').tmpdir(), `hive-acp-kill-${process.pid}`) },
  })
  const marker = require('node:path').join(require('node:os').tmpdir(), `hive-acp-kill-${process.pid}`)
  assert.equal(run.status, 0, run.stderr)
  assert.deepEqual(JSON.parse(run.stdout), { signedIn: false, error: 'the chatgpt app did not answer in time; try Check sign-in again' })
  assert.equal(require('node:fs').readFileSync(marker, 'utf8'), 'killed')
  require('node:fs').unlinkSync(marker)
})
