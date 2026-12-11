// Runs the apps/web unit tests with node's built-in TS stripping.
//
// `node --experimental-strip-types` only exists from node 22.6. On an older
// node the flag is rejected with `node: bad option`, which says nothing about
// the real cause or the fix. Fail with something actionable instead, then hand
// off to the test runner unchanged.
import { spawn } from 'node:child_process'
import { readdirSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const MIN = [22, 6]
const [major, minor] = process.versions.node.split('.').map(Number)
const tooOld = major < MIN[0] || (major === MIN[0] && minor < MIN[1])

if (tooOld) {
  console.error(
    [
      '',
      `The web tests need Node >= ${MIN.join('.')} (type stripping); this is ${process.versions.node}.`,
      'Install a newer Node, or run them with one that already is:',
      '',
      '  nvm install 22 && nvm use 22 && pnpm --dir apps/web test',
      '  /opt/node24/bin/node scripts/run-tests.mjs   # if node 24 is installed there',
      ''
    ].join('\n')
  )
  process.exit(1)
}

const here = dirname(fileURLToPath(import.meta.url))
const specDir = join(here, '..', 'src', 'lib')
const specs = readdirSync(specDir)
  .filter((name) => name.endsWith('.test.ts'))
  .map((name) => join(specDir, name))

if (!specs.length) {
  console.error(`No *.test.ts files found under ${specDir}`)
  process.exit(1)
}

const child = spawn(
  process.execPath,
  ['--experimental-strip-types', '--test', ...specs],
  { stdio: 'inherit' }
)
child.on('exit', (code, signal) => {
  if (signal) process.kill(process.pid, signal)
  else process.exit(code ?? 1)
})
