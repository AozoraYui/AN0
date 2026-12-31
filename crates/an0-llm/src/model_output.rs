use std::sync::LazyLock;

use regex::Regex;

const INTERNAL_TAGS: &[&str] = &["think", "analysis", "reasoning"];

static FINAL_SECTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:#{1,6}\s*)?(?:\*\*)?(?:final(?:\s+answer|\s+response)?|answer|最终答案|最终回复|答复|结论)(?:\*\*)?(?:\s*[：:])?(?:\*\*)?\s*",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static INTERNAL_SECTION_HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:#{1,6}\s*)?(?:\*\*)?(?:thinking|analysis|reasoning|思考过程|思维过程|推理过程|分析过程|内部思考|内部推理)(?:\*\*)?(?:\s*[：:])?(?:\*\*)?\s*$",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static INTERNAL_SECTION_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:#{1,6}\s*)?(?:\*\*)?(?:thinking|analysis|reasoning|思考过程|思维过程|推理过程|分析过程|内部思考|内部推理)(?:(?:\*\*)?\s*[：:](?:\*\*)?|\*\*)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static INTERNAL_FENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^`{3}(?:thinking|analysis|reasoning)\s*$")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static FENCE_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ {0,3}(`{3,}|~{3,})(.*)$").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static FENCE_CLOSE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ {0,3}(`{3,}|~{3,})[ \t]*$").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static INTERNAL_FENCE_LANG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:thinking|analysis|reasoning)\s*$")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static PLAN_HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:#{1,6}\s*)?(?:【\s*)?(?:工具规划|工具调用规划|行动计划|执行计划|下一步计划)(?:\s*】)?\s*[：:]?\s*",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static PLAN_FUTURE_ACTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:我(?:将|会|需要|先|接下来)|下一步(?:我)?(?:会|将|需要)|需要先)(?:去|先)?(?:查看|读取|打开|搜索|查询|检查|调用|执行|运行|使用)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static PLAN_RESULT_EVIDENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:结果|显示|内容是|查到|读取到|工具返回|命令输出|因此|所以|结论)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static XML_TOOL_PROTOCOL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<function_calls\b[\s\S]*?<invoke\b[\s\S]*?<tool_name\b[\s\S]*?</function_calls>")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static XML_PROTOCOL_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<function_calls\b[\s\S]*?</function_calls>")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static JSON_TOOL_PROTOCOL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)["']tool_calls["']\s*:\s*\[[\s\S]*?["'](?:function|name|arguments)["']\s*:"#)
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static JSON_PROTOCOL_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)\{[\s\S]*?["']tool_calls["'][\s\S]*?\}"#)
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DSML_TOOL_PROTOCOL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<\s*\|\s*dsml\s*\|\s*(?:function_calls|calls)\s*>[\s\S]*?<\s*\|\s*dsml\s*\|\s*invoke\b")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DSML_SECOND_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<\s*\|\s*dsml\s*\|\s*(?:parameter|/invoke|/function_calls|/calls)\b")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static PROTOCOL_START_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)^(?:```(?:xml|json|text)?\s*)?(?:<function_calls\b|\{\s*["']tool_calls["']|<\s*\|\s*dsml\s*\|\s*(?:function_calls|calls)\s*>)"#,
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static MALFORMED_ANALYSIS_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*\[\s*::").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static INTERNAL_ANALYSIS_OPENING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\s*(?:(?:part|section)\s+\d+\s*[:—-]\s*)?(?:\d+[.)]\s*)?(?:let me think\b|let(?:'s| us) think\b|let(?:'s| us) analyze\b|we need to (?:analyze|inspect|review|examine|look at)\b|i need to (?:analyze|inspect|review|examine|look at)\b|first,? (?:we|i) (?:need to |should )?(?:analyze|inspect|review|examine|look at)\b|look closely at\b|carefully inspect\b|我(?:们)?(?:需要|应该|先)分析|我(?:们)?(?:需要|应该|先)检查|先来分析|首先(?:需要|应该|先)?(?:检查|分析|观察))",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static INTERNAL_ANALYSIS_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\s*(?:here(?:'s| is) (?:my )?(?:chain[- ]of[- ]thought|internal analysis|private reasoning|scratchpad)|(?:chain[- ]of[- ]thought|internal analysis|private reasoning|scratchpad)\s*[:：]|(?:思维链|内部推理|内部思考|逐步推理|推理草稿)(?:\s*[:：]|$))",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static SELF_DIRECTED_PLANNING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\b(?:we|i) (?:need to|should|will now|must)\b|\b(?:step|part)\s*\d+\b|\bfirst[,.:])")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static TASK_ANALYSIS_CONTEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\b(?:images?|screenshots?|chat history|conversation|user(?:'s)? request|the prompt|the task)\b|图片|截图|对话历史|聊天记录|用户(?:的)?(?:请求|问题)|任务)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DIRECT_CLAIM_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"(?:我|机器人|诺亚|本插件|插件|系统)(?:已经|已|刚刚|刚才)(?:为你|帮你)?(?:完成|执行|运行|调用|查看|读取|检查|搜索|查询|安装|补全|补齐|修复|编译|构建|部署|发送|上传|下载|保存|修改|调整|设置|切换|开启|关闭|重启|停止)")
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
        Regex::new(r"(?:我|机器人|诺亚|本插件|插件|系统)(?:正在|现在开始|马上开始)(?:为你|帮你)?(?:执行|运行|调用|修改|调整|设置|切换|开启|关闭|重启|停止)")
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
        Regex::new(r"我(?:为你|帮你)?(?:完成|执行|运行|调用|查看|读取|检查|搜索|查询|安装|补全|补齐|修复|编译|构建|部署|发送|上传|下载|保存|修改|调整|设置|切换|开启|关闭|重启|停止)")
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
    ]
});

static DIRECT_NEGATION_OR_HYPOTHETICAL_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:没有|尚未|还没|未|没|不能|无法|不会|不要|别|并非|不是|如果|假如|若|要是|假设|除非|需要|可以|能|会|将|准备|打算|建议|想|来|帮着)$")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DIRECT_COMPLETED_MARKER_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:已经|已|刚刚|刚才|正在|现在开始|马上开始)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DIRECT_SOFT_REVIEW_VERB_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:查看|检查|调整|修改|梳理|核对)$")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DIRECT_PLAN_REVIEW_OBJECT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:了一下|了一遍|了下|了|过|完|几个|几处|一下)?(?:你(?:的|发(?:来)?的|写(?:好)?的|列(?:出)?的|设想(?:中)?的|给出(?:的)?)?)?(?:(?:这|那|该|上面|上述)(?:套|份|个|些|几步|几条|\s*\d+\s*[个步条项点])?)?(?:刷机|升级|更新|安装|操作|整个|整套)?(?:流程|步骤|方案|思路|计划|顺序|细节|写法|文案|草稿|内容|建议|清单|列表|要点|段落|排版|措辞|结构|逻辑|语句|说明|笔记|规划)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DIRECT_TEMPORAL_CLAUSE_AFTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:的?时候|时|前|之前|后|之后)").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static SOFT_REVIEW_CASUAL_AFTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:一下|看看|看下|看一看|一个|一份)").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static GENERIC_ACTION_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"(?:操作|命令|指令|任务|依赖|模块|编译|构建|部署|文件|消息|配置|图片|照片|媒体|难度|状态)(?:已经|已)(?:成功)?(?:完成|执行|运行|安装|补全|补齐|修复|编译|构建|部署|发送|上传|下载|保存|修改|调整|设置|切换|开启|关闭|重启|停止)")
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
        Regex::new(r"(?:已|已经)(?:成功)?(?:切换到|运行了|执行了|读取了|查看了|搜索了|安装了|补全了|修复了|编译了|发送了|上传了|下载了|保存了|修改了|调整了|设置了|开启了|关闭了|重启了|停止了)")
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
        Regex::new(r"(?:图片|照片|媒体)[^，。！？；;\n]{0,12}(?:已经|已)(?:成功)?(?:保存|下载)")
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
    ]
});

static SUCCESS_CONCLUSION_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"(?:均已成功|已经修复好|已修复好|已经处理好|已处理好|执行成功|安装成功|编译成功|构建成功|部署成功|发送成功|上传成功|任务完成)")
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
        Regex::new(r"(?:刷机|升级|更新|安装|部署|编译|构建|修复|任务|操作|问题|流程|传输)[^，。！？；;\n]{0,16}(?:成功完成|已完成|成功|完毕|结束)")
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
        Regex::new(r"(?:(?:已经|已)(?:成功)?(?:将|把)?[^，。！？；;\n]{0,18}(?:修改|调整|设置|切换|开启|关闭|重启|停止)(?:为|成|到|完成|成功|好了|完毕)|(?:当前|现在)[^，。！？；;\n]{0,18}成功(?:修改|调整|设置|切换|开启|关闭|重启|停止)(?:为|成|到|完成|成功|好了|完毕))")
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
    ]
});

static GENERIC_ATTRIBUTIVE_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:的|好(?:的)?|完(?:的)?|过(?:的)?|后(?:的)?|前(?:的)?)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static GENERIC_OBJECT_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:把(?:所有|全部)?|将(?:所有|全部)?|把这些|将这些|所有|全部|那些|这些|原本|原来|之前|此前|旧的)$")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static CONDITIONAL_OR_GUIDE_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[，,、\s])(?:如果|假如|若|要是|一旦|当|等|等到|等待|待|直到|只有|只要|除非|确认|确保|保证|检查|判断|看(?:一看|一下)?|假设|前提是?|哪怕|即使|在[^，。！？；;\n]{0,12}(?:时|前|之前|后|之后)|建议|可以|应该|需要|记得|务必|不要|别|避免|防止|以防|万一|为了|用来|用于|目标是|打算|准备|计划|设想)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static UNCERTAINTY_OR_NEGATION_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:是否|能否|可否|有没有|还没|尚未|未|没有|并非|不是|不代表|不能说明|不能判断|无法判断|暂不能|不确定|不一定|未必|难以确认|无法确认)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static WISH_OR_PROSPECT_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:祝你|祝这次|预祝|祝愿|希望|愿你|期待|保佑|应该能|就能|就可以|就能顺利|可以顺利|顺利|一定会|万无一失)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static VISUAL_EVIDENCE_SENTENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:从截图看|截图(?:显示|里|中)|从图(?:中|里|上)?看|图(?:片|中|里)(?:显示|可见|能看到)|终端(?:里|中)?(?:显示|可见))",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DEVICE_SLOT_OR_MODE_CONTEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:槽位|slot\b|_[ab]\b|[ab]\s*槽|fastboot|bootloader|recovery|sideload|android|澎湃|hyperos)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DEVICE_SLOT_OR_MODE_AFTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:到)?\s*(?:新|旧|非活动|活动|目标|另一个|对应|[ab])?\s*(?:的)?(?:槽位|槽|slot\b|_[ab]\b|fastboot|bootloader|recovery|sideload|模式|桌面|系统)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static STRONG_SUCCESS_DECLARATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:均已成功|已经修复好|已修复好|已经处理好|已处理好|任务完成|(?:已经|已)成功(?:将|把)?)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static TEMPORAL_AFTER_CONDITION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:后|之后|以后|前|之前|时|的时候|再|才能|才|的话)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static PROFILE_CONTRAST_SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:但是|不过|然而|可是|但|却|只是)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static PROFILE_HONEST_NEGATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:尚未|还没|还没有|暂未|未能|未曾|并未|并没有|没有|没能|无法|不能|不会|不会自动|暂不|暂无|还未|没成功|尚未成功)[^。！？!?；;\n]{0,24}(?:执行|调用|写入|写进|更新|修改|修正|纠正|同步|保存|归档|记录|记住|记入|生效|落库)|(?:只|仅)在(?:当前)?(?:对话|回复|本次聊天)(?:里|中)(?:记住|记着|参考)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static PROFILE_CONDITIONAL_OFFER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:(?:如果|若|要是|假如|如)(?:你)?(?:发现|觉得|看到|以后|后续|还有|有|需要|想|想要|想让)|(?:随时|尽管|直接|可以|再|欢迎)(?:告诉我|跟我说|和我说|发给我|说一声|补充|指出)|(?:需要|想|想要|打算|准备)(?:补充|修改|更新|修正|调整|增删|改动|变动|更正)(?:的话|时|可以|就|请)?|(?:有|发现)(?:哪里|什么|任何)?(?:不对|过时|过期|变动|漏掉|遗漏|出入|需要(?:改|调整|补充|更新|修正|增删))|(?:告诉我|跟我说|说一声)[^。！？!?；;\n]{0,16}(?:我(?:就|再|会|可以|来)?(?:帮你|替你|为你)?|帮你|替你|为你)?(?:更新|修改|修正|纠正|记录|写入|同步|保存|补充|调整))",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static PROFILE_STATIC_STATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:目前|当前|现有|原本|先前|之前|此前|现在|系统里|数据库里|这份|以下是|以下为|下面(?:是|为)|你(?:目前|当前|现有)?的)[^。！？!?；;\n]{0,24}(?:已|已经)?(?:记录|保存|归档|存有|存在|收录)[^。！？!?；;\n]{0,24}(?:个人档案|用户档案|用户画像|个人画像|长期档案|档案|画像|长期记忆)|(?:个人档案|用户档案|用户画像|个人画像|长期档案|档案|画像|长期记忆)(?:里|中|内|当前|目前)?(?:目前|当前|现有|原本|先前|之前|此前)?(?:已经|已)?(?:记录|保存|归档|存有|收录)(?:着|了|的|有)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static PROFILE_FRESH_WRITE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:刚刚|刚才|这就|马上|立刻|现在就|替你|帮你|为你|我(?:已经|已|刚|刚刚|刚才)|更新完毕|修正完毕|修改完毕|改好|纠正更新后|修正更新后|修改更新后)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static PROFILE_STRONG_CLAIM_RULES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    vec![
        (
            "profileImmediateUpdate",
            Regex::new(
                r"(?:这就|马上|立刻|现在就|正在|先帮你|先替你|先为你)[^。！？!?；;\n]{0,24}(?:(?:帮你|替你|为你|给你)[^。！？!?；;\n]{0,16})?(?:(?:把|将|在)[^。！？!?；;\n]{0,28})?(?:写入|写进|记入|记下|补充进|补充到|写到|存进|存到|同步到|保存到|归档到|加入到|更新到|修改到|修正到|纠正到|更新|修改|修正|纠正|补全|改好|更新完毕|修正完毕|修改完毕)[^。！？!?；;\n]{0,32}(?:个人档案|用户档案|用户画像|个人画像|长期档案|档案|画像|长期记忆)|(?:这就|马上|立刻|现在就|正在|先帮你|先替你|先为你)[^。！？!?；;\n]{0,24}(?:在|把|将)[^。！？!?；;\n]{0,28}(?:个人档案|用户档案|用户画像|个人画像|长期档案|档案|画像|长期记忆)[^。！？!?；;\n]{0,20}(?:记住|记录|记下|记入|写入|写进|同步|加入|保存|归档|更新|修改|修正|纠正|补全|改好|更新完毕|修正完毕|修改完毕)",
            )
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
        ),
        (
            "profileCompletedWrite",
            Regex::new(
                r"(?:已经|已|刚刚|刚才|成功)(?:为|帮|替|给)?(?:你)?[^。！？!?；;\n]{0,20}(?:(?:把|将)[^。！？!?；;\n]{0,28})?(?:写入|写进|记入|写到|存进|存到|补充进|补充到|同步到|保存到|归档到|更新到|修改到|修正到|纠正到|更新|修改|修正|纠正|补全|改好|更新完毕|修正完毕|修改完毕)[^。！？!?；;\n]{0,32}(?:个人档案|用户档案|用户画像|个人画像|长期档案|档案|画像|长期记忆)|(?:已经|已|刚刚|刚才|成功)(?:为|帮|替|给)?(?:你)?[^。！？!?；;\n]{0,20}(?:在|把|将)[^。！？!?；;\n]{0,28}(?:个人档案|用户档案|用户画像|个人画像|长期档案|档案|画像|长期记忆)[^。！？!?；;\n]{0,20}(?:记住|记录|记下|记入|写入|写进|同步|加入|保存|归档|更新|修改|修正|纠正|补全|改好|更新完毕|修正完毕|修改完毕)",
            )
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
        ),
        (
            "profileSubjectUpdated",
            Regex::new(
                r"(?:个人档案|用户档案|用户画像|个人画像|长期档案|档案|画像|长期记忆)(?:里|中|内|内容|记录)?[^。！？!?；;\n]{0,16}(?:刚刚|刚才|成功|这就|马上|立刻)(?:被)?(?:同步|更新|修改|修正|纠正|写入|写进|保存|归档|补全|改好)|(?:个人档案|用户档案|用户画像|个人画像|长期档案|档案|画像|长期记忆)(?:里|中|内|内容|记录)?[^。！？!?；;\n]{0,12}(?:已经|已)(?:被)?(?:替你|帮你|为你)?(?:同步更新|更新完毕|修正完毕|修改完毕|纠正|修正|改好|写入完成|同步完成)",
            )
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
        ),
        (
            "profileUpdatedSnapshot",
            Regex::new(
                r"(?:纠正|修正|修改|刚刚|刚才|最新)更新后的(?:最新)?(?:版本)?(?:个人档案|用户档案|用户画像|个人画像|长期档案|档案|画像|长期记忆)",
            )
            .unwrap_or_else(|e| unreachable!("valid regex: {e}")),
        ),
    ]
});

static PROFILE_LOOSE_CLAIM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:已经|已|刚刚|刚才|成功|这就|马上|立刻|现在就|我会|我将)[^。！？!?；;\n]{0,24}(?:记住|记录|记下|写入|写进|同步|加入|保存|归档|更新|修改|修正|纠正)[^。！？!?；;\n]{0,48}(?:个人档案|用户档案|用户画像|个人画像|档案|画像|长期记忆)|(?:个人档案|用户档案|用户画像|个人画像|档案|画像|长期记忆)[^。！？!?；;\n]{0,24}(?:已|已经|刚刚|刚才|成功)?(?:更新|修改|修正|纠正|写入|写进|同步|保存|归档)|(?:这条|生日|偏好|信息)[^。！？!?；;\n]{0,24}(?:已经|已|刚刚|刚才|成功)?(?:记住|记录|写入|同步|归档|保存)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

#[derive(Debug, Clone, Default)]
pub struct OutputAuditOptions {
    pub preserve_markdown: bool,
    pub has_actual_tool_results: bool,
    pub has_task_completion_evidence: Option<bool>,
    pub has_visual_evidence: bool,
    pub has_successful_profile_update: bool,
    pub should_audit_profile_update: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutputAuditReport {
    pub flagged: bool,
    pub rule: Option<&'static str>,
    pub snippet: String,
}

fn strip_internal_tags(text: &str) -> String {
    let mut result = text.to_string();
    for tag in INTERNAL_TAGS {
        let complete = Regex::new(&format!(r"(?is)<{tag}\b[^>]*>[\s\S]*?</{tag}>"))
            .unwrap_or_else(|e| unreachable!("valid tag regex: {e}"));
        let unclosed = Regex::new(&format!(r"(?is)<{tag}\b[^>]*>[\s\S]*$"))
            .unwrap_or_else(|e| unreachable!("valid tag regex: {e}"));
        result = complete.replace_all(&result, "").into_owned();
        result = unclosed.replace_all(&result, "").into_owned();
    }
    result
}

fn trim_boundary_blank_lines(value: &str) -> String {
    let mut lines: Vec<&str> = value.split('\n').collect();
    while lines.first().is_some_and(|l| l.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn strip_internal_sections(text: &str, preserve_markdown: bool) -> String {
    let mut lines: Vec<&str> = text.split('\n').collect();
    let Some(first_content) = lines.iter().position(|l| !l.trim().is_empty()) else {
        return String::new();
    };

    if !preserve_markdown && lines[first_content].trim().starts_with('>') {
        let mut idx = first_content;
        while idx < lines.len() && (lines[idx].trim().is_empty() || lines[idx].trim().starts_with('>')) {
            idx += 1;
        }
        lines.drain(first_content..idx);
    }

    let mut output: Vec<String> = Vec::new();
    let mut in_internal_section = false;
    let mut in_internal_fence: Option<(char, usize)> = None;
    let mut strip_next_final_label = false;
    let mut content_fence: Option<(char, usize)> = None;

    for line in lines {
        let trimmed = line.trim();

        if preserve_markdown && !in_internal_section && in_internal_fence.is_none() {
            if let Some((fch, flen)) = content_fence {
                output.push(line.to_string());
                if let Some(cap) = FENCE_CLOSE_RE.captures(line) {
                    let marker = &cap[1];
                    if marker.starts_with(fch) && marker.len() >= flen {
                        content_fence = None;
                    }
                }
                continue;
            }
            if let Some(cap) = FENCE_OPEN_RE.captures(line) {
                let marker = &cap[1];
                let info = cap[2].trim();
                let ch = marker.chars().next().unwrap_or('`');
                if INTERNAL_FENCE_LANG_RE.is_match(info) {
                    in_internal_fence = Some((ch, marker.len()));
                } else {
                    content_fence = Some((ch, marker.len()));
                    output.push(line.to_string());
                }
                continue;
            }
        }

        if let Some((fch, flen)) = in_internal_fence {
            let closes = if preserve_markdown {
                FENCE_CLOSE_RE.captures(line).is_some_and(|cap| {
                    let m = &cap[1];
                    m.starts_with(fch) && m.len() >= flen
                })
            } else {
                trimmed == "```"
            };
            if closes {
                in_internal_fence = None;
                strip_next_final_label = true;
            }
            continue;
        }

        if strip_next_final_label && !trimmed.is_empty() {
            strip_next_final_label = false;
            if FINAL_SECTION_RE.is_match(trimmed) {
                let final_line = FINAL_SECTION_RE.replace(line, "").into_owned();
                if !final_line.is_empty() {
                    output.push(final_line);
                }
                continue;
            }
        }

        if !in_internal_section && INTERNAL_FENCE_RE.is_match(trimmed) {
            in_internal_fence = Some(('`', 3));
            continue;
        }

        if in_internal_section {
            if !FINAL_SECTION_RE.is_match(trimmed) {
                continue;
            }
            in_internal_section = false;
            let final_line = FINAL_SECTION_RE.replace(line, "").into_owned();
            if !final_line.is_empty() {
                output.push(final_line);
            }
            continue;
        }

        if INTERNAL_SECTION_HEADING_RE.is_match(trimmed) || INTERNAL_SECTION_PREFIX_RE.is_match(trimmed) {
            in_internal_section = true;
            continue;
        }

        output.push(line.to_string());
    }

    let joined = output.join("\n");
    if preserve_markdown {
        joined
    } else {
        joined.trim().to_string()
    }
}

