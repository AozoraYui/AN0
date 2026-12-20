import assert from 'node:assert/strict'

globalThis.logger = { debug() {}, info() {}, warn() {}, error() {} }

const { createLocalBrowserManager } = await import('../utils/local_browser.js')

function sleep(ms) {
    return new Promise(resolve => setTimeout(resolve, ms))
}

function createFakeBrowser(options = {}) {
    let connected = true
    let closedCount = 0
    let killedSignal = ''
    const openedPages = []
    const listeners = new Map()
    const fakeProc = {
        killed: false,
        exitCode: null,
        kill(sig) {
            killedSignal = sig
            this.killed = true
            this.exitCode = 137
            connected = false
        }
    }
    const browser = {
        isConnected: () => connected,
        process: () => fakeProc,
        once(event, fn) {
            listeners.set(event, fn)
        },
        async newPage() {
            const pageState = {
                closed: false,
                requestHandlers: [],
                interceptionEnabled: false
            }
            const page = {
                isClosed: () => pageState.closed,
                async close() {
                    pageState.closed = true
                },
                async setUserAgent() {},
                async setExtraHTTPHeaders() {},
                async setViewport() {},
                async evaluateOnNewDocument(fn) {
                    pageState.initScripts = pageState.initScripts || []
                    pageState.initScripts.push(fn)
                },
                setDefaultNavigationTimeout() {},
                setDefaultTimeout() {},
                async setRequestInterception(flag) {
                    pageState.interceptionEnabled = flag
                },
                on(event, fn) {
                    if (event === 'request') pageState.requestHandlers.push(fn)
                },
                _state: pageState
            }
            openedPages.push(pageState)
            return page
        },
        async close() {
            closedCount++
            if (options.hangOnClose) {
                await new Promise(() => {})
            }
            connected = false
            fakeProc.exitCode = 0
        }
    }
    return {
        browser,
        getStats: () => ({
            connected,
            closedCount,
            killedSignal,
            openedPagesCount: openedPages.length,
            allPagesClosed: openedPages.every(p => p.closed)
        })
    }
}

// 1. 正常使用后立刻关闭 page，空闲超时后自动释放浏览器进程
{
    let lastFake = null
    const manager = createLocalBrowserManager({
        idleCloseMs: 60,
        launcher: async () => {
            lastFake = createFakeBrowser()
            return { browser: lastFake.browser, provider: 'fake-chrome' }
        }
    })
    const res = await manager.withPage(async () => 'ok')
    assert.equal(res.available, true)
    assert.equal(res.result, 'ok')
    assert.equal(lastFake.getStats().allPagesClosed, true)
    assert.equal(manager.getStats().activePages, 0)
    assert.equal(manager.getStats().running, true)

    await sleep(110)
    assert.equal(manager.getStats().running, false)
    assert.equal(manager.getStats().totalCloses, 1)
    assert.equal(lastFake.getStats().closedCount, 1)
}

// 2. idleCloseMs=0 用完即立刻释放进程
{
    let lastFake = null
    const manager = createLocalBrowserManager({
        idleCloseMs: 0,
        launcher: async () => {
            lastFake = createFakeBrowser()
            return { browser: lastFake.browser, provider: 'fake-chrome' }
        }
    })
    await manager.withPage(async () => 42)
    await sleep(20)
    assert.equal(manager.getStats().running, false)
    assert.equal(lastFake.getStats().closedCount, 1)
}

// 3. 任务抛异常依然安全关闭页面并释放浏览器进程
{
    let lastFake = null
    const manager = createLocalBrowserManager({
        idleCloseMs: 40,
        launcher: async () => {
            lastFake = createFakeBrowser()
            return { browser: lastFake.browser, provider: 'fake-chrome' }
        }
    })
    await assert.rejects(() => manager.withPage(async () => {
        throw new Error('boom')
    }), /boom/)
    assert.equal(lastFake.getStats().allPagesClosed, true)
    assert.equal(manager.getStats().activePages, 0)
    await sleep(90)
    assert.equal(manager.getStats().running, false)
    assert.equal(lastFake.getStats().closedCount, 1)
}

// 4. browser.close() 卡死超时时强杀 SIGKILL，杜绝僵尸进程
{
    let lastFake = null
    const manager = createLocalBrowserManager({
        idleCloseMs: 0,
        closeTimeoutMs: 220,
        launcher: async () => {
            lastFake = createFakeBrowser({ hangOnClose: true })
            return { browser: lastFake.browser, provider: 'fake-hang-chrome' }
        }
    })
    await manager.withPage(async () => 'done')
    await sleep(320)
    assert.equal(manager.getStats().running, false)
    assert.equal(lastFake.getStats().killedSignal, 'SIGKILL')
}

