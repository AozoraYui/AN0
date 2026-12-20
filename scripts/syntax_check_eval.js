import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const rootDir = path.dirname(path.dirname(fileURLToPath(import.meta.url)))
const targetDirs = ['apps', 'client', 'model', 'tools', 'utils', 'scripts']
const files = [path.join(rootDir, 'index.js')].filter(p => fs.existsSync(p))

function collectJsFiles(dirPath) {
    if (!fs.existsSync(dirPath)) return
    for (const entry of fs.readdirSync(dirPath, { withFileTypes: true })) {
        if (entry.name.startsWith('.')) continue
        const fullPath = path.join(dirPath, entry.name)
        if (entry.isDirectory()) {
            collectJsFiles(fullPath)
        } else if (entry.isFile() && entry.name.endsWith('.js')) {
            files.push(fullPath)
        }
    }
}

for (const dir of targetDirs) collectJsFiles(path.join(rootDir, dir))
files.sort()

for (const file of files) {
    execFileSync(process.execPath, ['--check', file], { stdio: 'inherit' })
}

console.log(`Syntax check eval: ${files.length} JS files passed`)