pub fn sanitize_model_output(text: &str, preserve_markdown: bool) -> String {
    let initial = if preserve_markdown {
        trim_boundary_blank_lines(text)
    } else {
        text.trim().to_string()
    };
    if initial.trim().is_empty() {
        return String::new();
    }
    let without_tags = strip_internal_tags(&initial);
    let result = strip_internal_sections(&without_tags, preserve_markdown);
    if result.trim().is_empty() {
        return String::new();
    }
    if preserve_markdown {
        trim_boundary_blank_lines(&result)
    } else {
        result.trim().to_string()
    }
}

pub fn sanitize_plain_text_output(text: &str) -> String {
    let mut s = sanitize_model_output(text, false);
    for (pat, rep) in [
        (r"```[^\n]*\n?", ""),
        (r"(?m)^\s{0,3}#{1,6}\s*", ""),
        (r"(?m)^\s*>\s?", ""),
        (r"(?m)^\s*[-+*]\s+", "• "),
        (r"\*\*([^*\n]+)\*\*", "$1"),
        (r"__([^_\n]+)__", "$1"),
        (r"\*([^*\n]+)\*", "$1"),
        (r"_([^_\n]+)_", "$1"),
        (r"`([^`\n]+)`", "$1"),
        (r"\[([^\]\n]+)\]\(([^)\n]+)\)", "$1（$2）"),
        (r"(?m)[ \t]+$", ""),
        (r"\n{3,}", "\n\n"),
    ] {
        let re = Regex::new(pat).unwrap_or_else(|e| unreachable!("valid regex: {e}"));
        s = re.replace_all(&s, rep).into_owned();
    }
    s.trim().to_string()
}

