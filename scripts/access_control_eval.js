import assert from 'node:assert/strict'
import fs from 'node:fs'
import yaml from 'yaml'

globalThis.logger = globalThis.logger || { info() {}, warn() {}, error() {}, debug() {} }

const { ACCESS_CONTROL_FILE, Config } = await import('../utils/config.js')
const {
    ACCESS_MODIFY_REG,
    TRUSTED_GROUP_MODIFY_REG,
    applyAccessListChange,
    checkAccess,
    clearAccessConfigCache,
    extractMentionedTargetUsers,
    getAccessConfig,
    resolveGroupAccessTargets,
    resolveUserAccessTargets,
    saveAccessConfig
} = await import('../utils/access.js')
const {
    isSupportedPlatformId,
    matchesPlatformIdList,
    normalizePlatformIdForStorage
} = await import('../utils/platform_compat.js')
const { buildEnvironmentHint } = await import('../utils/message_context.js')

const BOT_SELF_ID = '4013996123'
const BOT_APP_ID = '102099999'
const BOT_OPENID = '00112233445566778899AABBCCDDEEFF'
const GROUP_OPENID = '86977ABEB27014AC794DACDD08AB0CCE'
const USER_OPENID_1 = '992E05D7DF37B4EE6B0111C01189F3DD'
const USER_OPENID_2 = 'A1B2C3D4E5F60718293A4B5C6D7E8F90'
const OTHER_BOT_PREFIXED_GROUP = `999888777:${GROUP_OPENID}`

function makeOfficialBot({ prefix = 'none', separator = ':' } = {}) {
    const idPrefix = () => {
        if (prefix === 'none') return ''
        if (prefix === 'appid') return BOT_APP_ID
        return BOT_SELF_ID
    }
    const rawId = (id) => String(id ?? '').replace(/^\d+[:_\uF03A-]/, '')
    const stripSelfId = (id, selfId) => {
        const val = String(id ?? '')
        for (const p of [selfId, BOT_APP_ID, idPrefix()].filter(Boolean)) {
            for (const sep of [separator, ':', '_', '\uF03A', '-']) {
                if (val.startsWith(`${p}${sep}`)) return val.slice(p.length + sep.length)
            }
        }
        return val
    }
    const makeId = (selfId, raw) => {
        const clean = rawId(raw)
        const p = idPrefix()
        return p ? `${p}${separator}${clean}` : clean
    }
    return {
        self_id: BOT_SELF_ID,
        uin: BOT_SELF_ID,
        info: { appid: BOT_APP_ID },
        sdk: {},
        adapter: { id: 'QQBot', name: 'QQBot', rawId, stripSelfId, makeId }
    }
}

let passed = 0
function check(name, fn) {
    fn()
    passed++
}

async function checkAsync(name, fn) {
    await fn()
    passed++
}

// 1. Regex matching coverage
check('regex matches compact and spaced variants', () => {
    const m1 = '#ai权限添加白名单群'.match(ACCESS_MODIFY_REG)
    assert.equal(m1?.[1], '添加')
    assert.equal(m1?.[2], '白名单')
    assert.equal(m1?.[3], '群')
    assert.equal(m1?.[4], undefined)

    const m2 = '#ai权限删除 黑名单 群'.match(ACCESS_MODIFY_REG)
    assert.equal(m2?.[1], '删除')
    assert.equal(m2?.[2], '黑名单')
    assert.equal(m2?.[3], '群')

    const m2b = '#ai权限添加白名单群聊'.match(ACCESS_MODIFY_REG)
    assert.equal(m2b?.[3], '群聊')

    const m3 = '#ai权限添加 白名单 用户 @张三'.match(ACCESS_MODIFY_REG)
    assert.equal(m3?.[1], '添加')
    assert.equal(m3?.[2], '白名单')
    assert.equal(m3?.[3], '用户')
    assert.equal(m3?.[4], '@张三')

    const t1 = '#ai信任群添加'.match(TRUSTED_GROUP_MODIFY_REG)
    assert.equal(t1?.[1], '添加')
    assert.equal(t1?.[2], undefined)

    const t2 = `#ai信任群删除 ${GROUP_OPENID}`.match(TRUSTED_GROUP_MODIFY_REG)
    assert.equal(t2?.[1], '删除')
    assert.equal(t2?.[2], GROUP_OPENID)
})

