#!/usr/bin/env node
/* Render public/og-invite.png and public/og-profile.png, the link-preview cards for
 * invites and profiles (the main site's is og.png, from og.mjs). Same fonts and
 * tokens as og.mjs. The portal is static, so these can't show a name or server:
 * they say what kind of link it is and nothing more.
 *
 * Run: node scripts/og-app.mjs
 */
import { readFile, writeFile } from 'node:fs/promises'
import { fileURLToPath } from 'node:url'
import { chromium } from 'playwright'

const root = new URL('../', import.meta.url)
const path = (p) => fileURLToPath(new URL(p, root))
const W = 1200
const H = 630

const font = await readFile(path('node_modules/@fontsource-variable/ibm-plex-sans/files/ibm-plex-sans-latin-wght-normal.woff2'))
const mark = await readFile(path('public/brand/telium-mark-gradient.svg'), 'utf8')
const markWhite = await readFile(path('public/brand/telium-mark-white.svg'), 'utf8')
const wordmark = await readFile(path('public/brand/telium-wordmark-light.svg'), 'utf8')
const uri = (svg) => `data:image/svg+xml;base64,${Buffer.from(svg).toString('base64')}`

const frame = (eyebrow, headline, art) => `<!doctype html><meta charset="utf-8">
<style>
  @font-face { font-family: "Plex"; src: url(data:font/woff2;base64,${font.toString('base64')}) format("woff2-variations"); font-weight: 100 700; }
  :root { --bg: oklch(21.5% 0.008 258); --fg: oklch(94.5% 0.004 250); --muted: oklch(70.5% 0.012 255); --border: oklch(31% 0.011 258); --panel: oklch(26% 0.01 258); --accent: #B68DF0; }
  * { margin: 0; box-sizing: border-box; }
  body { width: ${W}px; height: ${H}px; background: var(--bg); color: var(--fg); font-family: "Plex", sans-serif; position: relative; overflow: hidden; -webkit-font-smoothing: antialiased; }
  body::before { content: ""; position: absolute; inset: 0; background: radial-gradient(60% 80% at 85% 20%, rgba(182,141,240,.22), transparent 70%); }
  .left { position: absolute; left: 72px; top: 64px; bottom: 56px; width: 1056px; display: flex; flex-direction: column; justify-content: space-between; z-index: 1; }
  .mark { display: flex; align-items: center; gap: 18px; }
  .mark img { display: block; object-fit: contain; }
  .eyebrow { font-size: 24px; font-weight: 500; color: var(--accent); margin-bottom: 18px; }
  h1 { font-size: 80px; line-height: 1.06; max-width: 14ch; font-weight: 600; letter-spacing: -0.03em; text-wrap: balance; }
  footer { border-top: 1px solid var(--border); padding-top: 22px; font-size: 20px; color: var(--muted); display: flex; justify-content: space-between; }
  .art { position: absolute; right: 80px; top: 0; bottom: 0; width: 400px; display: flex; align-items: center; justify-content: center; z-index: 1; }
  .card { width: 380px; background: var(--panel); border: 1px solid var(--border); border-radius: 22px; box-shadow: 0 30px 80px rgba(0,0,0,.55); overflow: hidden; }
  .banner { height: 120px; background: linear-gradient(120deg, #6b4bb0, #B68DF0 60%, #e0b3ff); }
  .body { padding: 0 28px 30px; }
  .avatar { width: 120px; height: 120px; border-radius: 50%; background: var(--bg); border: 8px solid var(--panel); margin-top: -62px; display: flex; align-items: center; justify-content: center; }
  .avatar .in { width: 100%; height: 100%; border-radius: 50%; background: linear-gradient(140deg, #8a63d2, #B68DF0); display: flex; align-items: center; justify-content: center; }
  .bar { height: 18px; border-radius: 9px; background: var(--border); margin-top: 18px; }
  .btn { height: 44px; border-radius: 12px; background: var(--accent); margin-top: 26px; }
  .tile { width: 96px; height: 96px; border-radius: 26px; background: linear-gradient(140deg, #8a63d2, #B68DF0); display: flex; align-items: center; justify-content: center; }
  .tile.sm { width: 56px; height: 56px; border-radius: 16px; }
  .row { display: flex; align-items: center; gap: 18px; padding: 22px 28px; }
  .grow { flex: 1; } .grow .bar { margin: 0 0 10px; } .grow .bar:last-child { margin: 0; width: 60%; height: 14px; }
</style>
<div class="left">
  <div class="mark"><img src="${uri(mark)}" width="48" height="48"><img src="${uri(wordmark)}" width="120" height="48"></div>
  <div><div class="eyebrow">${eyebrow}</div><h1>${headline}</h1></div>
  <footer><span>Open source · Federated</span><span>telium.chat</span></footer>
</div>
<div class="art">${art}</div>`

const glyph = (n = 56) => `<img src="${uri(markWhite)}" width="${n}" height="${n}">`

const cards = {
  'og-invite.png': frame('Invitation', 'You’re invited to join a server on Telium.', ''),
  'og-profile.png': frame('Profile', 'Someone shared their Telium profile with you.', ''),
}

const browser = await chromium.launch({ executablePath: process.env.TELIUM_BROWSER_PATH || undefined })
const page = await browser.newPage({ viewport: { width: W, height: H }, deviceScaleFactor: 1 })
for (const [name, html] of Object.entries(cards)) {
  await page.setContent(html)
  await page.waitForFunction(() => document.fonts.status === 'loaded')
  await writeFile(path(`public/${name}`), await page.screenshot({ type: 'png' }))
  console.log('wrote public/' + name)
}
await browser.close()
