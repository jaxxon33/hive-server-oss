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