// 2. Group target resolution (official bot & OneBot)
check('official bot group command omits id and resolves current group openid, ignoring @bot', () => {
    const event = {
        bot: makeOfficialBot(),
        self_id: BOT_SELF_ID,
        isGroup: true,
        group_id: GROUP_OPENID,
        user_id: USER_OPENID_1,
        message: [
            { type: 'at', qq: BOT_SELF_ID },
            { type: 'text', text: '#ai权限添加白名单群' }
        ]
    }
    const res = resolveGroupAccessTargets(event, '')
    assert.equal(res.ok, true)
    assert.equal(res.targets.length, 1)
    assert.equal(res.targets[0].id, GROUP_OPENID)
    assert.equal(res.targets[0].source, 'current_group')
})

check('official bot private chat group command without id returns clear error', () => {
    const event = {
        bot: makeOfficialBot(),
        self_id: BOT_SELF_ID,
        isPrivate: true,
        user_id: USER_OPENID_1
    }
    const res = resolveGroupAccessTargets(event, '')
    assert.equal(res.ok, false)
    assert.match(res.error, /请在目标群聊中直接发送/)
})

check('explicit invalid group arg errors instead of silently falling back to current group', () => {
    const event = {
        bot: makeOfficialBot(),
        self_id: BOT_SELF_ID,
        isGroup: true,
        group_id: GROUP_OPENID,
        user_id: USER_OPENID_1
    }
    const res = resolveGroupAccessTargets(event, 'invalid-group-id')
    assert.equal(res.ok, false)
    assert.match(res.error, /群号格式不正确/)
})

check('explicit lowercase openid normalizes to uppercase', () => {
    const event = { bot: makeOfficialBot(), self_id: BOT_SELF_ID }
    const res = resolveGroupAccessTargets(event, GROUP_OPENID.toLowerCase())
    assert.equal(res.ok, true)
    assert.equal(res.targets[0].id, GROUP_OPENID)
})

// 3. User target resolution via @mention, mentions fallback, reply fallback, plain-text @ detection
await checkAsync('official bot @bot + @user extracts target openid and excludes @bot and @all', async () => {
    const event = {
        bot: makeOfficialBot(),
        self_id: BOT_SELF_ID,
        isGroup: true,
        group_id: GROUP_OPENID,
        user_id: USER_OPENID_1,
        message: [
            { type: 'at', qq: BOT_SELF_ID, user_id: BOT_OPENID, is_you: 'true', bot: 'true' },
            { type: 'text', text: '#ai权限添加白名单用户 ' },
            { type: 'at', qq: 'all', user_id: 'all' },
            { type: 'at', qq: USER_OPENID_2, user_id: USER_OPENID_2, username: '测试同学' }
        ]
    }
    const res = await resolveUserAccessTargets(event, '')
    assert.equal(res.ok, true)
    assert.equal(res.targets.length, 1)
    assert.equal(res.targets[0].id, USER_OPENID_2)
    assert.equal(res.targets[0].label, '测试同学')
    assert.equal(res.targets[0].source, 'at')
})

await checkAsync('official bot supports batch @mentions of multiple users', async () => {
    const event = {
        bot: makeOfficialBot({ prefix: 'appid' }),
        self_id: BOT_SELF_ID,
        isGroup: true,
        group_id: `${BOT_APP_ID}:${GROUP_OPENID}`,
        message: [
            { type: 'at', qq: BOT_SELF_ID },
            { type: 'text', text: '#ai权限添加白名单用户' },
            { type: 'at', qq: `${BOT_APP_ID}:${USER_OPENID_1}`, user_id: USER_OPENID_1, username: '甲' },
            { type: 'at', qq: `${BOT_APP_ID}:${USER_OPENID_2}`, user_id: USER_OPENID_2, username: '乙' }
        ]
    }
    const res = await resolveUserAccessTargets(event, '')
    assert.equal(res.ok, true)
    assert.deepEqual(res.targets.map(t => t.id), [`${BOT_APP_ID}:${USER_OPENID_1}`, `${BOT_APP_ID}:${USER_OPENID_2}`])
})

