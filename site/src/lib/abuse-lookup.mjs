/* Pure helpers for the abuse-contact lookup on /abuse, shared by the page's
 * browser script and its node tests. Nothing here touches the network except
 * `lookupLive`, which only runs when the visitor presses the button. */

const HOST = /^(?=.{1,253}$)(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z][a-z0-9-]{0,61}[a-z0-9]$/

/** The server domain in whatever the visitor pasted: `@name:domain`,
 *  a link, or a bare domain. Null when it is not a plausible public host. */
export function parseDomain(input) {
  let value = String(input ?? '').trim()
  if (!value) return null
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(value)) {
    try {
      value = new URL(value).hostname
    } catch {
      return null
    }
  } else if (value.startsWith('@') || /^[^/:]+:[^/]*[a-z]/i.test(value)) {
    // `@name:domain` or `name:domain`; a numeric suffix is a port, not this.
    value = value.slice(value.indexOf(':') + 1)
  }
  value = value.split(/[/?#]/)[0].replace(/:\d+$/, '').replace(/\.$/, '').toLowerCase()
  return HOST.test(value) ? value : null
}

/** A contact as something safe to render: only mailto: and https: become links. */
export function safeContact(raw) {
  const value = typeof raw === 'string' ? raw.trim().slice(0, 300) : ''
  if (!value) return null
  if (/^mailto:/i.test(value)) {
    const address = value.slice(7).split('?')[0]
    return /^[^\s@<>"]+@[^\s@<>"]+$/.test(address) ? { href: 'mailto:' + address, label: address } : { label: value }
  }
  if (/^https:\/\//i.test(value)) {
    try {
      const url = new URL(value)
      return { href: url.href, label: url.host + (url.pathname === '/' ? '' : url.pathname) }
    } catch {
      return { label: value }
    }
  }
  if (/^[^\s@<>"]+@[^\s@<>":]+\.[^\s@<>"]+$/.test(value)) return { href: 'mailto:' + value, label: value }
  return { label: value }
}

/** Same rules as the probe's telium.txt pointer: one HTTPS line naming the
 *  account domain or a subdomain of it, no path, port or credentials. */
export function parseTxtPointer(body, domain) {
  if (typeof body !== 'string' || new TextEncoder().encode(body).length > 512) throw new Error('telium.txt is too long')
  const line = body.trim()
  if (!line || /[\r\n]/.test(line)) throw new Error('telium.txt must be one line')
  const target = new URL(/^[a-z]+:\/\//i.test(line) ? line : 'https://' + line)
  const host = target.hostname.toLowerCase()
  if (target.protocol !== 'https:' || target.username || target.password || target.port
    || target.pathname !== '/' || target.search || target.hash
    || !(host === domain || host.endsWith('.' + domain))) {
    throw new Error('telium.txt does not point at this domain')
  }
  return target.origin
}

/** `.well-known`'s `api` may be a host, host:port or origin. HTTPS only. */
export function toOrigin(api, domain) {
  const value = typeof api === 'string' ? api.trim().replace(/\/+$/, '') : ''
  if (!value) return 'https://' + domain
  const url = new URL(/^[a-z]+:\/\//i.test(value) ? value : 'https://' + value)
  if (url.protocol !== 'https:' || url.username || url.password) throw new Error('the server advertises a non-HTTPS API')
  return url.origin
}

const getJson = async (url, signal) => {
  const response = await fetch(url, { signal, credentials: 'omit', referrerPolicy: 'no-referrer', redirect: 'error' })
  if (!response.ok) throw new Error(`${new URL(url).host} answered ${response.status}`)
  return response.json()
}

/** Ask the server itself. Resolves to what it publishes; throws a readable
 *  sentence when it is unreachable or is not a Telium server. */
export async function lookupLive(domain, { timeoutMs = 8000 } = {}) {
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), timeoutMs)
  const { signal } = controller
  try {
    let wellKnown
    try {
      wellKnown = await getJson(`https://${domain}/.well-known/telium/server`, signal)
      if (String(wellKnown?.server_name ?? '').toLowerCase() !== domain) throw new Error('mismatch')
    } catch (error) {
      if (signal.aborted) throw error
      const response = await fetch(`https://${domain}/telium.txt`, { signal, credentials: 'omit', referrerPolicy: 'no-referrer', redirect: 'error' })
      if (!response.ok) throw new Error(`${domain} does not look like a Telium server`)
      const origin = parseTxtPointer(await response.text(), domain)
      wellKnown = await getJson(`${origin}/.well-known/telium/server`, signal)
      if (String(wellKnown?.server_name ?? '').toLowerCase() !== domain || toOrigin(wellKnown.api, domain) !== origin) {
        throw new Error(`${domain}'s discovery documents disagree about which server it is`)
      }
    }
    const api = toOrigin(wellKnown.api, domain)
    const caps = await getJson(`${api}/_telium/v1/capabilities`, signal)
    const contact = caps?.media?.abuse_contact
    return {
      serverName: domain,
      abuseContact: typeof contact === 'string' && contact.trim() ? contact.trim() : null,
      movedTo: typeof wellKnown.moved_to === 'string' ? wellKnown.moved_to : null,
    }
  } catch (error) {
    if (signal.aborted) throw new Error(`${domain} did not answer within ${Math.round(timeoutMs / 1000)} seconds`)
    if (error instanceof TypeError) throw new Error(`could not reach ${domain}, or it does not allow this check`)
    throw error
  } finally {
    clearTimeout(timer)
  }
}
