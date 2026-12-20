import fs from 'node:fs'
import path from 'node:path'
import { createRequire } from 'node:module'
import { fileURLToPath } from 'node:url'
import { pluginLogger as logger } from './plugin_logger.js'
import { assertPublicUrl, isAbortError, resolveProxyUrl, throwIfAborted } from './common.js'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const PLUGIN_ROOT = path.resolve(__dirname, '..')

const DEFAULT_IDLE_CLOSE_MS = 15_000
const DEFAULT_MAX_CONCURRENT_PAGES = 4
const DEFAULT_MAX_PAGES_PER_BROWSER = 40
const DEFAULT_MAX_BROWSER_LIFETIME_MS = 10 * 60 * 1000
const PAGE_CLOSE_TIMEOUT_MS = 2_000
const BROWSER_CLOSE_TIMEOUT_MS = 3_500
const UNAVAILABLE_COOLDOWN_MS = 60_000

const DEFAULT_BROWSER_UA = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36'
const EXECUTABLE_CANDIDATES = [
    '/usr/bin/google-chrome',
    '/usr/bin/google-chrome-stable',
    '/usr/bin/chromium',
    '/usr/bin/chromium-browser',
    '/snap/bin/chromium'
]

function withTimeout(promise, ms, fallbackValue = undefined) {
    let timer = null
    return Promise.race([
        Promise.resolve(promise),
        new Promise(resolve => {
            timer = setTimeout(() => resolve(fallbackValue), ms)
            timer.unref?.()
        })
    ]).finally(() => {
        if (timer) clearTimeout(timer)
    })
}

export function resolveChromeExecutablePath(env = process.env) {
    const explicit = [env?.PUPPETEER_EXECUTABLE_PATH, env?.CHROME_PATH]
        .map(item => String(item || '').trim())
        .filter(Boolean)
    for (const candidate of [...explicit, ...EXECUTABLE_CANDIDATES]) {
        try {
            if (fs.existsSync(candidate)) return candidate
        } catch { /* ignore fs errors */ }
    }
    return ''
}

export async function loadPuppeteerModule() {
    for (const pkg of ['puppeteer', 'puppeteer-core']) {
        try {
            const mod = await import(pkg)
            if (mod?.default?.launch || mod?.launch) return mod.default || mod
        } catch { /* try next */ }
    }

    const packageJsonCandidates = [
        path.join(PLUGIN_ROOT, 'package.json'),
        path.resolve(PLUGIN_ROOT, '../../package.json'),
        path.join(process.cwd(), 'package.json')
    ]
    const seen = new Set()
    for (const pkgPath of packageJsonCandidates) {
        if (seen.has(pkgPath)) continue
        seen.add(pkgPath)
        if (!fs.existsSync(pkgPath)) continue
        try {
            const req = createRequire(pkgPath)
            for (const pkg of ['puppeteer', 'puppeteer-core']) {
                try {
                    const mod = req(pkg)
                    if (mod?.launch || mod?.default?.launch) return mod.default || mod
                } catch { /* try next */ }
            }
        } catch { /* ignore */ }
    }
    return null
}

function defaultLaunchArgs(proxyUrl = '') {
    const requireNoSandbox = process.env.AI_PLUGIN_PUPPETEER_NO_SANDBOX === '1'
        || (typeof process.getuid === 'function' && process.getuid() === 0)
    const proxyArgs = []
    if (proxyUrl) {
        try {
            const parsed = new URL(proxyUrl)
            // Never pass proxy credentials via command-line flags; only pass clean host:port proxies.
            if (['http:', 'https:'].includes(parsed.protocol) && !parsed.username && !parsed.password) {
                proxyArgs.push(
                    `--proxy-server=${parsed.origin}`,
                    '--proxy-bypass-list=localhost;*.localhost;*.local;127.0.0.0/8;10.0.0.0/8;100.64.0.0/10;169.254.0.0/16;172.16.0.0/12;192.168.0.0/16;198.18.0.0/15;[::1];[fc00::]/7;[fe80::]/10'
                )
            }
        } catch { /* ignore invalid proxy url */ }
    }
    return [
        ...(requireNoSandbox ? ['--no-sandbox', '--disable-setuid-sandbox'] : []),
        ...proxyArgs,
        '--disable-dev-shm-usage',
        '--disable-gpu',
        '--disable-blink-features=AutomationControlled',
        '--no-first-run',
        '--no-default-browser-check',
        '--disable-extensions',
        '--disable-background-networking',
        '--disable-sync',
        '--metrics-recording-only',
        '--mute-audio'
    ]
}

