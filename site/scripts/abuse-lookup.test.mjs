import { test } from 'node:test'
import assert from 'node:assert/strict'
import { parseDomain, parseTxtPointer, safeContact, toOrigin } from '../src/lib/abuse-lookup.mjs'

test('finds the domain in every shape a visitor pastes', () => {
  for (const [input, expected] of [
    ['notdiscord.fyi', 'notdiscord.fyi'],
    ['  NotDiscord.FYI. ', 'notdiscord.fyi'],
    ['@alice:yapper.cloud', 'yapper.cloud'],
    ['alice:yapper.cloud', 'yapper.cloud'],
    ['https://chat.example.org/invite/abc', 'chat.example.org'],
    ['example.org:8448', 'example.org'],
    ['example.org/some/path', 'example.org'],
  ]) assert.equal(parseDomain(input), expected, input)
})

test('refuses what is not a public host', () => {
  for (const input of ['', 'localhost', 'not a domain', '192.168.1.1', 'javascript:alert(1)', '@alice', 'a..b.com']) {
    assert.equal(parseDomain(input), null, input)
  }
})

test('only mailto and https contacts become links', () => {
  assert.deepEqual(safeContact('mailto:abuse@example.org'), { href: 'mailto:abuse@example.org', label: 'abuse@example.org' })
  assert.deepEqual(safeContact('abuse@example.org'), { href: 'mailto:abuse@example.org', label: 'abuse@example.org' })
  assert.equal(safeContact('https://example.org/report').href, 'https://example.org/report')
  assert.deepEqual(safeContact('javascript:alert(1)'), { label: 'javascript:alert(1)' })
  assert.deepEqual(safeContact('http://example.org'), { label: 'http://example.org' })
  assert.equal(safeContact(''), null)
  assert.equal(safeContact(null), null)
})

test('telium.txt may only point at the domain itself', () => {
  assert.equal(parseTxtPointer('telium.example.org\n', 'example.org'), 'https://telium.example.org')
  assert.throws(() => parseTxtPointer('evil.com', 'example.org'))
  assert.throws(() => parseTxtPointer('http://telium.example.org', 'example.org'))
  assert.throws(() => parseTxtPointer('telium.example.org:8443', 'example.org'))
})

test('the advertised API must be HTTPS', () => {
  assert.equal(toOrigin('', 'example.org'), 'https://example.org')
  assert.equal(toOrigin('api.example.org:8443', 'example.org'), 'https://api.example.org:8443')
  assert.throws(() => toOrigin('http://api.example.org', 'example.org'))
})
