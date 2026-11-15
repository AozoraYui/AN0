import { pluginLogger as logger } from '../utils/plugin_logger.js'
import plugin from '../../../lib/plugins/plugin.js'
import { GROUP_REQUEST_KEY, GROUP_REQUEST_TTL_SECONDS } from '../tools/group_admin.js'
import { pickEventGroup } from '../utils/platform_compat.js'

/**
 * 入群申请监听
 * 监听 request 事件中的加群申请（sub_type=add），把待审申请缓存到 redis，
 * 供 AI 的 group_request_list / group_request_handle 工具读取与处理。
 * 仅做记录，不自动同意或拒绝。
 */
async function captureGroupRequest(e, { officialBot = false } = {}) {
    try {
        const isSupportedRequest = officialBot
            ? e.notice_type === 'group' && e.sub_type === 'join_request'
            : e.request_type === 'group' && e.sub_type === 'add'
        const requestId = String(e.join_request_id || e.flag || '').trim()
        if (!isSupportedRequest || !e.group_id || !e.user_id || !requestId) return false
        if (typeof redis === 'undefined' || !redis.set) return false

        const client = global.AIPluginClient
        if (!client || client.enableGroupAdmin === false) return false

        let nickname = e.nickname || e.username || ''
        if (!nickname) {
            try {
                const info = await (e.bot ?? Bot).pickUser?.(e.user_id)?.getInfo?.()
                nickname = info?.nickname || ''
            } catch { /* 忽略 */ }
        }

        const record = {
            user_id: String(e.user_id),
            group_id: String(e.group_id),
            flag: requestId,
            sub_type: officialBot ? 'official_join_request' : e.sub_type,
            source: officialBot ? 'qq_official_bot' : 'onebot',
            comment: e.comment || e.verify_info || e.apply_source || '',
            nickname: nickname || '',
            time: Date.now()
        }
        await redis.set(GROUP_REQUEST_KEY(record.group_id, record.user_id, requestId), JSON.stringify(record), { EX: GROUP_REQUEST_TTL_SECONDS })
        logger.info(`[AI-Plugin] 已记录${officialBot ? '官方机器人' : ''}入群申请：群 ${record.group_id} 用户 ${record.user_id}`)

        try {
            const group = pickEventGroup(e)
            const who = `${record.nickname || '未知用户'}(${record.user_id})`
            const comment = record.comment ? `\n申请信息：${record.comment}` : ''
            if (group?.sendMsg) {
                const instruction = officialBot
                    ? '该适配器暂不支持在聊天中自动审批，请前往 QQ 开放平台处理。'
                    : '你可以直接回复「同意申请」或「拒绝申请」；有多条申请时请带上用户 ID 或昵称。'
                await group.sendMsg(`收到入群申请：${who}${comment}\n${instruction}`)
                logger.info(`[AI-Plugin] 已发送入群申请提示：群 ${record.group_id} 用户 ${record.user_id}`)
            } else {
                logger.warn(`[AI-Plugin] 无法发送入群申请提示：未取得群对象，群 ${record.group_id}`)
            }
        } catch (noticeErr) {
            logger.warn(`[AI-Plugin] 发送入群申请提示失败: ${noticeErr.message}`)
        }
    } catch (err) {
        logger.error('[AI-Plugin] 记录入群申请失败:', err)
    }
    return false
}

export class AIGroupRequest extends plugin {
    constructor() {
        super({
            name: '[AI插件]AI入群申请监听',
            dsc: '记录入群申请供 AI 审核',
            event: 'request.group.add',
            priority: 5000
        })
    }

    async accept(e) {
        return captureGroupRequest(e)
    }
}

export class AIOfficialBotGroupRequest extends plugin {
    constructor() {
        super({
            name: '[AI插件]AI官方机器人入群申请监听',
            dsc: '记录官方机器人入群申请',
            event: 'notice.group.join_request',
            priority: 5000
        })
    }

    async accept(e) {
        return captureGroupRequest(e, { officialBot: true })
    }
}