await checkAsync('official bot falls back to raw.mentions when message at segments were stripped', async () => {
    const event = {
        bot: makeOfficialBot({ prefix: 'appid' }),
        self_id: BOT_SELF_ID,
        isGroup: true,
        group_id: `${BOT_APP_ID}:${GROUP_OPENID}`,
        message: [
            { type: 'at', qq: BOT_SELF_ID },
            { type: 'text', text: '#ai权限添加白名单用户' }
        ],
        raw: {
            content: `<@${BOT_OPENID}> #ai权限添加白名单用户 <@${USER_OPENID_2}>`,
            mentions: [
                { id: BOT_OPENID, bot: true, is_you: true, username: 'AN0' },
                { id: USER_OPENID_2, bot: false, username: '小明' }
            ]
        }
    }
    const extracted = extractMentionedTargetUsers(event)
    assert.equal(extracted.length, 1)
    assert.equal(extracted[0].id, `${BOT_APP_ID}:${USER_OPENID_2}`)
    assert.equal(extracted[0].label, '小明')
})

await checkAsync('official bot plain-text @nickname without mentions returns helpful diagnostic', async () => {
    const event = {
        bot: makeOfficialBot(),
        self_id: BOT_SELF_ID,
        isGroup: true,
        group_id: GROUP_OPENID,
        message: [
            { type: 'at', qq: BOT_SELF_ID },
            { type: 'text', text: '#ai权限添加白名单用户 @Aoi Yui' }
        ]
    }
    const res = await resolveUserAccessTargets(event, '@Aoi Yui', { action: '添加', typeKeyword: '白名单用户' })
    assert.equal(res.ok, false)
    assert.match(res.error, /未携带对方 OpenID/)
    assert.match(res.error, /群全量消息/)
})

await checkAsync('official bot @mention segment paired with trailing @nickname text resolves real openid', async () => {
    const event = {
        bot: makeOfficialBot(),
        self_id: BOT_SELF_ID,
        isGroup: true,
        group_id: GROUP_OPENID,
        message: [
            { type: 'at', qq: BOT_SELF_ID },
            { type: 'text', text: '#ai权限添加白名单用户 @小明' },
            { type: 'at', qq: USER_OPENID_2, username: '小明' }
        ]
    }
    const res = await resolveUserAccessTargets(event, '@小明')
    assert.equal(res.ok, true)
    assert.equal(res.targets[0].id, USER_OPENID_2)
})

await checkAsync('replying to another user message resolves their openid', async () => {
    const event = {
        bot: makeOfficialBot(),
        self_id: BOT_SELF_ID,
        isGroup: true,
        group_id: GROUP_OPENID,
        reply_id: 'msg-100',
        message: [
            { type: 'reply', id: 'msg-100' },
            { type: 'at', qq: BOT_SELF_ID },
            { type: 'text', text: '#ai权限添加黑名单用户' }
        ],
        async getReply() {
            return { sender: { user_id: USER_OPENID_2, nickname: '被回复的人' } }
        }
    }
    const res = await resolveUserAccessTargets(event, '')
    assert.equal(res.ok, true)
    assert.equal(res.targets[0].id, USER_OPENID_2)
    assert.equal(res.targets[0].source, 'reply')
})

await checkAsync('replying to bot own message is rejected instead of adding bot itself', async () => {
    const event = {
        bot: makeOfficialBot(),
        self_id: BOT_SELF_ID,
        isGroup: true,
        group_id: GROUP_OPENID,
        reply_id: 'msg-bot',
        message: [
            { type: 'reply', id: 'msg-bot' },
            { type: 'at', qq: BOT_SELF_ID },
            { type: 'text', text: '#ai权限添加黑名单用户' }
        ],
        async getReply() {
            return { sender: { user_id: BOT_SELF_ID } }
        }
    }
    const res = await resolveUserAccessTargets(event, '')
    assert.equal(res.ok, false)
    assert.match(res.error, /不能将机器人自身作为权限目标/)
})