pub fn is_plan_only_response(text: &str) -> bool {
    let value = text.trim();
    if value.is_empty() {
        return false;
    }
    if PLAN_HEADING_RE.is_match(value) {
        return true;
    }
    let compact: String = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let prefix: String = compact.chars().take(600).collect();
    PLAN_FUTURE_ACTION_RE.is_match(&prefix) && !PLAN_RESULT_EVIDENCE_RE.is_match(&prefix)
}

pub fn has_leaked_tool_call_protocol(text: &str, allow_discussion: bool) -> bool {
    let value = text.trim();
    if value.is_empty() || allow_discussion {
        return false;
    }
    let xml = XML_TOOL_PROTOCOL_RE.is_match(value);
    let json = JSON_TOOL_PROTOCOL_RE.is_match(value);
    let normalized_dsml = value.replace('＜', "<").replace('＞', ">").replace('｜', "|");
    let dsml = DSML_TOOL_PROTOCOL_RE.is_match(&normalized_dsml)
        && DSML_SECOND_MARKER_RE.is_match(&normalized_dsml);
    if !xml && !json && !dsml {
        return false;
    }

    let protocol_start =
        PROTOCOL_START_RE.is_match(value) || PROTOCOL_START_RE.is_match(&normalized_dsml);
    let protocol_len = if xml {
        XML_PROTOCOL_BLOCK_RE.find(value).map_or(0, |m| m.as_str().len())
    } else if json {
        JSON_PROTOCOL_BLOCK_RE.find(value).map_or(0, |m| m.as_str().len())
    } else {
        0
    };
    let mostly_protocol = (protocol_len > 0 && (protocol_len as f64 / value.len() as f64) >= 0.7) || dsml;
    protocol_start || mostly_protocol
}

