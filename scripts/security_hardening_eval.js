import assert from 'node:assert/strict'
import http from 'node:http'
import fs from 'node:fs'
import fsp from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { execFileSync } from 'node:child_process'
import WebSocket from 'ws'

globalThis.logger = globalThis.logger || { debug() {}, info() {}, warn() {}, error() {} }

const { Config } = await import('../utils/config.js')
const { isPrivateIp, assertPublicUrl, resolvePublicUrl, fetchWithProxy } = await import('../utils/common.js')
const { canUseReaderFallback } = await import('../tools/web_fetch.js')
const { checkPathAllowed, checkPathAllowedForWrite, isSensitiveWorkspacePath, resolvePathInput } = await import('../utils/file_access.js')
const { workspaceListTool, workspaceReadTool, workspacePatchTool, workspaceSurveyTool } = await import('../tools/workspace.js')
const { configManageTool } = await import('../tools/config_manage.js')
const { AIDatabase, escapeLikePattern } = await import('../utils/database.js')
const { ConversationManager } = await import('../model/conversation.js')
const { VectorDBClient } = await import('../utils/vector_db.js')
const { MobileAccountStore } = await import('../utils/mobile_account_store.js')
const { MobileWsServer } = await import('../utils/mobile_ws.js')
const { toolRegistry } = await import('../tools/index.js')

const rootDir = await fsp.mkdtemp(path.join(os.tmpdir(), 'ai-security-hardening-'))
let passed = 0

async function runCase(name, fn) {
    await fn()
    passed++
    console.log(`PASS ${name}`)
}