await checkAsync('OneBot numeric @mention and explicit numeric QQ ID work cleanly', async () => {
    const oneBotEvent = {
        bot: { self_id: 100001, adapter: { id: 'OneBotv11' } },
        self_id: 100001,
        isGroup: true,
        group_id: 666666,
        message: [
            { type: 'at', qq: 100001 },
            { type: 'text', text: '#ai权限添加白名单用户' },
            { type: 'at', qq: 123456789 }
        ]
    }
    const r1 = await resolveUserAccessTargets(oneBotEvent, '')
    assert.equal(r1.ok, true)
    assert.equal(r1.targets[0].id, '123456789')

    const r2 = await resolveUserAccessTargets(oneBotEvent, '987654321')
    assert.equal(r2.ok, true)
    assert.deepEqual(r2.targets.map(t => t.id), ['987654321', '123456789'])
})

// 4. Case-insensitive OpenID + same-bot prefix normalization + cross-bot prefix isolation
check('OpenID matching, deduplication, removal and cross-bot prefix isolation', () => {
    const officialBareEvent = { bot: makeOfficialBot({ prefix: 'none' }), self_id: BOT_SELF_ID }
    const officialPrefixedEvent = { bot: makeOfficialBot({ prefix: 'appid' }), self_id: BOT_SELF_ID }

    assert.equal(isSupportedPlatformId(GROUP_OPENID), true)
    assert.equal(isSupportedPlatformId(`${BOT_APP_ID}:${GROUP_OPENID}`), true)
    assert.equal(isSupportedPlatformId('qg_12345:67890'), true)
    assert.equal(normalizePlatformIdForStorage(GROUP_OPENID.toLowerCase()), GROUP_OPENID)

    // Same-bot prefix <-> bare OpenID matches
    assert.equal(matchesPlatformIdList([GROUP_OPENID.toLowerCase()], `${BOT_APP_ID}:${GROUP_OPENID}`, officialPrefixedEvent), true)
    assert.equal(matchesPlatformIdList([`${BOT_APP_ID}:${GROUP_OPENID.toLowerCase()}`], GROUP_OPENID, officialBareEvent), true)

    // Different bot prefix MUST NOT match
    assert.equal(matchesPlatformIdList([OTHER_BOT_PREFIXED_GROUP], GROUP_OPENID, officialBareEvent), false)
    assert.equal(matchesPlatformIdList([OTHER_BOT_PREFIXED_GROUP], `${BOT_APP_ID}:${GROUP_OPENID}`, officialPrefixedEvent), false)

    // applyAccessListChange deduplicates and removes all equivalent entries
    const added = applyAccessListChange([GROUP_OPENID.toLowerCase()], '添加', [{ id: `${BOT_APP_ID}:${GROUP_OPENID}` }], officialPrefixedEvent)
    assert.equal(added.changed.length, 0)
    assert.equal(added.unchanged.length, 1)

    const removed = applyAccessListChange(
        [GROUP_OPENID.toLowerCase(), `${BOT_APP_ID}:${GROUP_OPENID}`, OTHER_BOT_PREFIXED_GROUP],
        '删除',
        [{ id: GROUP_OPENID }],
        officialBareEvent
    )
    assert.equal(removed.changed.length, 1)
    assert.deepEqual(removed.next, [OTHER_BOT_PREFIXED_GROUP])
})

// 5. End-to-end checkAccess & buildEnvironmentHint with YAML numeric + OpenID entries (restores files cleanly)
const hadOriginalAccessFile = fs.existsSync(ACCESS_CONTROL_FILE)
const originalAccessRaw = hadOriginalAccessFile ? fs.readFileSync(ACCESS_CONTROL_FILE, 'utf8') : null
const originalTrustedGroups = [...Config.trustedGroups]