pub fn has_leaked_internal_analysis(text: &str) -> bool {
    let value = text.trim();
    if value.is_empty() {
        return false;
    }
    if MALFORMED_ANALYSIS_PREFIX_RE.is_match(value) || INTERNAL_ANALYSIS_MARKER_RE.is_match(value) {
        return true;
    }
    let opening: String = value.chars().take(1200).collect();
    if !INTERNAL_ANALYSIS_OPENING_RE.is_match(&opening) {
        return false;
    }
    SELF_DIRECTED_PLANNING_RE.is_match(&opening) && TASK_ANALYSIS_CONTEXT_RE.is_match(&opening)
}

fn strip_fenced_code_blocks(text: &str) -> String {
    let mut out = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for line in text.split('\n') {
        if let Some((fch, flen)) = fence {
            if let Some(cap) = FENCE_CLOSE_RE.captures(line) {
                let m = &cap[1];
                if m.starts_with(fch) && m.len() >= flen {
                    fence = None;
                }
            }
            continue;
        }
        if let Some(cap) = FENCE_OPEN_RE.captures(line) {
            let m = &cap[1];
            let ch = m.chars().next().unwrap_or('`');
            fence = Some((ch, m.len()));
            out.push("");
            continue;
        }
        out.push(line);
    }
    out.join("\n")
}