try {
    // 1. UpdateHandler permission & non-shell execFileSync checks (source + behavior)
    await runCase('插件更新命令配置了 master 权限并移除 execSync', async () => {
        const updateSource = await fsp.readFile(path.resolve('apps/update.js'), 'utf8')
        assert.ok(updateSource.includes("execFileSync"), 'apps/update.js 应使用 execFileSync')
        assert.ok(!updateSource.includes('execSync('), 'apps/update.js 不应调用 execSync')
        assert.match(updateSource, /#ai插件更新.*permission:\s*'master'/)
        assert.match(updateSource, /#ai插件强制更新.*permission:\s*'master'/)
        assert.match(updateSource, /async gitPull\(e\)\s*\{\s*if \(e\?\.isMaster !== true\) return true/)
        assert.match(updateSource, /async gitForceUpdate\(e\)\s*\{\s*if \(e\?\.isMaster !== true\) return true/)
    })

    // 2. Workspace directory boundary, symlink escape & sensitive file blacklist
    await runCase('工作区路径边界与敏感凭据拦截（含软链接逃逸防护）', async () => {
        const workspaceDir = path.join(rootDir, 'workspace')
        const outsideDir = path.join(rootDir, 'outside')
        await fsp.mkdir(path.join(workspaceDir, 'config'), { recursive: true })
        await fsp.mkdir(path.join(workspaceDir, 'config_template'), { recursive: true })
        await fsp.mkdir(path.join(workspaceDir, 'data', 'mobile_client_db'), { recursive: true })
        await fsp.mkdir(path.join(workspaceDir, 'data', 'mobile_client', 'pictures'), { recursive: true })
        await fsp.mkdir(path.join(workspaceDir, 'data', 'mobile_client', 'ai_pictures'), { recursive: true })
        await fsp.mkdir(outsideDir, { recursive: true })

        const safeReadme = path.join(workspaceDir, 'README.md')
        const safeTemplate = path.join(workspaceDir, 'config_template', 'models_config.yaml')
        const safeEnvExample = path.join(workspaceDir, '.env.example')
        const secretModels = path.join(workspaceDir, 'config', 'models_config.yaml')
        const secretMobileWs = path.join(workspaceDir, 'config', 'mobile_ws.yaml')
        const secretAccountDb = path.join(workspaceDir, 'data', 'mobile_client_db', 'account.db')
        const secretPicture = path.join(workspaceDir, 'data', 'mobile_client', 'pictures', 'user-photo.png')
        const secretAiPicture = path.join(workspaceDir, 'data', 'mobile_client', 'ai_pictures', 'ai-output.png')
        const secretEnv = path.join(workspaceDir, '.env')
        const secretKey = path.join(workspaceDir, 'private.key')
        const outsideFile = path.join(outsideDir, 'host_secret.txt')

        await Promise.all([
            fsp.writeFile(safeReadme, 'hello workspace\n', 'utf8'),
            fsp.writeFile(safeTemplate, 'api_key: example-only\n', 'utf8'),
            fsp.writeFile(safeEnvExample, 'EXAMPLE=1\n', 'utf8'),
            fsp.writeFile(secretModels, 'api_key: super-secret\n', 'utf8'),
            fsp.writeFile(secretMobileWs, 'access_key: mobile-secret\n', 'utf8'),
            fsp.writeFile(secretAccountDb, 'sqlite-bytes', 'utf8'),
            fsp.writeFile(secretPicture, 'png-bytes', 'utf8'),
            fsp.writeFile(secretAiPicture, 'ai-png-bytes', 'utf8'),
            fsp.writeFile(secretEnv, 'SECRET_TOKEN=123\n', 'utf8'),
            fsp.writeFile(secretKey, 'PRIVATE KEY\n', 'utf8'),
            fsp.writeFile(outsideFile, 'outside secret\n', 'utf8')
        ])

        const outsideSymlink = path.join(workspaceDir, 'escape-link.txt')
        const secretSymlink = path.join(workspaceDir, 'models-link.yaml')
        const danglingOutsideLink = path.join(workspaceDir, 'dangling-outside.txt')
        const danglingOutsideDirLink = path.join(workspaceDir, 'dangling-outside-dir')
        await fsp.symlink(outsideFile, outsideSymlink)
        await fsp.symlink(secretModels, secretSymlink)
        await fsp.symlink(path.join(outsideDir, 'new-target.txt'), danglingOutsideLink)
        await fsp.symlink(path.join(outsideDir, 'nonexistent-sub'), danglingOutsideDirLink)

        const ctx = { platform: 'mobile_client', allowedWorkspaceRoots: [workspaceDir] }

        // Safe files allowed
        const okRead = await workspaceReadTool.execute({ path: safeReadme }, ctx)
        assert.equal(okRead.ok, true)
        assert.match(okRead.content, /hello workspace/)

        const okTemplate = await workspaceReadTool.execute({ path: safeTemplate }, ctx)
        assert.equal(okTemplate.ok, true)

        const okEnvExample = await workspaceReadTool.execute({ path: safeEnvExample }, ctx)
        assert.equal(okEnvExample.ok, true)

        // Outside root & sensitive files blocked
        for (const blockedTarget of [
            outsideFile,
            outsideSymlink,
            secretModels,
            secretMobileWs,
            secretAccountDb,
            secretPicture,
            secretAiPicture,
            secretEnv,
            secretKey,
            secretSymlink
        ]) {
            const res = await workspaceReadTool.execute({ path: blockedTarget }, ctx)
            assert.equal(res.ok, false, `预期拒绝读取: ${blockedTarget}`)
        }

        // Write checks block symlink escapes (both existing and dangling) and sensitive files
        assert.equal(checkPathAllowedForWrite(outsideSymlink, { enforceWorkspaceRoots: true, blockSensitive: true, allowedRoots: [workspaceDir] }).allowed, false)
        assert.equal(checkPathAllowedForWrite(danglingOutsideLink, { enforceWorkspaceRoots: true, blockSensitive: true, allowedRoots: [workspaceDir] }).allowed, false)
        assert.equal(checkPathAllowedForWrite(path.join(danglingOutsideDirLink, 'deep', 'evil.txt'), { enforceWorkspaceRoots: true, blockSensitive: true, allowedRoots: [workspaceDir] }).allowed, false)
        assert.equal(checkPathAllowedForWrite(secretModels, { enforceWorkspaceRoots: true, blockSensitive: true, allowedRoots: [workspaceDir] }).allowed, false)
        assert.equal(checkPathAllowedForWrite(path.join(workspaceDir, 'sub', 'new.txt'), { enforceWorkspaceRoots: true, blockSensitive: true, allowedRoots: [workspaceDir] }).allowed, true)

        const patchBlocked = await workspacePatchTool.execute({ path: secretModels, old_text: 'super', new_text: 'hacked' }, ctx)
        assert.equal(patchBlocked.ok, false)

        // workspace_list filters out sensitive files and escaping symlinks
        const listed = await workspaceListTool.execute({ path: workspaceDir, depth: 3, include_hidden: true }, ctx)
        assert.equal(listed.ok, true)
        const listedPaths = listed.entries.map(item => item.relativePath)
        assert.ok(listedPaths.includes('README.md'))
        assert.ok(listedPaths.includes(path.join('config_template', 'models_config.yaml')))
        assert.ok(!listedPaths.some(p => p.includes('models_config.yaml') && p.startsWith('config' + path.sep)))
        assert.ok(!listedPaths.some(p => p.includes('mobile_ws.yaml')))
        assert.ok(!listedPaths.some(p => p.includes('mobile_client_db')))
        assert.ok(!listedPaths.includes('.env'))
        assert.ok(!listedPaths.includes('private.key'))
        assert.ok(!listedPaths.includes('escape-link.txt'))
        assert.ok(!listedPaths.includes('models-link.yaml'))

        // workspace_survey skips sensitive files
        await fsp.writeFile(path.join(workspaceDir, 'safe.js'), 'export const x = 1\n', 'utf8')
        const surveyed = await workspaceSurveyTool.execute({ path: workspaceDir, extensions: ['js', 'yaml', 'key'] }, ctx)
        assert.equal(surveyed.ok, true)
        const surveyedPaths = surveyed.files.map(item => item.relativePath)
        assert.ok(surveyedPaths.includes('safe.js'))
        assert.ok(!surveyedPaths.some(p => p.includes('private.key') || p.includes('mobile_ws.yaml')))

        // Mobile alias cannot resolve models_config shortcut
        const resolvedMobileAlias = resolvePathInput('模型配置', { platform: 'mobile_client' })
        assert.ok(!resolvedMobileAlias.endsWith('models_config.yaml'))

        assert.equal(isSensitiveWorkspacePath('/etc/shadow'), true)
        assert.equal(isSensitiveWorkspacePath('/home/test/.ssh/id_rsa'), true)
        assert.equal(checkPathAllowed(safeReadme, { enforceWorkspaceRoots: true, blockSensitive: true, allowedRoots: [workspaceDir] }).allowed, true)
    })

    // 3. SSRF IPv6-mapped / NAT64 / 6to4 / DNS pinning / cross-origin redirect / Reader fallback
    await runCase('SSRF 防护覆盖 IPv6 映射地址、DNS 绑定、跨源重定向脱敏与 Reader 降级', async () => {
        for (const privateAddr of [
            '127.0.0.1',
            '100.64.0.1',
            '169.254.169.254',
            '::1',
            '::ffff:127.0.0.1',
            '::ffff:7f00:1',
            '::ffff:c0a8:101',
            '0:0:0:0:0:ffff:127.0.0.1',
            'fe80::1%eth0',
            'fd12:3456::1',
            '64:ff9b::127.0.0.1',
            '64:ff9b:1::1',
            '2002:7f00:0001::1'
        ]) {
            assert.equal(isPrivateIp(privateAddr), true, `应识别为内网/受限 IP: ${privateAddr}`)
        }
        assert.equal(isPrivateIp('93.184.216.34'), false)
        assert.equal(isPrivateIp('2606:2800:220:1:248:1893:25c8:1946'), false)

        for (const blockedUrl of [
            'http://[::ffff:127.0.0.1]/admin',
            'http://[::ffff:7f00:1]/admin',
            'http://[::ffff:192.168.1.1]/',
            'http://[0:0:0:0:0:ffff:127.0.0.1]/',
            'http://100.64.0.10/',
            'http://[64:ff9b::10.0.0.1]/'
        ]) {
            await assert.rejects(() => assertPublicUrl(blockedUrl), /本机或内网地址/)
        }

        // Domain resolving to IPv4-mapped private IP is blocked
        await assert.rejects(
            () => resolvePublicUrl('https://rebind.example/test', {
                dnsLookup: async () => [{ address: '::ffff:7f00:1', family: 6 }]
            }),
            /本机或内网地址/
        )

        // Valid public resolution pins addresses
        const resolved = await resolvePublicUrl('https://public.example/test', {
            dnsLookup: async () => [{ address: '93.184.216.34', family: 4 }]
        })
        assert.equal(resolved.addresses.length, 1)
        assert.equal(resolved.addresses[0].address, '93.184.216.34')

        // Cross-origin redirect strips Authorization, Cookie, Proxy-Authorization, Referer
        let receivedHeaders = null
        let receivedMethod = null
        const targetServer = http.createServer((req, res) => {
            receivedHeaders = req.headers
            receivedMethod = req.method
            res.writeHead(200, { 'Content-Type': 'text/plain' })
            res.end('ok-target')
        })
        await new Promise(resolve => targetServer.listen(0, '127.0.0.1', resolve))
        const targetPort = targetServer.address().port

        const redirectServer = http.createServer((req, res) => {
            res.writeHead(302, { Location: `http://127.0.0.1:${targetPort}/final` })
            res.end()
        })
        await new Promise(resolve => redirectServer.listen(0, '127.0.0.1', resolve))
        const redirectPort = redirectServer.address().port

        try {
            const resp = await fetchWithProxy(`http://127.0.0.1:${redirectPort}/start`, {
                method: 'POST',
                body: 'secret-body',
                allowPrivateNetwork: true,
                disableProxy: true,
                headers: {
                    Authorization: 'Bearer top-secret',
                    'Proxy-Authorization': 'Basic c2VjcmV0',
                    Cookie: 'sid=secret-cookie',
                    Referer: 'https://internal.local/secret',
                    'X-Safe-Header': 'keep-me'
                }
            })
            assert.equal(await resp.text(), 'ok-target')
            assert.equal(receivedMethod, 'GET')
            assert.equal(receivedHeaders.authorization, undefined)
            assert.equal(receivedHeaders['proxy-authorization'], undefined)
            assert.equal(receivedHeaders.cookie, undefined)
            assert.equal(receivedHeaders.referer, undefined)
            assert.equal(receivedHeaders['x-safe-header'], 'keep-me')

            // Approval of the redirecting origin must not grant a different private origin.
            receivedHeaders = null
            await assert.rejects(
                () => fetchWithProxy(`http://127.0.0.1:${redirectPort}/start`, {
                    allowConfiguredPrivateNetwork: false,
                    approvedPrivateOrigins: [`http://127.0.0.1:${redirectPort}`],
                    disableProxy: true
                }),
                /本机或内网地址/
            )
            assert.equal(receivedHeaders, null, '未批准的重定向 origin 不应收到请求')
        } finally {
            await new Promise(resolve => redirectServer.close(resolve))
            await new Promise(resolve => targetServer.close(resolve))
        }

        // Reader fallback blocks private/CGNAT/IPv6-mapped/configured-private/userinfo/DNS-private URLs
        const previousOrigins = Config.WEB_FETCH_ALLOWED_PRIVATE_ORIGINS
        Config.WEB_FETCH_ALLOWED_PRIVATE_ORIGINS = ['http://192.168.2.194:3001']
        try {
            assert.equal(await canUseReaderFallback('http://100.64.0.1/internal'), false)
            assert.equal(await canUseReaderFallback('http://[::ffff:127.0.0.1]/internal'), false)
            assert.equal(await canUseReaderFallback('http://192.168.2.194:3001/AozoraYui/AI-Plugin'), false)
            assert.equal(await canUseReaderFallback('https://user:pass@example.com/doc'), false)
            assert.equal(await canUseReaderFallback('https://private.example/doc', {
                dnsLookup: async () => [{ address: '10.0.0.2', family: 4 }]
            }), false)
            assert.equal(await canUseReaderFallback('https://public.example/doc', {
                dnsLookup: async () => [{ address: '93.184.216.34', family: 4 }]
            }), true)
        } finally {
            Config.WEB_FETCH_ALLOWED_PRIVATE_ORIGINS = previousOrigins
        }
    })

    // 4. SQLite LIKE wildcard escaping & atomic saveConversation rollback
    await runCase('SQLite LIKE 通配符转义与 saveConversation 原子事务回滚', async () => {
        assert.equal(escapeLikePattern('100%_\\test'), '100\\%\\_\\\\test')
        const prevVec = Config.enable_vector_memory
        Config.enable_vector_memory = false
        const db = new AIDatabase({ dbPath: path.join(rootDir, 'test.db') })
        try {
            await db.waitForReady()
            await db.saveGroupMessageLog({
                groupId: '10001',
                messageId: 'm1',
                userId: 'u1',
                nickname: 'alpha',
                normalizedText: 'progress is 100% done'
            })
            await db.saveGroupMessageLog({
                groupId: '10001',
                messageId: 'm2',
                userId: 'u2',
                nickname: 'beta',
                normalizedText: 'progress is 1000 done'
            })
            const percentHits = await db.getGroupMessageLogs({ groupId: '10001', query: '100%' })
            assert.equal(percentHits.length, 1)
            assert.equal(percentHits[0].messageId, 'm1')

            // Seed conversation rows for 2026-12-05
            const initialTurns = [
                { role: 'user', parts: [{ text: 'keep-me-1' }], meta: {}, date_str: '2026-12-05' },
                { role: 'model', parts: [{ text: 'keep-me-2' }], meta: {}, date_str: '2026-12-05' }
            ]
            await db.saveConversation('u-tx', initialTurns)
            assert.equal((await db.getConversationHistoryByDate('u-tx', '2026-12-05')).length, 2)

            // Trigger mid-transaction NOT NULL failure (role: null) — old rows must be preserved by ROLLBACK
            await assert.rejects(() => db.saveConversation('u-tx', [
                { role: 'user', parts: [{ text: 'new-1' }], meta: {}, date_str: '2026-12-05' },
                { role: null, parts: [{ text: 'broken' }], meta: {}, date_str: '2026-12-05' }
            ]))
            const afterRollback = await db.getConversationHistoryByDate('u-tx', '2026-12-05')
            assert.equal(afterRollback.length, 2)
            assert.equal(afterRollback[0].parts[0].text, 'keep-me-1')

            // Concurrent saveConversation + appendConversationTurns must not collide on shared connection
            await Promise.all([
                db.saveConversation('u-tx', [
                    { role: 'user', parts: [{ text: 'tx-1' }], meta: {}, date_str: '2026-12-06' }
                ]),
                db.appendConversationTurns('u-tx2', [
                    { role: 'user', parts: [{ text: 'append-1' }], meta: {}, date_str: '2026-12-06' },
                    { role: 'model', parts: [{ text: 'append-2' }], meta: {}, date_str: '2026-12-06' }
                ]),
                db.saveConversation('u-tx3', [
                    { role: 'user', parts: [{ text: 'tx-3' }], meta: {}, date_str: '2026-12-06' }
                ])
            ])
            assert.equal((await db.getConversationHistoryByDate('u-tx', '2026-12-06')).length, 1)
            assert.equal((await db.getConversationHistoryByDate('u-tx2', '2026-12-06')).length, 2)
            assert.equal((await db.getConversationHistoryByDate('u-tx3', '2026-12-06')).length, 1)
        } finally {
            await new Promise((resolve, reject) => db.db.close(err => err ? reject(err) : resolve()))
            Config.enable_vector_memory = prevVec
        }
    })

    // 5. Prototype pollution prevention in config_manage
    await runCase('config_manage 拦截 __proto__ / constructor / prototype 键名', async () => {
        const jsonPath = path.join(rootDir, 'sample.json')
        const yamlPath = path.join(rootDir, 'sample.yaml')
        await fsp.writeFile(jsonPath, JSON.stringify({ nested: { safe: 'ok' } }, null, 2), 'utf8')
        await fsp.writeFile(yamlPath, 'nested:\n  safe: ok\n', 'utf8')

        for (const badPath of [
            '__proto__.polluted',
            'constructor.prototype.polluted',
            'nested.__proto__.polluted',
            '/__proto__/polluted',
            'nested.prototype.x'
        ]) {
            const setRes = await configManageTool.execute({
                action: 'update',
                path: jsonPath,
                key_path: badPath,
                operation: 'set',
                value: true,
                create_missing: true
            })
            assert.equal(setRes.ok, false, `JSON 应拦截危险路径: ${badPath}`)
            assert.match(setRes.error, /原型链/)

            const yamlRes = await configManageTool.execute({
                action: 'update',
                path: yamlPath,
                key_path: badPath,
                operation: 'set',
                value: true,
                create_missing: true
            })
            assert.equal(yamlRes.ok, false, `YAML 应拦截危险路径: ${badPath}`)
        }

        // toString on prototype should not be readable as an own key
        const inheritedGet = await configManageTool.execute({ action: 'get', path: jsonPath, key_path: 'nested.toString' })
        assert.equal(inheritedGet.ok, false)
        assert.equal(({}).polluted, undefined)

        // Normal update still works
        const okUpdate = await configManageTool.execute({
            action: 'update',
            path: jsonPath,
            key_path: 'nested.safe',
            operation: 'set',
            value: 'updated',
            backup: false
        })
        assert.equal(okUpdate.ok, true)
        assert.equal(okUpdate.after, 'updated')
    })

    // 6. Local Vector DB auth token & fail-closed startup checks
    await runCase('向量库客户端发送 Bearer Token，服务端拒绝无令牌或非回环绑定', async () => {
        const originalFetch = globalThis.fetch
        const originalEnabled = Config.enable_vector_memory
        const vClient = new VectorDBClient()
        try {
            Config.enable_vector_memory = true
            assert.ok(vClient.authToken.length >= 32)
            let capturedHealthAuth = ''
            let capturedSearchAuth = ''
            globalThis.fetch = async (url, init = {}) => {
                if (String(url).endsWith('/health')) {
                    capturedHealthAuth = init.headers?.Authorization || ''
                    return { ok: false, status: 401, async text() { return 'unauthorized' } }
                }
                capturedSearchAuth = init.headers?.Authorization || ''
                return { ok: true, async json() { return { results: [] } } }
            }
            const health = await vClient.probeHealth()
            assert.equal(capturedHealthAuth, `Bearer ${vClient.authToken}`)
            assert.equal(health.unauthorized, true)
            assert.equal(health.compatible, false)

            vClient.waitForReady = async () => true
            await vClient.search('hello')
            assert.equal(capturedSearchAuth, `Bearer ${vClient.authToken}`)
        } finally {
            globalThis.fetch = originalFetch
            Config.enable_vector_memory = originalEnabled
            vClient.shutdown()
        }

        // Verify vector_server.py enforces auth logic (syntax + fail-closed without token + non-loopback check)
        const pyCheck = execFileSync('python3', ['-c', `
import ast, pathlib
src = pathlib.Path('scripts/vector_server.py').read_text(encoding='utf-8')
tree = ast.parse(src)
assert 'hmac.compare_digest' in src, 'missing constant-time token comparison'
assert '_require_auth' in src, 'missing _require_auth'
assert 'AI_PLUGIN_VECTOR_AUTH_TOKEN' in src, 'missing token env var'
assert 'LOOPBACK_HOSTS' in src, 'missing loopback host check'
print('py-ok')
`], { encoding: 'utf8' })
        assert.match(pyCheck, /py-ok/)
    })

    // 7. Memory export isolation, permissions & filename sanitization
    await runCase('记忆导出清洗文件名、使用受限权限目录且不污染 config/', async () => {
        const prevVec = Config.enable_vector_memory
        Config.enable_vector_memory = false
        const db = new AIDatabase({ dbPath: path.join(rootDir, 'export.db') })
        try {
            await db.waitForReady()
            const cm = new ConversationManager({ db, skipMigration: true })
            await cm.waitForMigration()
            const weirdId = '../../evil/user'
            await db.appendConversationTurns(weirdId, [
                { role: 'user', parts: [{ text: 'private note' }], meta: {}, date_str: '2026-12-05' }
            ])
            const exportDir = path.join(rootDir, 'exports')
            const badDate = await cm.exportMemory({}, weirdId, 'single', '../2026')
            assert.equal(badDate.success, false)

            const res = await cm.exportMemory({}, weirdId, 'single', '2026-12-05', { exportDir })
            assert.equal(res.success, true)
            assert.equal(path.dirname(res.filePath), path.resolve(exportDir))
            assert.ok(!res.fileName.includes('..'))
            assert.ok(!res.fileName.includes('/'))
            const dirMode = fs.statSync(exportDir).mode & 0o777
            const fileMode = fs.statSync(res.filePath).mode & 0o777
            assert.equal(dirMode, 0o700)
            assert.equal(fileMode, 0o600)
        } finally {
            await new Promise((resolve, reject) => db.db.close(err => err ? reject(err) : resolve()))
            Config.enable_vector_memory = prevVec
        }

        // Verify chat.js memory export guards
        const chatSource = await fsp.readFile(path.resolve('apps/chat.js'), 'utf8')
        assert.match(chatSource, /async _guardMemoryExport/)
        assert.match(chatSource, /async exportMyMemory\(e\)\s*\{\s*if \(!await this\._guardMemoryExport\(e\)\) return true/)
        assert.match(chatSource, /async exportAllMemory\(e\)\s*\{\s*if \(!await this\._guardMemoryExport\(e, \{ requireMaster: true \}\)\) return true/)
        assert.ok(!chatSource.includes('文件已经成功保存在服务器上了哦：\\n${filePath}'), '不应在聊天回复中暴露服务器绝对路径')
    })

    // 8. Mobile WebSocket strict field type checking & per-account image upload quota isolation
    await runCase('移动端 WebSocket 严格字段类型校验、分片重组与单账号图片上传配额隔离', async () => {
        const wsDir = path.join(rootDir, 'ws')
        await fsp.mkdir(wsDir, { recursive: true })
        const store = new MobileAccountStore({ dbPath: path.join(wsDir, 'accounts.db') })
        const db = new AIDatabase({ dbPath: path.join(wsDir, 'memory.db') })
        const prevVec = Config.enable_vector_memory
        Config.enable_vector_memory = false
        await Promise.all([store.waitForReady(), db.waitForReady()])
        const cm = new ConversationManager({ db, skipMigration: true })
        await cm.waitForMigration()
        const output = []

        const fakeClient = {
            activeModelPools: { flash: { chat: ['flash-1'], image: [] } },
            enableWebSearch: false,
            enableWebFetch: false,
            enableVectorMemory: false,
            async makeRequest() {
                return { success: true, data: 'ok', finalModelId: 'flash-1' }
            }
        }

        const server = new MobileWsServer({
            client: fakeClient,
            toolRegistry,
            accountStore: store,
            conversationManager: cm,
            configFile: path.join(wsDir, 'mobile_ws.yaml'),
            picturesDir: path.join(wsDir, 'pictures'),
            stdout: { write: text => output.push(text) },
            config: {
                enabled: true,
                port: 0,
                model_group: 'flash',
                allowed_model_groups: ['flash'],
                max_message_bytes: 65536,
                max_connections: 8,
                max_connections_per_ip: 8,
                max_auth_per_minute: 60,
                max_handshakes_per_minute: 60
            }
        })
        await server.start()
        const accessToken = output.join('\n').split('\n').find(line => /^[A-Za-z0-9_-]{43}$/.test(line))
        assert.ok(accessToken, 'expected server to generate access key')
        const port = server.httpServer.address().port

        const connectClient = async () => {
            const ws = new WebSocket(`ws://127.0.0.1:${port}${server.config.path}`, {
                headers: { Authorization: `Bearer ${accessToken}` }
            })
            const queue = []
            const waiters = []
            ws.on('message', raw => {
                const msg = JSON.parse(raw.toString('utf8'))
                const idx = waiters.findIndex(w => w.predicate(msg))
                if (idx >= 0) {
                    const [w] = waiters.splice(idx, 1)
                    w.resolve(msg)
                } else {
                    queue.push(msg)
                }
            })
            const wait = (predicate) => new Promise((resolve, reject) => {
                const idx = queue.findIndex(predicate)
                if (idx >= 0) { resolve(queue.splice(idx, 1)[0]); return }
                const timer = setTimeout(() => reject(new Error(`ws wait timeout; queue=${JSON.stringify(queue)}`)), 5000)
                waiters.push({
                    predicate,
                    resolve: msg => { clearTimeout(timer); resolve(msg) }
                })
            })
            await new Promise((resolve, reject) => { ws.once('open', resolve); ws.once('error', reject) })
            await wait(m => m.type === 'server.hello')
            return {
                ws,
                async request(obj, expectedType) {
                    ws.send(JSON.stringify(obj))
                    return await wait(m => m.request_id === obj.request_id && (!expectedType || m.type === expectedType))
                },
                close() { ws.terminate() }
            }
        }

        const c1 = await connectClient()
        const c2 = await connectClient()
        try {
            const r1 = await c1.request({ type: 'account.register', request_id: 'reg-1', username: 'alice_sec', password: 'StrongPassword123!' }, 'account.authenticated')
            assert.equal(r1.type, 'account.authenticated')
            const r2 = await c2.request({ type: 'account.register', request_id: 'reg-2', username: 'bob_sec', password: 'StrongPassword123!' }, 'account.authenticated')
            assert.equal(r2.type, 'account.authenticated')

            // Strict field type checking rejects string for boolean/array/integer fields
            assert.equal((await c1.request({ type: 'chat.send', request_id: 'bad-bool', text: 'hi', allow_draw: 'true' }, 'chat.error')).code, 'invalid_field_type')
            assert.equal((await c1.request({ type: 'chat.send', request_id: 'bad-arr', text: 'hi', images: 'not-an-array' }, 'chat.error')).code, 'invalid_field_type')
            assert.equal((await c1.request({ type: 'chat.image_upload.chunk', request_id: 'bad-int', upload_id: 'u', image_index: '0', offset: 0, data: 'AAAA' }, 'chat.error')).code, 'invalid_field_type')

            // Too many images (>20) rejected
            const tooMany = Array.from({ length: 21 }, () => ({ mime_type: 'image/png', size_bytes: 16 }))
            assert.equal((await c1.request({ type: 'chat.image_upload.start', request_id: 'many-img', images: tooMany }, 'chat.error')).code, 'invalid_image_input')

            // Account A reserves full per-account quota (65536 bytes) -> Account B must STILL succeed!
            const readyA = await c1.request({
                type: 'chat.image_upload.start',
                request_id: 'quota-a',
                images: [{ mime_type: 'image/png', size_bytes: 65536 }]
            }, 'chat.image_upload.ready')
            assert.equal(readyA.type, 'chat.image_upload.ready')

            // Account B uploads a real 1x1 PNG across two chunks and completes cleanly
            const pngBytes = Buffer.from('89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082', 'hex')
            const readyB = await c2.request({
                type: 'chat.image_upload.start',
                request_id: 'quota-b',
                images: [{ mime_type: 'image/png', size_bytes: pngBytes.length }]
            }, 'chat.image_upload.ready')
            assert.equal(readyB.type, 'chat.image_upload.ready')
            const part1 = pngBytes.subarray(0, 24)
            const part2 = pngBytes.subarray(24)
            const ack1 = await c2.request({
                type: 'chat.image_upload.chunk',
                request_id: 'quota-b',
                upload_id: readyB.upload_id,
                image_index: 0,
                offset: 0,
                data: part1.toString('base64')
            }, 'chat.image_upload.chunk_accepted')
            assert.equal(ack1.next_offset, 24)
            const doneB = await c2.request({
                type: 'chat.image_upload.chunk',
                request_id: 'quota-b',
                upload_id: readyB.upload_id,
                image_index: 0,
                offset: 24,
                data: part2.toString('base64')
            }, 'chat.image_upload.completed')
            assert.equal(doneB.total_bytes, pngBytes.length)

            // Account A second socket cannot exceed its own per-account quota
            const c1Second = await connectClient()
            try {
                await c1Second.request({ type: 'account.login', request_id: 'login-a2', username: 'alice_sec', password: 'StrongPassword123!' }, 'account.authenticated')
                const capErr = await c1Second.request({
                    type: 'chat.image_upload.start',
                    request_id: 'quota-a2',
                    images: [{ mime_type: 'image/png', size_bytes: 1024 }]
                }, 'chat.error')
                assert.equal(capErr.code, 'image_upload_capacity')
            } finally {
                c1Second.close()
            }
        } finally {
            c1.close()
            c2.close()
            await server.close()
            await store.close()
            await new Promise((resolve, reject) => db.db.close(err => err ? reject(err) : resolve()))
            Config.enable_vector_memory = prevVec
        }
    })

    console.log(`Security hardening eval: ${passed} passed, 0 failed`)
} finally {
    await fsp.rm(rootDir, { recursive: true, force: true })
}
