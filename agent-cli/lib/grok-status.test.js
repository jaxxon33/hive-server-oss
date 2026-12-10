// node --test agent-cli/lib/grok-status.test.js
'use strict'
const test = require('node:test')
const assert = require('node:assert')
const { grokSignedIn, grokModels } = require('./grok-status.js')

test('only an explicit signed-in line counts', () => {
  assert.equal(grokSignedIn('✓ Logged in as someone@example.com\n'), true)
  // Observed from grok 2.0.15 with an empty GROK_HOME (exit 0).
  assert.equal(grokSignedIn('Not logged in\n'), false)
  for (const other of ['', null, 'Logged in', 'You are not logged in. Run grok login.', 'error: ✓ Logged in as \n']) {
    assert.equal(grokSignedIn(other), false, JSON.stringify(other))
  }
})

test('model ids are read from the list', () => {
  const list = 'You are logged in with cursor.com.\n\nDefault model: grok-4.7\n\nAvailable models:\n  - default\n  * grok-4.7 (default)\n  - claude-opus-5-5\n'
  assert.deepEqual(grokModels(list), ['default', 'grok-4.7', 'claude-opus-5-5'])
  assert.deepEqual(grokModels(null), [])
})