fn is_clause_boundary(ch: char) -> bool {
    matches!(ch, '，' | ',' | '、' | '。' | '！' | '？' | '!' | '?' | '；' | ';' | '\n')
}

fn is_sentence_boundary(ch: char) -> bool {
    matches!(ch, '。' | '！' | '？' | '!' | '?' | '；' | ';' | '\n')
}

struct ContextWindow<'a> {
    clause_before: &'a str,
    sentence_before: &'a str,
    sentence: &'a str,
    after: &'a str,
}

fn context_window(text: &str, start: usize, end: usize) -> ContextWindow<'_> {
    let mut clause_start = start;
    for (idx, ch) in text[..start].char_indices().rev() {
        if is_clause_boundary(ch) {
            clause_start = idx + ch.len_utf8();
            break;
        }
        clause_start = idx;
    }
    let mut sent_start = start;
    for (idx, ch) in text[..start].char_indices().rev() {
        if is_sentence_boundary(ch) {
            sent_start = idx + ch.len_utf8();
            break;
        }
        sent_start = idx;
    }
    let mut sent_end = text.len();
    for (rel, ch) in text[end..].char_indices() {
        if is_sentence_boundary(ch) {
            sent_end = end + rel;
            break;
        }
    }
    let after_end = text[end..]
        .char_indices()
        .nth(40)
        .map_or(text.len(), |(rel, _)| end + rel);
    ContextWindow {
        clause_before: &text[clause_start..start],
        sentence_before: &text[sent_start..start],
        sentence: &text[sent_start..sent_end],
        after: &text[end..after_end],
    }
}

fn sanitize_snippet(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect()
}

fn is_generic_attributive_after(trimmed_after: &str) -> bool {
    if trimmed_after.starts_with('的') {
        return true;
    }
    if let Some(m) = GENERIC_ATTRIBUTIVE_PREFIX_RE.find(trimmed_after) {
        let rest = &trimmed_after[m.end()..];
        if let Some(next_ch) = rest.chars().next() {
            return !is_clause_boundary(next_ch);
        }
    }
    false
}

