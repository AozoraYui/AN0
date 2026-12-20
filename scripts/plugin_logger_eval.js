import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const {
    createPluginLogger,
    formatLogPreview,
    formatLogUrl,
    formatLogValueSummary,
    formatShortId,
    formatShortRequestId,
    parseLogDate,
    runWithPluginLogContext,
    sanitizeLogText
} = await import('../utils/plugin_logger.js')
const {
    filterLogEntries,
    parseLogEntries
} = await import('./an0_log.js')

assert.equal(formatLogUrl('https://user:password@example.test/news?q=hidden#fragment'), 'https://example.test/news')
assert.equal(formatLogUrl('invalid?token=hidden'), '[无效 URL]')

const secretText = 'Authorization: Bearer bearer-secret api_key=api-secret token=token-secret'
const sanitizedSecretText = sanitizeLogText(secretText)
assert.ok(!sanitizedSecretText.includes('bearer-secret'))
assert.ok(!sanitizedSecretText.includes('api-secret'))
assert.ok(!sanitizedSecretText.includes('token-secret'))
assert.match(sanitizedSecretText, /Authorization: \[REDACTED\]/)
const plainJsonSecrets = sanitizeLogText('{"api_key":"json-secret","Cookie":"sid=cookie-secret; auth=also-secret","user_id":"956753394"}')
assert.ok(!plainJsonSecrets.includes('json-secret'))
assert.ok(!plainJsonSecrets.includes('cookie-secret'))
assert.ok(!plainJsonSecrets.includes('also-secret'))
assert.ok(plainJsonSecrets.includes('956753394'))
assert.equal(sanitizeLogText('创建增量总结成功: 2026-12-20 | Token: 入1581 出1068'), '创建增量总结成功: 2026-12-20 | Token: 入1581 出1068')
assert.equal(sanitizeLogText('回复完成 | 消耗Token: 2345'), '回复完成 | 消耗Token: 2345')
assert.equal(sanitizeLogText('{"token":123456,"token_str":"123456"}'), '{"token":[REDACTED],"token_str":"123456"}')
assert.equal(sanitizeLogText('Token: sk-abcdefghijklmnop1234'), 'Token: [REDACTED]')

const imagePayload = `data:image/png;base64,${'A'.repeat(4096)}`
const sanitizedImage = sanitizeLogText(imagePayload)
assert.ok(!sanitizedImage.includes('A'.repeat(1024)))
assert.match(sanitizedImage, /\[image\/png base64 omitted: \d+ bytes\]/)

const base64Uri = `base64://${'A'.repeat(4096)}`
assert.match(sanitizeLogText(base64Uri), /\[base64 payload omitted: \d+ bytes\]/)
assert.match(sanitizeLogText('https://example.test/image?rkey=private-signature&file=1'), /rkey=\[REDACTED\]/)
assert.ok(!sanitizeLogText('https://example.test/image?rkey=private-signature&file=1').includes('private-signature'))
assert.equal(formatLogPreview('  #c 帮我查一下 现在的 API_KEY=preview-secret  '), '#c 帮我查一下 现在的 API_KEY=[REDACTED]')
assert.equal(formatLogPreview('   '), '[无文本输入]')
const fullLongText = '很长的请求'.repeat(500)
const fullPreview = formatLogPreview(fullLongText)
assert.equal(fullPreview, fullLongText, 'default formatLogPreview should output full text without truncation')
assert.ok(!fullPreview.includes('原文共'))
const longPreview = formatLogPreview('很长的请求'.repeat(300), 20)
assert.ok(Array.from(longPreview).length < 60)
assert.match(longPreview, /原文共 1500 字/)
assert.ok(!formatLogPreview(`data:image/png;base64,${'A'.repeat(4096)}`).includes('A'.repeat(1024)))
assert.equal(formatLogValueSummary('secret response text'), 'text:20 code units')
assert.equal(formatLogValueSummary({ apiKey: 'secret', result: 'private' }), 'object:2 fields')
assert.equal(formatLogValueSummary(['private result']), 'array:1 items')
assert.equal(formatLogValueSummary(Buffer.from('image')), 'binary:5 bytes')