async function defaultBrowserLauncher() {
    const puppeteer = await loadPuppeteerModule()
    if (!puppeteer) return null
    const executablePath = resolveChromeExecutablePath()
    let proxyUrl = ''
    try {
        proxyUrl = await resolveProxyUrl({ autoDetectProxy: true })
    } catch { proxyUrl = '' }
    const launchOptions = {
        headless: 'new',
        handleSIGINT: false,
        handleSIGTERM: false,
        handleSIGHUP: false,
        args: defaultLaunchArgs(proxyUrl),
        ...(executablePath ? { executablePath } : {})
    }
    const browser = await puppeteer.launch(launchOptions)
    return {
        browser,
        provider: executablePath ? `local-chrome (${path.basename(executablePath)})` : 'local-puppeteer'
    }
}

function forceKillBrowserProcess(browser) {
    try {
        const proc = typeof browser?.process === 'function' ? browser.process() : null
        if (proc && !proc.killed && proc.exitCode === null) {
            proc.kill('SIGKILL')
            return true
        }
    } catch { /* ignore */ }
    return false
}

export function createLocalBrowserManager(options = {}) {
    let currentIdleCloseMs = Math.max(0, Number(options.idleCloseMs ?? DEFAULT_IDLE_CLOSE_MS))
    const maxConcurrentPages = Math.max(1, Number(options.maxConcurrentPages ?? DEFAULT_MAX_CONCURRENT_PAGES))
    const maxPagesPerBrowser = Math.max(1, Number(options.maxPagesPerBrowser ?? DEFAULT_MAX_PAGES_PER_BROWSER))
    const maxBrowserLifetimeMs = Math.max(5_000, Number(options.maxBrowserLifetimeMs ?? DEFAULT_MAX_BROWSER_LIFETIME_MS))
    const closeTimeoutMs = Math.max(200, Number(options.closeTimeoutMs ?? BROWSER_CLOSE_TIMEOUT_MS))
    const launcher = typeof options.launcher === 'function' ? options.launcher : defaultBrowserLauncher

    let browser = null
    let providerName = ''
    let launchPromise = null
    let closingPromise = null
    let idleTimer = null
    let activePages = 0
    let pagesOpenedOnCurrent = 0
    let launchedAt = 0
    let unavailableUntil = 0
    let totalLaunches = 0
    let totalCloses = 0
    const waitQueue = []

    function clearIdleTimer() {
        if (idleTimer) {
            clearTimeout(idleTimer)
            idleTimer = null
        }
    }

    function drainWaiters() {
        while (activePages < maxConcurrentPages && waitQueue.length > 0) {
            const next = waitQueue.shift()
            if (next && !next.settled) {
                next.settled = true
                activePages++
                next.resolve()
            }
        }
    }

    function acquireSlot(signal) {
        throwIfAborted(signal)
        if (activePages < maxConcurrentPages) {
            activePages++
            return Promise.resolve()
        }
        return new Promise((resolve, reject) => {
            const waiter = { settled: false, resolve: null, reject: null }
            const onAbort = () => {
                if (waiter.settled) return
                waiter.settled = true
                const idx = waitQueue.indexOf(waiter)
                if (idx >= 0) waitQueue.splice(idx, 1)
                reject(Object.assign(new Error('请求已取消'), { code: 'AGENT_CANCELLED' }))
            }
            waiter.resolve = () => {
                signal?.removeEventListener('abort', onAbort)
                resolve()
            }
            waiter.reject = err => {
                signal?.removeEventListener('abort', onAbort)
                reject(err)
            }
            signal?.addEventListener('abort', onAbort, { once: true })
            waitQueue.push(waiter)
        })
    }

    function shouldRecycleCurrentBrowser() {
        if (!browser) return false
        if (pagesOpenedOnCurrent >= maxPagesPerBrowser) return true
        if (launchedAt > 0 && Date.now() - launchedAt >= maxBrowserLifetimeMs) return true
        return false
    }

    function scheduleIdleClose(reason = 'idle') {
        clearIdleTimer()
        if (!browser || activePages > 0 || waitQueue.length > 0) return
        if (currentIdleCloseMs === 0 || shouldRecycleCurrentBrowser()) {
            void close(shouldRecycleCurrentBrowser() ? 'recycle' : reason)
            return
        }
        idleTimer = setTimeout(() => {
            idleTimer = null
            if (activePages === 0 && waitQueue.length === 0 && browser) {
                void close(reason)
            }
        }, currentIdleCloseMs)
        idleTimer.unref?.()
    }

    function releaseSlot() {
        activePages = Math.max(0, activePages - 1)
        drainWaiters()
        if (activePages === 0 && waitQueue.length === 0) {
            scheduleIdleClose('idle')
        }
    }

    function detachBrowserState(targetBrowser) {
        if (browser === targetBrowser) {
            browser = null
            providerName = ''
            pagesOpenedOnCurrent = 0
            launchedAt = 0
        }
    }

    async function close(reason = 'manual') {
        clearIdleTimer()
        if (closingPromise) return closingPromise
        const pendingLaunch = launchPromise
        const target = browser
        if (!target && !pendingLaunch) return false

        closingPromise = (async () => {
            let instance = target
            if (!instance && pendingLaunch) {
                try {
                    const launched = await pendingLaunch
                    instance = launched?.browser || null
                } catch {
                    instance = null
                }
            }
            if (!instance) return false
            detachBrowserState(instance)
            totalCloses++
            let closedGracefully = false
            try {
                const sentinel = Symbol('close_timeout')
                const res = await withTimeout(
                    Promise.resolve(instance.close?.()).then(() => true).catch(() => false),
                    closeTimeoutMs,
                    sentinel
                )
                closedGracefully = res === true
            } catch {
                closedGracefully = false
            }
            const killed = closedGracefully ? false : forceKillBrowserProcess(instance)
            if (!closedGracefully && !killed) {
                // 二次确保子进程退出
                forceKillBrowserProcess(instance)
            }
            logger.debug(`[AI-Plugin] 本地浏览器已释放 (reason=${reason}, graceful=${closedGracefully}${killed ? ', killed=SIGKILL' : ''})`)
            return true
        })().finally(() => {
            closingPromise = null
        })
        return closingPromise
    }

    async function ensureBrowser(signal) {
        throwIfAborted(signal)
        if (closingPromise) {
            await closingPromise
            throwIfAborted(signal)
        }
        if (browser) {
            const connected = typeof browser.isConnected === 'function' ? browser.isConnected() : true
            if (connected) {
                clearIdleTimer()
                return { browser, provider: providerName }
            }
            detachBrowserState(browser)
        }
        if (Date.now() < unavailableUntil) return null

        if (!launchPromise) {
            launchPromise = (async () => {
                try {
                    const launched = await launcher()
                    if (!launched?.browser) {
                        unavailableUntil = Date.now() + UNAVAILABLE_COOLDOWN_MS
                        return null
                    }
                    const inst = launched.browser
                    browser = inst
                    providerName = launched.provider || 'local-chrome'
                    pagesOpenedOnCurrent = 0
                    launchedAt = Date.now()
                    totalLaunches++
                    unavailableUntil = 0
                    if (typeof inst.once === 'function') {
                        inst.once('disconnected', () => {
                            detachBrowserState(inst)
                            clearIdleTimer()
                        })
                    }
                    logger.debug(`[AI-Plugin] 本地浏览器已启动 (${providerName}, idleCloseMs=${currentIdleCloseMs})`)
                    return { browser: inst, provider: providerName }
                } catch (err) {
                    unavailableUntil = Date.now() + UNAVAILABLE_COOLDOWN_MS
                    logger.warn(`[AI-Plugin] 本地浏览器启动失败，回退纯 HTTP: ${err.message}`)
                    return null
                } finally {
                    launchPromise = null
                }
            })()
        }

        const launched = await launchPromise
        if (signal?.aborted) {
            if (activePages === 0 && waitQueue.length === 0) scheduleIdleClose('aborted_after_launch')
            throwIfAborted(signal)
        }
        if (closingPromise) {
            await closingPromise
            throwIfAborted(signal)
            return ensureBrowser(signal)
        }
        if (launched?.browser && browser !== launched.browser) {
            return ensureBrowser(signal)
        }
        return launched
    }

    async function isAvailable() {
        if (browser) {
            const connected = typeof browser.isConnected === 'function' ? browser.isConnected() : true
            if (connected) return true
        }
        if (Date.now() < unavailableUntil) return false
        if (options.launcher) return true
        const mod = await loadPuppeteerModule()
        if (!mod) {
            unavailableUntil = Date.now() + UNAVAILABLE_COOLDOWN_MS
            return false
        }
        return true
    }

    async function withPage(taskFn, pageOptions = {}) {
        const signal = pageOptions.signal
        throwIfAborted(signal)
        await acquireSlot(signal)

        let page = null
        let abortHandler = null
        let released = false
        const closePageSafe = async () => {
            if (!page) return
            const target = page
            page = null
            try {
                if (typeof target.isClosed !== 'function' || !target.isClosed()) {
                    await withTimeout(Promise.resolve(target.close?.()).catch(() => {}), PAGE_CLOSE_TIMEOUT_MS)
                }
            } catch { /* ignore */ }
        }

        try {
            clearIdleTimer()
            const handle = await ensureBrowser(signal)
            if (!handle?.browser) return { available: false, provider: '', result: null }

            page = await handle.browser.newPage()
            pagesOpenedOnCurrent++
            throwIfAborted(signal)

            if (signal) {
                abortHandler = () => {
                    void closePageSafe()
                }
                signal.addEventListener('abort', abortHandler, { once: true })
            }

            if (pageOptions.userAgent !== false && typeof page.setUserAgent === 'function') {
                await page.setUserAgent(pageOptions.userAgent || DEFAULT_BROWSER_UA)
            }
            if (pageOptions.extraHTTPHeaders !== false && typeof page.setExtraHTTPHeaders === 'function') {
                await page.setExtraHTTPHeaders(pageOptions.extraHTTPHeaders || {
                    'Accept-Language': 'zh-CN,zh;q=0.9,en-US;q=0.8,en;q=0.7',
                    'Cache-Control': 'no-cache',
                    'Pragma': 'no-cache'
                })
            }
            if (pageOptions.viewport !== false && typeof page.setViewport === 'function') {
                await page.setViewport(pageOptions.viewport || { width: 1365, height: 900, deviceScaleFactor: 1 })
            }
            if (pageOptions.stealth !== false && typeof page.evaluateOnNewDocument === 'function') {
                await page.evaluateOnNewDocument(() => {
                    try {
                        Object.defineProperty(navigator, 'webdriver', { get: () => undefined, configurable: true })
                    } catch {}
                    try {
                        Object.defineProperty(navigator, 'languages', { get: () => ['zh-CN', 'zh', 'en-US', 'en'], configurable: true })
                    } catch {}
                    try {
                        Object.defineProperty(navigator, 'platform', { get: () => 'Win32', configurable: true })
                    } catch {}
                    try {
                        if (!window.chrome) {
                            Object.defineProperty(window, 'chrome', {
                                value: { runtime: {}, app: { isInstalled: false } },
                                configurable: true
                            })
                        }
                    } catch {}
                }).catch(() => {})
            }
            const navTimeoutMs = Math.max(1000, Number(pageOptions.timeoutMs) || 15000)
            if (typeof page.setDefaultNavigationTimeout === 'function') {
                page.setDefaultNavigationTimeout(navTimeoutMs)
            }
            if (typeof page.setDefaultTimeout === 'function') {
                page.setDefaultTimeout(navTimeoutMs)
            }

            const blockedTypes = new Set(Array.isArray(pageOptions.blockResources) ? pageOptions.blockResources : [])
            const validateSubrequests = pageOptions.validateSubrequests === true
            if (validateSubrequests && typeof page.setRequestInterception !== 'function') {
                throw new Error('当前浏览器不支持请求校验，已停止网页加载')
            }
            if ((blockedTypes.size > 0 || validateSubrequests) && typeof page.setRequestInterception === 'function') {
                await page.setRequestInterception(true)
                page.on('request', request => {
                    const type = typeof request.resourceType === 'function' ? request.resourceType() : ''
                    if (blockedTypes.has(type)) {
                        return void Promise.resolve(request.abort()).catch(() => {})
                    }
                    if (validateSubrequests) {
                        const reqUrl = typeof request.url === 'function' ? request.url() : ''
                        if (/^(?:data:|about:|blob:)/i.test(reqUrl)) {
                            return void Promise.resolve(request.continue()).catch(() => {})
                        }
                        return void assertPublicUrl(reqUrl, {
                            allowConfiguredPrivateNetwork: pageOptions.allowConfiguredPrivateNetwork === true,
                            approvedPrivateOrigins: pageOptions.approvedPrivateOrigins,
                            rejectUrlCredentials: true
                        })
                            .then(() => request.continue())
                            .catch(() => request.abort().catch(() => {}))
                    }
                    return void Promise.resolve(request.continue()).catch(() => {})
                })
            }

            throwIfAborted(signal)
            const result = await taskFn(page, { provider: handle.provider })
            throwIfAborted(signal)
            return { available: true, provider: handle.provider, result }
        } catch (err) {
            if (signal?.aborted || isAbortError(err, signal)) {
                throw Object.assign(new Error('请求已取消'), { code: 'AGENT_CANCELLED' })
            }
            throw err
        } finally {
            if (signal && abortHandler) signal.removeEventListener('abort', abortHandler)
            await closePageSafe()
            if (!released) {
                released = true
                releaseSlot()
            }
        }
    }

    function forceKillSync() {
        clearIdleTimer()
        if (browser) {
            const target = browser
            detachBrowserState(target)
            forceKillBrowserProcess(target)
        }
    }

    function getStats() {
        return {
            running: Boolean(browser),
            provider: providerName,
            activePages,
            queuedWaiters: waitQueue.length,
            pagesOpenedOnCurrent,
            totalLaunches,
            totalCloses,
            idleCloseMs: currentIdleCloseMs,
            idleTimerActive: Boolean(idleTimer)
        }
    }

    function resetUnavailableCooldown() {
        unavailableUntil = 0
    }

    function setIdleCloseMs(nextMs) {
        const parsed = Number(nextMs)
        if (!Number.isFinite(parsed) || parsed < 0) return
        currentIdleCloseMs = parsed
        if (activePages === 0 && waitQueue.length === 0 && browser) {
            scheduleIdleClose('reconfigured')
        }
    }

    return {
        withPage,
        close,
        forceKillSync,
        isAvailable,
        getStats,
        resetUnavailableCooldown,
        setIdleCloseMs
    }
}