pub fn inspect_unsupported_tool_result_claim(
    text: &str,
    opts: &OutputAuditOptions,
) -> OutputAuditReport {
    let sanitized = sanitize_model_output(text, opts.preserve_markdown);
    if sanitized.is_empty() {
        return OutputAuditReport::default();
    }
    let auditable = strip_fenced_code_blocks(&sanitized);
    if auditable.trim().is_empty() {
        return OutputAuditReport::default();
    }

    if !opts.has_actual_tool_results {
        // 1. Direct execution claims
        for pat in DIRECT_CLAIM_PATTERNS.iter() {
            for m in pat.find_iter(&auditable) {
                let phrase = m.as_str();
                let win = context_window(&auditable, m.start(), m.end());
                let before = win.clause_before.trim();
                let after = win.after.trim();
                if DIRECT_NEGATION_OR_HYPOTHETICAL_PREFIX_RE.is_match(before) {
                    continue;
                }
                if DIRECT_SOFT_REVIEW_VERB_RE.is_match(phrase) && DIRECT_PLAN_REVIEW_OBJECT_RE.is_match(after) {
                    continue;
                }
                if phrase.starts_with("系统")
                    && (DEVICE_SLOT_OR_MODE_AFTER_RE.is_match(after)
                        || DEVICE_SLOT_OR_MODE_CONTEXT_RE.is_match(after))
                {
                    continue;
                }
                if !DIRECT_COMPLETED_MARKER_PREFIX_RE.is_match(phrase) {
                    if DIRECT_TEMPORAL_CLAUSE_AFTER_RE.is_match(after) {
                        continue;
                    }
                    if DIRECT_SOFT_REVIEW_VERB_RE.is_match(phrase) && SOFT_REVIEW_CASUAL_AFTER_RE.is_match(after) {
                        continue;
                    }
                }
                return OutputAuditReport {
                    flagged: true,
                    rule: Some("directExecutionClaim"),
                    snippet: sanitize_snippet(phrase),
                };
            }
        }

        // 2. Generic action claims
        for (idx, pat) in GENERIC_ACTION_PATTERNS.iter().enumerate() {
            for m in pat.find_iter(&auditable) {
                let phrase = m.as_str();
                let win = context_window(&auditable, m.start(), m.end());
                let before = win.clause_before.trim();
                let after = win.after.trim();
                if idx == 1 && (before.ends_with("是否") || before.ends_with("能否") || before.ends_with("可否")) {
                    continue;
                }
                if is_generic_attributive_after(after)
                    || GENERIC_OBJECT_PREFIX_RE.is_match(before)
                    || UNCERTAINTY_OR_NEGATION_PREFIX_RE.is_match(before)
                    || CONDITIONAL_OR_GUIDE_PREFIX_RE.is_match(before)
                {
                    continue;
                }
                if opts.has_visual_evidence && VISUAL_EVIDENCE_SENTENCE_RE.is_match(win.sentence) {
                    continue;
                }
                if (phrase.ends_with("查看")
                    || phrase.ends_with("查看了")
                    || phrase.ends_with("检查")
                    || phrase.ends_with("检查了")
                    || phrase.ends_with("调整")
                    || phrase.ends_with("调整了")
                    || phrase.ends_with("修改")
                    || phrase.ends_with("修改了"))
                    && DIRECT_PLAN_REVIEW_OBJECT_RE.is_match(after)
                {
                    continue;
                }
                if phrase.ends_with("切换到")
                    && (DEVICE_SLOT_OR_MODE_AFTER_RE.is_match(after)
                        || DEVICE_SLOT_OR_MODE_CONTEXT_RE.is_match(phrase))
                {
                    continue;
                }
                return OutputAuditReport {
                    flagged: true,
                    rule: Some("genericActionClaim"),
                    snippet: sanitize_snippet(phrase),
                };
            }
        }

        // 3. Success conclusions
        if let Some(rep) = find_success_conclusion(&auditable) {
            return rep;
        }
        return OutputAuditReport::default();
    }

    if opts.has_task_completion_evidence == Some(false)
        && let Some(rep) = find_success_conclusion(&auditable)
    {
        return rep;
    }

    OutputAuditReport::default()
}

fn find_success_conclusion(auditable: &str) -> Option<OutputAuditReport> {
    for pat in SUCCESS_CONCLUSION_PATTERNS.iter() {
        for m in pat.find_iter(auditable) {
            let phrase = m.as_str();
            let win = context_window(auditable, m.start(), m.end());
            let before = win.clause_before.trim();
            let sent_before = win.sentence_before.trim();
            let after = win.after.trim();
            if after.starts_with('的')
                || UNCERTAINTY_OR_NEGATION_PREFIX_RE.is_match(before)
                || WISH_OR_PROSPECT_PREFIX_RE.is_match(before)
                || WISH_OR_PROSPECT_PREFIX_RE.is_match(sent_before)
                || CONDITIONAL_OR_GUIDE_PREFIX_RE.is_match(before)
            {
                continue;
            }
            if !STRONG_SUCCESS_DECLARATION_RE.is_match(phrase) && TEMPORAL_AFTER_CONDITION_RE.is_match(after) {
                continue;
            }
            if phrase.ends_with("切换到")
                && (DEVICE_SLOT_OR_MODE_AFTER_RE.is_match(after)
                    || DEVICE_SLOT_OR_MODE_CONTEXT_RE.is_match(phrase))
            {
                continue;
            }
            return Some(OutputAuditReport {
                flagged: true,
                rule: Some("successConclusion"),
                snippet: sanitize_snippet(phrase),
            });
        }
    }
    None
}