assert.equal(formatShortId('b53e260d-0e1a-4b3d-8d58-86b469dae3f4'), 'b53e260d')
assert.equal(formatShortId('956753394'), '956753394')
assert.equal(formatShortId('992E05D7DF37B4EE6B0111C01189F3DD'), '992E05D7')
assert.equal(formatShortRequestId('mobile-57bca8a8-3adf-46a1-919f-cda704485909'), '#57bca8a8')
assert.equal(formatShortRequestId('mobile-unbound'), '#unbound')
assert.equal(formatShortRequestId('group:100:10'), '#group:100:10')
assert.equal(parseLogDate('an0.2026-12-12.log'), '2026-12-12')
assert.equal(parseLogDate('an0.2026-12-12.log.zst'), '2026-12-12')
assert.equal(parseLogDate('ai-plugin.2026-12-11.log'), '2026-12-11')
assert.equal(parseLogDate('ai-plugin.2026-12-11.log.zst'), '2026-12-11')

const logDir = fs.mkdtempSync(path.join(os.tmpdir(), 'an0-log-eval-'))
const legacyYesterday = path.join(logDir, 'ai-plugin.2026-10-24.log')
fs.writeFileSync(legacyYesterday, '[10:00:00.000][INFO] 旧版历史日志\n')

const consoleLines = []
const archivedFiles = []
let now = new Date('2026-10-25T12:34:56.789+08:00')
let resolveRotationArchive
const rotatedArchive = new Promise(resolve => { resolveRotationArchive = resolve })
const logger = createPluginLogger({
    logDir,
    clock: () => now,
    getConsoleLogger: () => ({
        info: (...args) => consoleLines.push(['info', ...args]),
        warn: (...args) => consoleLines.push(['warn', ...args]),
        error: (...args) => consoleLines.push(['error', ...args]),
        debug: (...args) => consoleLines.push(['debug', ...args]),
        mark: (...args) => consoleLines.push(['mark', ...args])
    }),
    compressor: async filePath => {
        archivedFiles.push(filePath)
        if (filePath.endsWith('an0.2026-10-25.log')) resolveRotationArchive(filePath)
        return true
    }
})

logger.debug('[AI-Plugin] 默认不应写入主日志文件的底层调试刷屏')
logger.info('[AI-Plugin] 群=1039793252, user=956753394, payload=', {
    qq: '956753394',
    apiKey: 'secret-object-key',
    image: imagePayload,
    raw: Buffer.from('binary image data')
})
logger.warn('Authorization: Bearer object-bearer-secret')
await Promise.all([
    runWithPluginLogContext({ source: 'qq', requestId: 'group:100:10' }, async () => {
        logger.info('QQ 请求开始')
        await new Promise(resolve => setTimeout(resolve, 4))
        logger.info('QQ 请求继续')
    }),
    runWithPluginLogContext({ source: 'qq_official_bot', requestId: 'group:200:20' }, async () => {
        logger.info('官方 Bot 请求开始')
        await new Promise(resolve => setTimeout(resolve, 1))
        logger.info('官方 Bot 请求继续')
    }),
    runWithPluginLogContext({ source: 'mobile_client', ip: '203.0.113.42', requestId: 'mobile-57bca8a8-3adf-46a1-919f-cda704485909' }, async () => {
        logger.info('[AI-Plugin] ▶ 收到消息 | sikong(b53e260d) · chat/flash\n└─ 输入: 介绍一下威化饼干')
        logger.info('[AI-Plugin] • 模型生成 [request=mobile-57bca8a8-3adf-46a1-919f-cda704485909/mobile_chat] | qianye/gemini-3.8-flash-c (8.69s)')
        logger.info('[AI-Plugin] ✔ 回复完成 | 8.70s · qianye/gemini-3.8-flash-c\n└─ 输出: 威化饼干很酥脆')
    }),
    runWithPluginLogContext({ source: 'mobile_client', ip: 'not-an-ip\nspoof', requestId: 'mobile-req-2' }, async () => {
        logger.info('移动端非法 IP 过滤')
    }),
    runWithPluginLogContext({ source: 'qq_official_bot', requestId: 'ROBOT1.0_mlkw7H2zBIVsQkz3zO0-aSxxwUXq8CYju1O4xbLxtJ4WqbDLuTErz4eb06skcA-wX9IbKq5yTBIKuugInaGOfc9CcDq-extra1234567890!' }, async () => {
        logger.info('[AN0] • 模型生成 [request=ROBOT10_mlkw7H2zBIVsQkz3zO0-aSxxwUXq8CYju1O4xbLxtJ4WqbDLuTErz4eb06skcA-wX9IbKq5yTBIKuugInaGOfc9CcDq-ext/fast_chat_background_image_safety] | qianye/gemini-3.8-flash-c (1.20s)')
    })
])
logger.info('上下文外日志 [request=standalone-id/direct_stage]')
await logger.flush()
await new Promise(resolve => setTimeout(resolve, 20))

