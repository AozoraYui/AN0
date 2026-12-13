import plugin from '../../../lib/plugins/plugin.js'
import { Config } from '../utils/config.js'
import { resolveModelDisplay, resolveModelGroup } from '../utils/common.js'

const AN0_COMMANDS_DOC_URL = 'gitea.uninstall.run/AozoraYui/AN0/src/branch/main/docs/commands.md'

export function buildHelpText({
    aiName = Config.AI_NAME,
    chatCmd = Config.CHAT_COMMAND,
    drawCmd = Config.DRAW_COMMAND,
    defaultModelDisplay = resolveModelDisplay(resolveModelGroup('', Config.DEFAULT_MODEL_GROUP)),
    isMaster = false
} = {}) {
    const sections = [
        [
            `AN0 (${aiName}) 指令速查`,
            `默认模型组：${defaultModelDisplay}（前缀 f=Flash / p=Pro / u=Ultra）`,
            '',
            '【智能对话】',
            `#${chatCmd} / #f${chatCmd} / #p${chatCmd} / #u${chatCmd} [内容] - 对话（支持图片/引用/合并转发）`,
            `#s${chatCmd} / #fs${chatCmd} / #ps${chatCmd} / #us${chatCmd} [内容] - 单次对话（不记历史）`,
            `#${chatCmd}v / #${chatCmd}n / #${chatCmd}w [内容] - 临时开启图文转述 / 联网搜索 / 网页抓取（可组合）`,
            `#${chatCmd}任务状态 / #${chatCmd}继续刚才任务 / #${chatCmd}取消任务 - Agent 任务续接与取消`,
            `#导出${aiName}记忆 [YYYY-MM-DD] - 导出个人对话记忆`,
            '',
            '【创意作图】',
            `#${drawCmd} / #f${drawCmd} / #p${drawCmd} / #u${drawCmd} [描述] - 自定义作图（支持垫图与 @头像）`,
            '#画图预设列表 - 查看可用预设（如 #手办化，可加 f/p/u 前缀）',
            '',
            '【记忆与绑定】',
            '#ai记忆列表 - 查看记忆存档目录',
            '#ai读取记忆 / #ai读取全量总结 / #ai读取增量总结 [YYYY-MM-DD] - 读取记忆存档',
            '#ai增量总结 [YYYY-MM-DD] / #ai批量增量总结 / #ai全量总结 - 生成记忆总结（可加 f/p/u 前缀）',
            '#an0绑定 [绑定码] - 绑定移动端账号同步记忆（私聊）',
            '#ai官方申请绑定 [QQ号] / #ai官方绑定码 / #ai官方绑定 [绑定码] / #ai官方解绑 - 官方 Bot 记忆绑定（私聊）'
        ].join('\n')
    ]

    if (isMaster) {
        sections.push([
            '【主人管理】',
            '#ai状态 / #ai模型列表 / #ai模型测试 [模型] / #ai启用|禁用 [模型] - 状态与模型管理',
            '#ai权限列表 / #ai权限模式 whitelist|blacklist - 查看或切换黑白名单模式',
            '#ai权限添加|删除 白名单群|黑名单群 [群ID] - 群权限管理（群内省略群ID取当前群）',
            '#ai权限添加|删除 白名单用户|黑名单用户 [@用户/回复/用户ID] - 用户权限管理',
            '#ai信任群列表 / #ai信任群添加|删除 [群ID] - 信任群管理（群内省略群ID取当前群）',
            '#ai开启|关闭 畅聊|群管理|代发|退群|内容审核|管理员审核豁免|思考提示|画图审图 - 功能开关',
            '#ai审核状态 / #ai向量状态|迁移|继续|暂停|重建|强制重建 - 审核与向量库管理',
            '#画图预设列表pro / #画图预设重载 / #画图预设添加|删除 / #添加|删除预设别名 - 预设管理',
            '#ai移动端状态|管理员列表|管理员移除|绑定码|绑定状态|解绑|找回码|重置接入码 - 移动端管理',
            '#ai官方绑定申请列表 / #ai官方批准绑定 / #ai官方拒绝绑定 / #ai官方解绑QQ - 官 Bot 绑定审批',
            `#导出${aiName}全部记忆 [YYYY-MM-DD] / #ai插件更新 / #ai插件强制更新 - 全量导出与更新`
        ].join('\n'))
    }

    sections.push(`详细文档与完整说明：${AN0_COMMANDS_DOC_URL}`)
    return sections.join('\n\n')
}

export class HelpHandler extends plugin {
    constructor() {
        super({
            name: '[AI插件]AI帮助',
            dsc: '显示AI插件帮助信息',
            event: 'message',
            priority: 1148,
            rule: [
                { reg: /^#(?:ai|an0)帮助$/i, fnc: 'showHelp' },
            ]
        })
    }

    async showHelp(e) {
        const helpText = buildHelpText({
            aiName: Config.AI_NAME,
            chatCmd: Config.CHAT_COMMAND,
            drawCmd: Config.DRAW_COMMAND,
            defaultModelDisplay: resolveModelDisplay(resolveModelGroup('', Config.DEFAULT_MODEL_GROUP)),
            isMaster: e?.isMaster === true
        })
        await e.reply(helpText, false)
        return true
    }
}