pub fn inspect_unsupported_user_profile_claim(
    text: &str,
    opts: &OutputAuditOptions,
) -> OutputAuditReport {
    if opts.has_successful_profile_update {
        return OutputAuditReport::default();
    }
    let sanitized = sanitize_model_output(text, opts.preserve_markdown);
    if sanitized.is_empty() {
        return OutputAuditReport::default();
    }
    let auditable = strip_fenced_code_blocks(&sanitized);
    if auditable.trim().is_empty() {
        return OutputAuditReport::default();
    }

    for sentence in auditable.split(['。', '！', '？', '!', '?', '；', ';', '\n']) {
        let sentence = sentence.trim();
        if sentence.is_empty() {
            continue;
        }
        let is_conditional = PROFILE_CONDITIONAL_OFFER_RE.is_match(sentence);
        for (idx, seg) in PROFILE_CONTRAST_SPLIT_RE.split(sentence).enumerate() {
            let seg = seg.trim();
            if seg.is_empty()
                || PROFILE_HONEST_NEGATION_RE.is_match(seg)
                || PROFILE_CONDITIONAL_OFFER_RE.is_match(seg)
                || (is_conditional && idx == 0)
            {
                continue;
            }
            let is_fresh = PROFILE_FRESH_WRITE_RE.is_match(seg);
            if is_conditional && !is_fresh {
                continue;
            }
            if !opts.should_audit_profile_update && !is_fresh && PROFILE_STATIC_STATE_RE.is_match(seg) {
                continue;
            }
            for (rule, pat) in PROFILE_STRONG_CLAIM_RULES.iter() {
                if let Some(m) = pat.find(seg) {
                    return OutputAuditReport {
                        flagged: true,
                        rule: Some(rule),
                        snippet: sanitize_snippet(m.as_str()),
                    };
                }
            }
            if opts.should_audit_profile_update {
                if !is_fresh && PROFILE_STATIC_STATE_RE.is_match(seg) {
                    continue;
                }
                if let Some(m) = PROFILE_LOOSE_CLAIM_RE.find(seg) {
                    return OutputAuditReport {
                        flagged: true,
                        rule: Some("profileLooseClaim"),
                        snippet: sanitize_snippet(m.as_str()),
                    };
                }
            }
        }
    }
    OutputAuditReport::default()
}

static AUDIT_ACTION_SRC: &str = "(?:执行|运行|调用|查看|读取|检查|搜索|查询|安装|补全|补齐|修复|编译|构建|部署|发送|上传|保存|修改|调整|设置|切换|开启|关闭|重启|停止|下载|抓取|联网(?:查|搜|搜索|核查)?|处理)";

static EXPLICIT_DELEGATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?:帮我|给我|请你?|麻烦(?:你)?|替我|为我|你帮我|你给我|你来|你去|能不能帮我|能否帮我|可以帮我).{{0,24}}{AUDIT_ACTION_SRC}"
    ))
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static LEADING_IMPERATIVE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?:请|麻烦|直接|现在|立刻|马上)?\s*(?:(?:把|将)[^，,。！？!?；;\n]{{1,24}})?{AUDIT_ACTION_SRC}"
    ))
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static SELF_NARRATIVE_PLAN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:我(?:设想|打算|准备|计划|刚才|刚刚|已经|正在|自己|这边|一会儿|等会)|流程是这样|步骤是这样)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static NUMBERED_STEPS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*1\s*[.、)）][\s\S]{1,400}^\s*2\s*[.、)）]")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static IMMEDIATE_COMMAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?:^|[，,；;\n])\s*(?:直接|现在|立刻|马上)(?:去|来)?[^，,。！？!?；;\n]{{0,16}}{AUDIT_ACTION_SRC}"
    ))
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DISPOSAL_COMMAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?:把|将)[^，,。！？!?；;\n]{{1,24}}{AUDIT_ACTION_SRC}"))
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DISPOSAL_EXCLUDED_AFTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:的|到|好|完|过|下来|之后|后|之前|前)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

pub fn should_audit_unsupported_tool_claim(instruction: &str, has_actual_tool_results: bool) -> bool {
    if has_actual_tool_results {
        return true;
    }
    let value = instruction.trim();
    if value.is_empty() {
        return false;
    }
    if EXPLICIT_DELEGATE_RE.is_match(value) || LEADING_IMPERATIVE_RE.is_match(value) {
        return true;
    }
    if SELF_NARRATIVE_PLAN_RE.is_match(value) || NUMBERED_STEPS_RE.is_match(value) {
        return false;
    }
    if IMMEDIATE_COMMAND_RE.is_match(value) {
        return true;
    }
    for m in DISPOSAL_COMMAND_RE.find_iter(value) {
        if !DISPOSAL_EXCLUDED_AFTER_RE.is_match(&value[m.end()..]) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Default)]
pub struct RetryInstructionOptions<'a> {
    pub has_actual_tool_results: bool,
    pub has_task_completion_evidence: Option<bool>,
    pub has_visual_evidence: bool,
    pub unsupported_tool_claim: Option<&'a OutputAuditReport>,
    pub unsupported_profile_claim: bool,
    pub should_audit_profile_update: bool,
    pub leaked_tool_call_protocol: bool,
    pub leaked_internal_analysis: bool,
    pub plan_only_response: bool,
    pub empty_response: bool,
}