const currentFile = path.join(logDir, 'an0.2026-10-25.log')
const content = fs.readFileSync(currentFile, 'utf8')
assert.match(content, /群=1039793252/)
assert.match(content, /user=956753394/)
assert.doesNotMatch(content, /默认不应写入主日志文件的底层调试刷屏/)
assert.doesNotMatch(content, /\[AI-Plugin\]/)
assert.ok(!content.includes('secret-object-key'))
assert.ok(!content.includes('object-bearer-secret'))
assert.ok(!content.includes('A'.repeat(1024)))
assert.ok(!content.includes('binary image data'))
assert.match(content, /binary payload omitted: \d+ bytes/)
assert.match(content, /base64 omitted: \d+ bytes/)
assert.match(content, /\[INFO \] \[qq #group:100:10\] QQ 请求开始/)
assert.match(content, /\[INFO \] \[qq #group:100:10\] QQ 请求继续/)
assert.match(content, /\[INFO \] \[qq-bot #group:200:20\] 官方 Bot 请求开始/)
assert.match(content, /\[INFO \] \[qq-bot #group:200:20\] 官方 Bot 请求继续/)
assert.match(content, /\[INFO \] \[mobile 203\.0\.113\.42 #57bca8a8\] ▶ 收到消息 \| sikong\(b53e260d\) · chat\/flash\n {24}└─ 输入: 介绍一下威化饼干/)
assert.match(content, /\[INFO \] \[mobile 203\.0\.113\.42 #57bca8a8\] • 模型生成 \[mobile_chat\] \| qianye\/gemini-3\.8-flash-c \(8\.69s\)/)
assert.doesNotMatch(content, /mobile-57bca8a8-3adf-46a1-919f-cda704485909/)
assert.match(content, /\[INFO \] \[mobile #req-2\] 移动端非法 IP 过滤/)
assert.doesNotMatch(content, /not-an-ip/)
assert.doesNotMatch(content, /\[qq #group:100:10\] 官方 Bot/)
assert.match(content, /\[INFO \] 上下文外日志 \[request=standalone-id\/direct_stage\]/)
assert.match(content, /\[INFO \] \[qq-bot #ROBOT1\.0_mlkw7H2zBIVsQkz\] • 模型生成 \[fast_chat_background_image_safety\] \| qianye\/gemini-3\.8-flash-c \(1\.20s\)/)
assert.doesNotMatch(content, /request=ROBOT10_mlkw7H2zBIVsQkz3zO0/)
assert.equal(fs.statSync(logDir).mode & 0o777, 0o700)
assert.equal(fs.statSync(currentFile).mode & 0o777, 0o600)
assert.ok(archivedFiles.includes(legacyYesterday), 'legacy ai-plugin.*.log should still be archived by maintenance')
assert.ok(consoleLines.some(line => line[0] === 'info' && String(line[1]).startsWith('[AN0] ')))
assert.ok(consoleLines.some(line => line[0] === 'debug'))
assert.ok(!JSON.stringify(consoleLines).includes('secret-object-key'))
assert.ok(!JSON.stringify(consoleLines).includes('A'.repeat(1024)))

// Multi-line parser & filter test for an0_log.js
const parsedEntries = parseLogEntries(content)
const mobileFiltered = filterLogEntries(parsedEntries, { mobile: true, ip: '203.0.113.42', req: '57bca8a8' })
assert.equal(mobileFiltered.length, 3)
assert.match(mobileFiltered[0].raw, /└─ 输入: 介绍一下威化饼干/)
assert.match(mobileFiltered[2].raw, /└─ 输出: 威化饼干很酥脆/)
const warnFiltered = filterLogEntries(parsedEntries, { warn: true })
assert.equal(warnFiltered.length, 1)
assert.equal(warnFiltered[0].level, 'WARN')

now = new Date('2026-10-26T00:00:00.000+08:00')
logger.info('跨日轮转')
await logger.flush()
assert.ok(fs.existsSync(path.join(logDir, 'an0.2026-10-26.log')))
assert.equal(await rotatedArchive, path.join(logDir, 'an0.2026-10-25.log'))
await logger.close()

// Verify fileMinLevel: 'debug' option writes DEBUG records when explicitly enabled
const debugDir = fs.mkdtempSync(path.join(os.tmpdir(), 'an0-debug-log-eval-'))
const debugLogger = createPluginLogger({
    logDir: debugDir,
    clock: () => now,
    fileMinLevel: 'debug',
    getConsoleLogger: () => ({ debug() {}, info() {}, warn() {} })
})
debugLogger.debug('[AN0] 显式开启调试文件输出')
await debugLogger.flush()
assert.match(fs.readFileSync(path.join(debugDir, 'an0.2026-10-26.log'), 'utf8'), /\[DEBUG\] 显式开启调试文件输出/)
await debugLogger.close()

fs.rmSync(logDir, { recursive: true, force: true })
fs.rmSync(debugDir, { recursive: true, force: true })
// Verify nested scheduler log context detaches from mobile request context
const detachDir = fs.mkdtempSync(path.join(os.tmpdir(), 'an0-detach-log-eval-'))
const detachLogger = createPluginLogger({
    logDir: detachDir,
    clock: () => now,
    getConsoleLogger: () => ({ info() {}, warn() {} })
})
await runWithPluginLogContext({ source: 'mobile_client', ip: '203.0.113.42', requestId: 'mobile-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee' }, async () => {
    detachLogger.info('[AN0] ✔ 回复完成')
    await runWithPluginLogContext({ source: 'scheduler', requestId: 'summary-7e517155' }, async () => {
        detachLogger.info('[AN0] • 模型生成 [incremental_summary] | flash')
    })
})
await detachLogger.flush()
const detachContent = fs.readFileSync(path.join(detachDir, 'an0.2026-10-26.log'), 'utf8')
assert.match(detachContent, /\[mobile 203\.0\.113\.42 #aaaaaaaa\] ✔ 回复完成/)
assert.match(detachContent, /\[scheduler #summary-7e517155\] • 模型生成 \[incremental_summary\]/)
assert.ok(!detachContent.includes('[mobile 203.0.113.42 #aaaaaaaa] • 模型生成 [incremental_summary]'))
await detachLogger.close()
fs.rmSync(detachDir, { recursive: true, force: true })

console.log('Plugin logger eval: passed')
