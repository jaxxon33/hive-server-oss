// Reading the Grok Build CLI's own answers (2.0.15), for acp-check.js.
'use strict'

/** `grok whoami` exits 0 either way, so only its explicit signed-in line
 * counts: "✓ Logged in as <account>". Signed out it prints "Not logged in". */
function grokSignedIn(whoami) {
  const text = String(whoami ?? '')
  return /^\s*✓ Logged in as \S/m.test(text) && !/not logged in/i.test(text)
}

/** Model ids from `grok models`: lines "  - <id>" or "  * <id> (default)". */
function grokModels(list) {
  return [...String(list ?? '').matchAll(/^\s+[-*] (\S+)/gm)].map(m => m[1])
}

module.exports = { grokSignedIn, grokModels }