try {
    fs.writeFileSync(ACCESS_CONTROL_FILE, yaml.stringify({
        mode: 'whitelist',
        whitelist_groups: [12345678, GROUP_OPENID.toLowerCase()],
        whitelist_users: [USER_OPENID_1.toLowerCase()],
        blacklist_groups: [],
        blacklist_users: [USER_OPENID_2]
    }), 'utf8')
    clearAccessConfigCache()

    const loaded = getAccessConfig()
    assert.deepEqual(loaded.whitelist_groups, ['12345678', GROUP_OPENID.toLowerCase()])

    await checkAsync('checkAccess allows numeric YAML group, lowercase OpenID group, prefixed same-bot OpenID, and blocks blacklisted user', async () => {
        const officialPrefixedBot = makeOfficialBot({ prefix: 'appid' })
        assert.equal(await checkAccess({
            bot: { adapter: { id: 'OneBotv11' } },
            isGroup: true,
            group_id: 12345678,
            user_id: 555555,
            isMaster: false
        }), true)

        assert.equal(await checkAccess({
            bot: officialPrefixedBot,
            self_id: BOT_SELF_ID,
            isGroup: true,
            group_id: `${BOT_APP_ID}:${GROUP_OPENID}`,
            user_id: 'ABCDEF0123456789ABCDEF0123456789',
            isMaster: false
        }), true)

        // Blacklisted user blocked even in whitelisted group
        assert.equal(await checkAccess({
            bot: officialPrefixedBot,
            self_id: BOT_SELF_ID,
            isGroup: true,
            group_id: `${BOT_APP_ID}:${GROUP_OPENID}`,
            user_id: `${BOT_APP_ID}:${USER_OPENID_2}`,
            isMaster: false
        }), false)

        // Whitelisted user allowed in private chat (case-insensitive)
        assert.equal(await checkAccess({
            bot: officialPrefixedBot,
            self_id: BOT_SELF_ID,
            isGroup: false,
            isPrivate: true,
            user_id: USER_OPENID_1,
            isMaster: false
        }), true)
    })

    // Save roundtrip preserves normalized strings
    saveAccessConfig(loaded)
    assert.deepEqual(getAccessConfig().whitelist_groups, ['12345678', GROUP_OPENID.toLowerCase()])

    // buildEnvironmentHint recognizes official bot OpenID trusted group case-insensitively and across same-bot prefix
    check('buildEnvironmentHint matches official bot trusted group', () => {
        Config.trustedGroups = [GROUP_OPENID.toLowerCase()]
        const hint = buildEnvironmentHint({
            bot: makeOfficialBot({ prefix: 'appid' }),
            self_id: BOT_SELF_ID,
            isGroup: true,
            group_id: `${BOT_APP_ID}:${GROUP_OPENID}`
        })
        assert.match(hint, /受信任的群聊环境/)
    })
} finally {
    if (hadOriginalAccessFile && originalAccessRaw !== null) {
        fs.writeFileSync(ACCESS_CONTROL_FILE, originalAccessRaw, 'utf8')
    } else if (!hadOriginalAccessFile && fs.existsSync(ACCESS_CONTROL_FILE)) {
        fs.unlinkSync(ACCESS_CONTROL_FILE)
    }
    clearAccessConfigCache()
    Config.trustedGroups = originalTrustedGroups
}


check('apps/*.js only export plugin subclasses so index.js loader never crashes', () => {
    const appsDir = new URL('../apps/', import.meta.url)
    for (const file of fs.readdirSync(appsDir).filter(f => f.endsWith('.js'))) {
        const src = fs.readFileSync(new URL(file, appsDir), 'utf8')
        const exports = [...src.matchAll(/^export\s+(.+)$/gm)].map(m => m[1].trim())
        assert.ok(exports.length > 0, `${file} should export at least one plugin class`)
        for (const line of exports) {
            assert.match(line, /^class\s+\w+\s+extends\s+plugin\b/, `${file} has non-plugin export: ${line}`)
        }
    }
})

console.log(`Access control eval: ${passed} passed, 0 failed`)