// 5. 并发上限排队 + AbortSignal 取消排队
{
    let peak = 0
    let active = 0
    const manager = createLocalBrowserManager({
        idleCloseMs: 50,
        maxConcurrentPages: 2,
        launcher: async () => ({ browser: createFakeBrowser().browser, provider: 'fake-chrome' })
    })
    const abortCtrl = new AbortController()
    const runTask = (delayMs, signal) => manager.withPage(async () => {
        active++
        peak = Math.max(peak, active)
        await sleep(delayMs)
        active--
        return delayMs
    }, { signal })

    const p1 = runTask(70)
    const p2 = runTask(70)
    const p3 = runTask(20, abortCtrl.signal)
    const p4 = runTask(20)
    setTimeout(() => abortCtrl.abort(), 15)

    await assert.rejects(() => p3, err => err.code === 'AGENT_CANCELLED')
    const [r1, r2, r4] = await Promise.all([p1, p2, p4])
    assert.equal(r1.result, 70)
    assert.equal(r2.result, 70)
    assert.equal(r4.result, 20)
    assert.equal(peak, 2)
    await sleep(100)
    assert.equal(manager.getStats().running, false)
}

// 6. 超过 maxPagesPerBrowser 自动轮换释放旧实例
{
    const instances = []
    const manager = createLocalBrowserManager({
        idleCloseMs: 500,
        maxPagesPerBrowser: 2,
        launcher: async () => {
            const fake = createFakeBrowser()
            instances.push(fake)
            return { browser: fake.browser, provider: 'fake-chrome' }
        }
    })
    await manager.withPage(async () => 1)
    assert.equal(manager.getStats().running, true)
    await manager.withPage(async () => 2)
    await sleep(30)
    assert.equal(instances.length, 1)
    assert.equal(instances[0].getStats().closedCount, 1)
    assert.equal(manager.getStats().running, false)
}

// 7. 子请求拦截屏蔽重资源并执行 SSRF 内网地址阻断
{
    const manager = createLocalBrowserManager({
        idleCloseMs: 0,
        launcher: async () => ({ browser: createFakeBrowser().browser, provider: 'fake-chrome' })
    })
    const events = []
    await manager.withPage(async page => {
        const handler = page._state.requestHandlers[0]
        assert.equal(typeof handler, 'function')
        const fire = (type, url) => new Promise(resolve => {
            handler({
                resourceType: () => type,
                url: () => url,
                abort: async () => { events.push(`abort:${type}:${url}`); resolve() },
                continue: async () => { events.push(`continue:${type}:${url}`); resolve() }
            })
        })
        await fire('image', 'https://example.com/a.png')
        await fire('document', 'http://127.0.0.1:8080/secret')
        await fire('document', 'http://127.0.0.1:3001/allowed')
        await fire('document', 'https://93.184.216.34/public')
    }, {
        blockResources: ['image', 'stylesheet', 'font', 'media'],
        validateSubrequests: true,
        allowConfiguredPrivateNetwork: false,
        approvedPrivateOrigins: ['http://127.0.0.1:3001']
    })
    assert.ok(events.includes('abort:image:https://example.com/a.png'))
    assert.ok(events.includes('abort:document:http://127.0.0.1:8080/secret'))
    assert.ok(events.includes('continue:document:http://127.0.0.1:3001/allowed'))
    assert.ok(events.includes('continue:document:https://93.184.216.34/public'))
    await sleep(30)
    assert.equal(manager.getStats().running, false)
}

// 8. 模块加载不挂载常驻 SIGINT/SIGTERM 监听器（避免干扰进程默认信号退出与向量断点落盘）
{
    assert.equal(process.listenerCount('SIGINT'), 0)
    assert.equal(process.listenerCount('SIGTERM'), 0)
}

// 9. 默认注入基础反无头检测初始化脚本（可通过 stealth: false 关闭）
{
    const manager = createLocalBrowserManager({
        idleCloseMs: 0,
        launcher: async () => ({ browser: createFakeBrowser().browser, provider: 'fake-chrome' })
    })
    await manager.withPage(async page => {
        assert.equal(page._state.initScripts?.length, 1)
    })
    await manager.withPage(async page => {
        assert.equal(page._state.initScripts?.length || 0, 0)
    }, { stealth: false })
    await sleep(30)
    assert.equal(manager.getStats().running, false)
}

console.log('Local browser eval: 9 passed, 0 failed')
