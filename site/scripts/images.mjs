// Convert the PNG screenshots and logo in ../assets into WebP files under
// docs/public/images so the site never ships the multi-megabyte originals.
// The README keeps using the PNGs; this script only reads them.
import { mkdir, readdir, stat, writeFile } from 'node:fs/promises'
import { dirname, join, parse } from 'node:path'
import { fileURLToPath } from 'node:url'
import sharp from 'sharp'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const src = join(root, '..', 'assets')
const out = join(root, 'docs', 'public', 'images')

// Widest size each image is shown at on the site (2x for retina screens).
const MAX_WIDTH = 2000

async function isFresh(input, output) {
  try {
    const [a, b] = await Promise.all([stat(input), stat(output)])
    return b.mtimeMs >= a.mtimeMs
  } catch {
    return false
  }
}

await mkdir(out, { recursive: true })
const files = (await readdir(src)).filter((f) => f.endsWith('.png'))
let converted = 0

for (const file of files) {
  const input = join(src, file)
  const { name } = parse(file)

  if (name === 'namo-logo') {
    const targets = [
      [join(out, 'namo-logo.webp'), (img) => img.resize(512).webp({ quality: 90 })],
      [join(root, 'docs', 'public', 'favicon.png'), (img) => img.resize(64).png()],
    ]
    for (const [output, encode] of targets) {
      if (await isFresh(input, output)) continue
      await encode(sharp(input)).toFile(output)
      converted++
    }
    continue
  }

  const output = join(out, `${name}.webp`)
  if (await isFresh(input, output)) continue
  // Screenshots with flat UI colors often compress better losslessly, so
  // encode both ways and keep whichever file is smaller.
  const resized = sharp(input).resize({ width: MAX_WIDTH, withoutEnlargement: true })
  const [lossy, lossless] = await Promise.all([
    resized.clone().webp({ quality: 85, effort: 5 }).toBuffer(),
    resized.clone().webp({ lossless: true, effort: 5 }).toBuffer(),
  ])
  await writeFile(output, lossy.length <= lossless.length ? lossy : lossless)
  converted++
}

console.log(`images: ${converted} converted, ${files.length + 1 - converted} up to date -> ${out}`)