function resolveDefaultIdleCloseMs() {
    const raw = process.env.AN0_LOCAL_BROWSER_IDLE_CLOSE_MS
    if (raw !== undefined && String(raw).trim() !== "") {
        const parsed = Number(raw)
        if (Number.isFinite(parsed) && parsed >= 0) return parsed
    }
    return DEFAULT_IDLE_CLOSE_MS
}

const defaultManager = createLocalBrowserManager({
    idleCloseMs: resolveDefaultIdleCloseMs()
})

let exitHooksInstalled = false
function installExitHooks() {
    if (exitHooksInstalled) return
    exitHooksInstalled = true
    // 与 utils/vector_db.js 保持一致：只注册 exit 钩子同步强杀子进程，
    // 绝不常驻挂载 SIGINT/SIGTERM 监听器，避免干扰 Node 默认信号退出或 vector_memory 断点落盘。
    process.once('exit', () => {
        defaultManager.forceKillSync()
    })
}
installExitHooks()

export const withLocalBrowserPage = (taskFn, options) => defaultManager.withPage(taskFn, options)
export const closeLocalBrowser = (reason = 'manual') => defaultManager.close(reason)
export const isLocalBrowserAvailable = () => defaultManager.isAvailable()
export const getLocalBrowserStats = () => defaultManager.getStats()
export const configureLocalBrowser = ({ idleCloseMs } = {}) => {
    if (idleCloseMs !== undefined) defaultManager.setIdleCloseMs(idleCloseMs)
}
export { DEFAULT_BROWSER_UA }
