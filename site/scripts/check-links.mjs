// Check every internal link, image, and anchor in the built site.
// Usage: node scripts/check-links.mjs <dist-dir>
// Resolves paths the way Workers Static Assets does with clean URLs:
// /foo -> foo.html or foo/index.html, /foo/ -> foo/index.html.
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs'
import { join, posix, relative, resolve, sep } from 'node:path'

const dist = resolve(process.argv[2] ?? 'docs/.vitepress/dist')
if (!existsSync(dist)) {
  console.error(`check-links: ${dist} does not exist. Run the build first.`)
  process.exit(1)
}

function walk(dir) {
  return readdirSync(dir).flatMap((name) => {
    const full = join(dir, name)
    return statSync(full).isDirectory() ? walk(full) : [full]
  })
}

const files = walk(dist)
const pages = files.filter((f) => f.endsWith('.html'))
const idCache = new Map()

function resolveTarget(urlPath) {
  const clean = decodeURIComponent(urlPath).replace(/^\/+/, '')
  const candidates = clean === '' || clean.endsWith('/')
    ? [join(clean, 'index.html')]
    : [clean, `${clean}.html`, join(clean, 'index.html')]
  for (const c of candidates) {
    const full = join(dist, c)
    if (existsSync(full) && statSync(full).isFile()) return full
  }
  return null
}

function idsOf(file) {
  if (!idCache.has(file)) {
    const html = readFileSync(file, 'utf8')
    idCache.set(file, new Set([...html.matchAll(/\sid="([^"]+)"/g)].map((m) => m[1])))
  }
  return idCache.get(file)
}

const errors = []
let checked = 0

for (const page of pages) {
  const html = readFileSync(page, 'utf8')
  const pageUrl = '/' + relative(dist, page).split(sep).join('/')
  for (const m of html.matchAll(/\s(?:href|src)="([^"]+)"/g)) {
    const raw = m[1].replaceAll('&amp;', '&')
    if (/^(?:[a-z][a-z0-9+.-]*:|\/\/)/i.test(raw)) continue // external, mailto:, data:, javascript:
    const [pathPart, hash] = raw.split('#')
    const absPath = pathPart === '' ? pageUrl : posix.resolve(posix.dirname(pageUrl), pathPart.split('?')[0])
    const keepSlash = pathPart.endsWith('/') && !absPath.endsWith('/') ? '/' : ''
    checked++
    const target = pathPart === '' ? page : resolveTarget(absPath + keepSlash)
    if (!target) {
      errors.push(`${pageUrl}: missing ${raw}`)
      continue
    }
    if (hash && target.endsWith('.html') && !idsOf(target).has(decodeURIComponent(hash))) {
      errors.push(`${pageUrl}: missing anchor ${raw}`)
    }
  }
}

if (errors.length) {
  console.error(`check-links: ${errors.length} broken of ${checked} internal links in ${pages.length} pages`)
  for (const e of [...new Set(errors)]) console.error(`  ${e}`)
  process.exit(1)
}
console.log(`check-links: ${checked} internal links in ${pages.length} pages, all OK`)