pub fn build_final_answer_retry_instruction(opts: &RetryInstructionOptions<'_>) -> String {
    let tool_claim = opts.unsupported_tool_claim.filter(|r| r.flagged);
    let unsupported_tool_guidance = match tool_claim.and_then(|r| r.rule) {
        Some("directExecutionClaim") => {
            "不要以第一人称宣称自己执行、运行、查看、检查、修改或完成了系统或工具操作；如果只是点评用户提供的步骤、文本或方案，请明确改用建议或分析口吻表述。"
        }
        Some("genericActionClaim" | "successConclusion") => {
            "不要把尚未发生的步骤、假设条件或预测结果写成“已完成/已成功/已修改”的既成事实；如果是在讲解流程或给出操作建议，请明确使用“建议/预计/完成后再”等未完成表述。"
        }
        _ => "",
    };
    let tool_audit = if opts.has_actual_tool_results {
        format!(
            "本轮确实执行过工具；只有原始上下文中由系统注入的工具结果区块才是真实工具结果。{unsupported_tool_guidance}"
        )
    } else {
        format!(
            "本轮没有执行任何工具；不得声称刚刚查看了文件、运行了命令、搜索了网页或取得了新的工具结果。{unsupported_tool_guidance}"
        )
    };
    let visual_audit = if opts.has_visual_evidence {
        "本轮包含图片或视觉摘要，可以描述图片中明确可见的终端、界面或文字状态，但必须使用“截图显示”“从图中看”“终端中可见”等限定；不得声称机器人或插件自己执行了图片中的命令，也不能把截图当作截图之外的实时状态、最终成功或后续结果。"
    } else {
        ""
    };
    let profile_audit = if opts.unsupported_profile_claim {
        if opts.should_audit_profile_update {
            "上一条输出声称个人信息已经记住、写入或同步到个人档案，但本轮没有个人档案工具成功写入证据；必须明确说明本轮尚未写入或更新数据库，不能把模型自己的承诺当成写入结果。"
        } else {
            "上一条输出触发了个人档案写入声明校验，但本轮并没有执行个人档案写入工具。如果用户只是查看现有个人档案，请直接展示当前上下文中已提供的档案内容即可，不要使用“已更新/刚写入/这就帮你改到档案/更新后的最新档案”等宣称本轮发生了写入的措辞。"
        }
    } else {
        ""
    };
    let protocol_audit = if opts.leaked_tool_call_protocol {
        "上一条输出泄漏了内部工具调用协议；最终回复阶段禁止输出 function_calls、invoke、tool_name、tool_calls 或任何工具参数 JSON。"
    } else {
        ""
    };
    let analysis_audit = if opts.leaked_internal_analysis {
        "上一条输出包含内部分析草稿或自我指令，不是面向用户的答复；不要复述、续写或解释草稿，直接依据当前用户请求和可用资料给出简洁结论。"
    } else {
        ""
    };
    let issue = if opts.leaked_tool_call_protocol {
        "上一条输出是内部工具调用协议，不是可发送给用户的最终答复。"
    } else if tool_claim.is_some() {
        "上一条输出声称完成了工具操作，但本轮没有对应的真实工具执行证据。"
    } else if opts.unsupported_profile_claim {
        "上一条输出对个人档案写入状态的描述缺少成功写入证据。"
    } else if opts.plan_only_response {
        "上一条输出只有行动计划，没有回答用户的问题。"
    } else if opts.empty_response {
        "上一条输出为空，未形成可发送的答复。"
    } else {
        "上一条输出未通过最终回复校验，需要基于原始上下文重新直接回答。"
    };
    let completion_audit = if opts.has_actual_tool_results && opts.has_task_completion_evidence == Some(false) {
        "虽然可能已有部分工具结果，但任务验证器尚未确认全部成功标准完成；可以描述已经取得的具体结果，不能扩大表述为任务完成、修复成功、部署成功或全部处理完毕。"
    } else {
        ""
    };

    format!(
        "{issue}上一条异常输出本身不可信，不能把其中声称的工具调用或结果当作事实。{tool_audit}{visual_audit}{profile_audit}{completion_audit}{protocol_audit}{analysis_audit}请重新基于原始上下文直接回答用户的问题。不要输出 Thinking、Analysis、思考过程、工具规划或下一步计划；不要输出任何 function_calls、invoke、tool_name、tool_calls、参数 JSON 或其他内部工具协议；不要声称执行了尚未执行的工具。如果缺少完成请求所需的真实结果，请明确说明目前无法确认，不能猜测。"
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn strips_internal_think_tags_and_preserves_markdown_fences() {
        let raw = "<think>secret chain</think>\n```markdown\nAnalysis:\nstill inside code block\n```\nHello **world**";
        let out = sanitize_model_output(raw, true);
        assert!(!out.contains("secret chain"));
        assert!(out.contains("Analysis:\nstill inside code block"));
        assert!(out.contains("Hello **world**"));
    }

    #[test]
    fn detects_leaked_dsml_and_xml_tool_protocols() {
        assert!(has_leaked_tool_call_protocol(
            "＜｜DSML｜function_calls＞＜｜DSML｜invoke name=\"web_search\"＞＜｜DSML｜/invoke＞＜｜DSML｜/function_calls＞",
            false
        ));
        assert!(has_leaked_tool_call_protocol(
            "<function_calls><invoke><tool_name>shell_exec</tool_name></invoke></function_calls>",
            false
        ));
        assert!(!has_leaked_tool_call_protocol("正常回复文本", false));
    }

    #[test]
    fn unsupported_tool_claim_respects_visual_evidence_and_wishes() {
        let opts = OutputAuditOptions {
            has_actual_tool_results: false,
            has_visual_evidence: true,
            ..Default::default()
        };
        assert!(
            inspect_unsupported_tool_result_claim("我已经帮你运行了编译并且修复成功了。", &opts).flagged
        );
        assert!(
            !inspect_unsupported_tool_result_claim("从截图看，终端里显示编译已经完成了。", &opts).flagged
        );
        assert!(
            !inspect_unsupported_tool_result_claim("祝你这次刷机升级成功完成！", &opts).flagged
        );
    }

    #[test]
    fn unsupported_profile_claim_respects_honest_negation_and_static_read() {
        let opts = OutputAuditOptions {
            has_successful_profile_update: false,
            should_audit_profile_update: false,
            ..Default::default()
        };
        assert!(inspect_unsupported_user_profile_claim("我这就帮你把生日写入个人档案。", &opts).flagged);
        assert!(
            !inspect_unsupported_user_profile_claim("当前个人档案里已经记录了你的偏好。", &opts).flagged
        );
        assert!(
            !inspect_unsupported_user_profile_claim("本轮尚未写入个人档案，仅在当前对话里记住。", &opts)
                .flagged
        );
    }
}
