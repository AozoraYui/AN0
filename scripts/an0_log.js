#!/usr/bin/env node
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { getBeijingDate, LEGACY_LOG_FILE_PREFIX, LOG_FILE_PREFIX } from '../utils/plugin_logger.js'

const PLUGIN_DIR = path.dirname(path.dirname(fileURLToPath(import.meta.url)))
const DEFAULT_LOG_DIR = path.join(PLUGIN_DIR, 'logs')
const RECORD_HEADER_PATTERN = /^\[(\d{2}:\d{2}:\d{2}\.\d{3})\]\[([A-Z]{4,5})\s*\]\s(.*)$/
const COMPACT_CONTEXT_PATTERN = /^\[(mobile|qq-bot|qq|[a-z0-9_-]+)(?:\s+([0-9a-fA-F:.]+))?(?:\s+(#[A-Za-z0-9_.:-]+))?\]\s*/
const LEGACY_CONTEXT_PATTERN = /^\[source=([a-z0-9_-]+)(?:\s+ip=([0-9a-fA-F:.]+))?(?:\s+request=([A-Za-z0-9_.:-]+))?\]\s*/
const LEVEL_WEIGHT = { TRACE: 10, DEBUG: 20, INFO: 30, MARK: 35, WARN: 40, ERROR: 50, FATAL: 60 }

const ANSI = {
    reset: '\u001B[0m',
    dim: '\u001B[2m',
    bold: '\u001B[1m',
    cyan: '\u001B[36m',
    green: '\u001B[32m',
    yellow: '\u001B[33m',
    red: '\u001B[31m',
    magenta: '\u001B[35m',
    blue: '\u001B[34m'
}

export function parseLogEntries(content) {
    const lines = String(content ?? '').replace(/\r\n?/g, '\n').split('\n')
    const entries = []
    let current = null

    for (const line of lines) {
        if (!line && !current) continue
        const header = line.match(RECORD_HEADER_PATTERN)
        if (header) {
            if (current) entries.push(finalizeEntry(current))
            const [, timestamp, rawLevel, rest] = header
            const parsedCtx = extractEntryContext(rest)
            current = {
                timestamp,
                level: rawLevel.trim(),
                source: parsedCtx.source,
                ip: parsedCtx.ip,
                requestId: parsedCtx.requestId,
                lines: [line],
                bodyLines: [parsedCtx.body]
            }
        } else if (current) {
            if (line.length > 0) {
                current.lines.push(line)
                current.bodyLines.push(line.trimStart())
            }
        }
    }
    if (current) entries.push(finalizeEntry(current))
    return entries
}

function extractEntryContext(rest) {
    const compact = rest.match(COMPACT_CONTEXT_PATTERN)
    if (compact) {
        return {
            source: compact[1] || '',
            ip: compact[2] || '',
            requestId: compact[3] ? compact[3].replace(/^#/, '') : '',
            body: rest.slice(compact[0].length)
        }
    }
    const legacy = rest.match(LEGACY_CONTEXT_PATTERN)
    if (legacy) {
        return {
            source: legacy[1] === 'mobile_client' ? 'mobile' : (legacy[1] || ''),
            ip: legacy[2] || '',
            requestId: legacy[3] || '',
            body: rest.slice(legacy[0].length)
        }
    }
    return { source: '', ip: '', requestId: '', body: rest }
}

function finalizeEntry(entry) {
    return {
        timestamp: entry.timestamp,
        level: entry.level,
        source: entry.source,
        ip: entry.ip,
        requestId: entry.requestId,
        message: entry.bodyLines.join('\n'),
        raw: entry.lines.join('\n')
    }
}

export function filterLogEntries(entries, filters = {}) {
    const minWeight = filters.error
        ? LEVEL_WEIGHT.ERROR
        : (filters.warn ? LEVEL_WEIGHT.WARN : 0)
    const reqNeedle = String(filters.req || '').trim().replace(/^#/, '').toLowerCase()
    const ipNeedle = String(filters.ip || '').trim().toLowerCase()
    const userNeedle = String(filters.user || '').trim().toLowerCase()
    const grepNeedle = String(filters.grep || '').trim().toLowerCase()

    return entries.filter(entry => {
        if (minWeight > 0 && (LEVEL_WEIGHT[entry.level] || 0) < minWeight) return false
        if (filters.mobile && entry.source !== 'mobile') return false
        if (filters.qq && entry.source !== 'qq' && entry.source !== 'qq-bot') return false
        if (ipNeedle) {
            const ipMatch = entry.ip.toLowerCase().includes(ipNeedle)
                || entry.raw.toLowerCase().includes(`ip=${ipNeedle}`)
            if (!ipMatch) return false
        }
        if (reqNeedle) {
            const reqMatch = entry.requestId.toLowerCase().includes(reqNeedle)
                || entry.raw.toLowerCase().includes(reqNeedle)
            if (!reqMatch) return false
        }
        if (userNeedle && !entry.raw.toLowerCase().includes(userNeedle)) return false
        if (grepNeedle && !entry.raw.toLowerCase().includes(grepNeedle)) return false
        return true
    })
}

export function colorizeLogEntry(rawRecord, useColor = true) {
    if (!useColor) return rawRecord
    const lines = String(rawRecord || '').split('\n')
    return lines.map((line, index) => {
        if (index === 0) {
            return line
                .replace(/^\[(\d{2}:\d{2}:\d{2}\.\d{3})\]\[([A-Z]{4,5}\s*)\]/, (_m, ts, lvl) => {
                    const cleanLvl = lvl.trim()
                    const lvlColor = cleanLvl === 'ERROR' || cleanLvl === 'FATAL'
                        ? `${ANSI.bold}${ANSI.red}`
                        : cleanLvl === 'WARN'
                            ? ANSI.yellow
                            : cleanLvl === 'DEBUG' || cleanLvl === 'TRACE'
                                ? ANSI.dim
                                : ANSI.green
                    return `${ANSI.dim}[${ts}]${ANSI.reset}${lvlColor}[${lvl}]${ANSI.reset}`
                })
                .replace(/(\[(?:mobile|qq-bot|qq)[^\]]*\])/, `${ANSI.cyan}$1${ANSI.reset}`)
                .replace(/(▶\s*[^|]+)(?=\|)/, `${ANSI.bold}${ANSI.cyan}$1${ANSI.reset}`)
                .replace(/(✔\s*[^|]+)(?=\|)/, `${ANSI.bold}${ANSI.green}$1${ANSI.reset}`)
                .replace(/(⚙\s*[^|]+)(?=\|)/, `${ANSI.magenta}$1${ANSI.reset}`)
                .replace(/((?:⚠|↻)\s*[^|]+)(?=\|)/, `${ANSI.yellow}$1${ANSI.reset}`)
                .replace(/(✖\s*[^|]+)(?=\|)/, `${ANSI.bold}${ANSI.red}$1${ANSI.reset}`)
        }
        return line.replace(/^(\s*└─\s*(?:输入|输出):)/, `${ANSI.dim}$1${ANSI.reset}`)
    }).join('\n')
}

function readSingleLogFile(filePath) {
    if (!fs.existsSync(filePath)) return ''
    if (filePath.endsWith('.zst')) {
        const res = spawnSync('zstd', ['-dc', filePath], { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 })
        if (res.error || res.status !== 0) {
            throw new Error(`解压日志失败 (${path.basename(filePath)}): ${res.stderr || res.error?.message || res.status}`)
        }
        return res.stdout
    }
    return fs.readFileSync(filePath, 'utf8')
}

export function resolveLogFilesForDate(logDir, date) {
    const candidates = [
        path.join(logDir, `${LEGACY_LOG_FILE_PREFIX}${date}.log.zst`),
        path.join(logDir, `${LEGACY_LOG_FILE_PREFIX}${date}.log`),
        path.join(logDir, `${LOG_FILE_PREFIX}${date}.log.zst`),
        path.join(logDir, `${LOG_FILE_PREFIX}${date}.log`)
    ]
    return candidates.filter(candidate => fs.existsSync(candidate))
}

function parseCliArgs(argv) {
    const opts = {
        date: getBeijingDate(),
        lines: 40,
        follow: false,
        mobile: false,
        qq: false,
        warn: false,
        error: false,
        ip: '',
        req: '',
        user: '',
        grep: '',
        color: Boolean(process.stdout.isTTY),
        logDir: DEFAULT_LOG_DIR,
        help: false
    }
    for (let i = 0; i < argv.length; i++) {
        const arg = argv[i]
        if (arg === '-h' || arg === '--help') opts.help = true
        else if (arg === '-f' || arg === '--follow') opts.follow = true
        else if (arg === '--mobile') opts.mobile = true
        else if (arg === '--qq') opts.qq = true
        else if (arg === '--warn') opts.warn = true
        else if (arg === '--error') opts.error = true
        else if (arg === '--no-color') opts.color = false
        else if (arg === '--color') opts.color = true
        else if ((arg === '-n' || arg === '--lines') && argv[i + 1]) opts.lines = Math.max(0, Number.parseInt(argv[++i], 10) || 0)
        else if ((arg === '-d' || arg === '--date') && argv[i + 1]) opts.date = argv[++i]
        else if (arg === '--ip' && argv[i + 1]) opts.ip = argv[++i]
        else if (arg === '--req' && argv[i + 1]) opts.req = argv[++i]
        else if (arg === '--user' && argv[i + 1]) opts.user = argv[++i]
        else if (arg === '--grep' && argv[i + 1]) opts.grep = argv[++i]
        else if (arg === '--dir' && argv[i + 1]) opts.logDir = path.resolve(argv[++i])
    }
    return opts
}

function printHelp() {
    console.log(`AN0 日志查看工具 (支持多行树状卡片聚合与 .log.zst 历史归档)

用法:
  npm run log -- [选项]
  node scripts/an0_log.js [选项]

选项:
  -n, --lines <N>      显示最后 N 条完整日志记录（默认 40，0 表示全部）
  -f, --follow         持续追踪当日实时日志（Ctrl+C 退出）
  -d, --date <日期>    指定日期 YYYY-MM-DD（自动兼容 .log.zst 与旧版 ai-plugin 日志）
  --mobile             仅看移动客户端请求
  --qq                 仅看 QQ / 官方 Bot 请求
  --ip <IP>            按客户端真实 IP 过滤
  --req <追踪码>       按请求短码（如 57bca8a8）或完整 requestId 过滤
  --user <用户>        按用户名或用户 ID 过滤
  --warn               仅看 WARN / ERROR / FATAL
  --error              仅看 ERROR / FATAL
  --grep <关键词>      按关键词检索完整多行记录
  --no-color           禁用终端着色
  -h, --help           显示帮助信息`)
}

function runCli() {
    const opts = parseCliArgs(process.argv.slice(2))
    if (opts.help) {
        printHelp()
        return
    }

    const files = resolveLogFilesForDate(opts.logDir, opts.date)
    const activeTarget = path.join(opts.logDir, `${LOG_FILE_PREFIX}${opts.date}.log`)

    if (files.length === 0 && !opts.follow) {
        console.error(`未找到 ${opts.date} 的日志文件（目录: ${opts.logDir}）`)
        process.exitCode = 1
        return
    }

    const combined = files.map(readSingleLogFile).join('\n')
    const matched = filterLogEntries(parseLogEntries(combined), opts)
    const slice = opts.lines > 0 ? matched.slice(-opts.lines) : matched
    for (const entry of slice) {
        console.log(colorizeLogEntry(entry.raw, opts.color))
    }

    if (!opts.follow) return

    let offset = fs.existsSync(activeTarget) ? fs.statSync(activeTarget).size : 0
    let carry = ''
    const flushChunk = (finalFlush = false) => {
        if (!fs.existsSync(activeTarget)) return
        const stat = fs.statSync(activeTarget)
        if (stat.size < offset) offset = 0
        if (stat.size > offset) {
            const fd = fs.openSync(activeTarget, 'r')
            try {
                const buf = Buffer.alloc(stat.size - offset)
                fs.readSync(fd, buf, 0, buf.length, offset)
                offset = stat.size
                carry += buf.toString('utf8')
            } finally {
                fs.closeSync(fd)
            }
        }
        if (!carry) return
        const entries = parseLogEntries(carry)
        if (entries.length === 0) return
        const toEmit = finalFlush ? entries : entries.slice(0, -1)
        carry = finalFlush ? '' : entries.at(-1).raw + '\n'
        for (const entry of filterLogEntries(toEmit, opts)) {
            console.log(colorizeLogEntry(entry.raw, opts.color))
        }
    }

    const timer = setInterval(() => flushChunk(true), 450)
    process.on('SIGINT', () => {
        clearInterval(timer)
        process.exit(0)
    })
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
    runCli()
}
