use std::sync::Arc;

use an0_net::{
    NetError, WebFetchExecuteArgs, WebFetchExecuteContext, WebSearchExecuteArgs,
    WebSearchExecuteContext, format_web_fetch_tool_result, format_web_search_tool_result,
    query_weather,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use tracing::warn;

use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};

// =========================================================================
// 1. web_search
// =========================================================================

pub struct WebSearchTool;

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &'static str {
        "web_search"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::All
    }

    fn description(&self) -> &'static str {
        "联网检索实时或不确定信息，支持单查询与最多 6 个目标的并行分组查询，支持可选图片检索与多模态画面相关性复核。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "web_search",
                "description": "联网搜索实时或不确定信息，返回结果摘要与来源链接；多独立目标请用 queries 数组。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "单个搜索目标关键词" },
                        "queries": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "多个独立搜索目标数组（最多 6 个），不要用于图片搜索"
                        },
                        "count": { "type": "integer", "description": "每个目标返回结果条数（1-10），默认 5" },
                        "image_count": { "type": "integer", "description": "可选，仅当用户明确要求发图时填 1-3，否则保持 0" }
                    },
                    "required": []
                }
            }
        })
    }

    fn validate_args(&self, args: &Value) -> bool {
        let has_q = args
            .get("query")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let has_qs = args
            .get("queries")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())));
        has_q || has_qs
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let cfg = ctx.config.get();
        let feat = &cfg.models.features;
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let queries = args.get("queries").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        });
        let count = args
            .get("count")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let image_count = args
            .get("image_count")
            .and_then(Value::as_u64)
            .map(|n| n as usize);

        let exec_args = WebSearchExecuteArgs {
            query,
            queries,
            count,
            image_count,
        };
        let exec_ctx = WebSearchExecuteContext {
            user_message: if !ctx.original_user_message.is_empty() {
                ctx.original_user_message.clone()
            } else {
                ctx.user_message.clone()
            },
            provider_mode: feat.search_provider_mode,
            provider_fallback_html: feat.search_provider_fallback_html,
            providers: feat.search_providers.clone(),
            llm_client: Some(Arc::clone(&ctx.llm)),
            dns_lookup: None,
            cancel: ctx.cancel.clone(),
        };

        let outcome = match ctx.web_search.execute(&exec_args, &exec_ctx).await {
            Ok(o) => o,
            Err(NetError::Cancelled) => return Err(ToolError::Cancelled),
            Err(err) => {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "recoverable": true,
                    "searchUnavailable": true,
                    "error": err.to_string()
                })));
            }
        };

        let mut sent_images: Vec<Value> = Vec::new();
        if !outcome.verified_images.is_empty()
            && let Some(ref deliverer) = ctx.image_deliverer
        {
            for img in &outcome.verified_images {
                if ctx.cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                let caption = if img.title.is_empty() {
                    "搜索配图".to_string()
                } else {
                    img.title.clone()
                };
                match deliverer
                    .send_image(img.bytes.clone(), img.mime_type.clone(), caption)
                    .await
                {
                    Ok(()) => sent_images.push(json!({
                        "title": img.title,
                        "pageUrl": img.page_url,
                        "imageUrl": img.image_url,
                        "source": img.source
                    })),
                    Err(err) => {
                        warn!(error = %err, "failed to deliver verified search image");
                    }
                }
            }
        }

        let formatted = format_web_search_tool_result(&outcome);
        let mut payload = serde_json::to_value(&outcome).unwrap_or_else(|_| json!({}));
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("sentImages".into(), Value::Array(sent_images));
            obj.insert("_formatted".into(), Value::String(formatted));
        }
        Ok(ToolRawResult::Json(payload))
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if let Some(fmt) = v.get("_formatted").and_then(Value::as_str) {
            return fmt.to_string();
        }
        if v.get("ok").and_then(Value::as_bool) == Some(false) {
            return format!(
                "\n\n【网络搜索失败】{}\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        serde_json::to_string_pretty(&v).unwrap_or_default()
    }
}

// =========================================================================
// 2. web_fetch
// =========================================================================

pub struct WebFetchTool;

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &'static str {
        "web_fetch"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "访问指定 URL 并提取可读正文，支持 SSRF 防护、GitHub/Gitea/Spark 结构化读取、本地浏览器与 Reader 降级及 3 分钟分页续读缓存。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "web_fetch",
                "description": "抓取指定网页并提取可读文本，支持 offset 分段续读与 query 页内检索。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "要抓取的完整 http/https URL" },
                        "max_chars": { "type": "integer", "description": "可选，返回最大字符数（500-40000），默认 16000" },
                        "offset": { "type": "integer", "description": "可选，分段续读起始字符偏移" },
                        "query": { "type": "string", "description": "可选，页内关键词定位" }
                    },
                    "required": ["url"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let url = args
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if url.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少网页链接 url。",
                "recoverable": true
            })));
        }
        let max_chars = args
            .get("max_chars")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let offset = args
            .get("offset")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        let cfg = ctx.config.get();
        let feat = &cfg.models.features;
        let exec_args = WebFetchExecuteArgs {
            url: url.clone(),
            max_chars,
            offset,
            query,
        };
        let exec_ctx = WebFetchExecuteContext {
            user_message: if !ctx.original_user_message.is_empty() {
                ctx.original_user_message.clone()
            } else {
                ctx.user_message.clone()
            },
            platform: ctx.platform.clone(),
            reader_account_or_user_id: ctx.user_id.clone(),
            request_id: ctx.request_id.clone(),
            is_master: ctx.is_master,
            delegated_mobile_admin: ctx.mobile_admin,
            allow_configured_private_network: ctx.allow_private_network
                || !feat.web_fetch_allowed_private_origins.is_empty(),
            configured_private_origins: feat.web_fetch_allowed_private_origins.clone(),
            approved_private_origins: ctx.approved_private_origins.clone(),
            allow_github_token: true,
            web_fetch_body_limit: None,
            timeout_ms: None,
            dns_lookup: None,
            cancel: ctx.cancel.clone(),
        };

        match ctx.web_fetcher.execute(&exec_args, &exec_ctx).await {
            Ok(assessed) => {
                let raw_formatted = format_web_fetch_tool_result(&assessed);
                let spill_budget = feat.agent_spill_inline_chars;
                let spill_out = ctx.effective_spill_store().spill_if_oversized(
                    &ctx.user_id,
                    &ctx.spill_scope_key(),
                    "web_fetch",
                    &raw_formatted,
                    spill_budget,
                );
                let mut payload = serde_json::to_value(&assessed).unwrap_or_else(|_| json!({}));
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("ok".into(), Value::Bool(assessed.ok));
                    obj.insert("verified".into(), Value::Bool(assessed.usable_evidence));
                    obj.insert("recoverable".into(), Value::Bool(!assessed.ok));
                    obj.insert("_formatted".into(), Value::String(spill_out.inline_text));
                    if let Some(sp) = spill_out.spilled {
                        obj.insert("next_hints".into(), json!([sp.retrieval_hint]));
                        obj.insert("spill".into(), serde_json::to_value(sp).unwrap_or(Value::Null));
                    }
                }
                Ok(ToolRawResult::Json(payload))
            }
            Err(NetError::Cancelled) => Err(ToolError::Cancelled),
            Err(err) => {
                let blocked = err.is_policy_blocked();
                Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "url": url,
                    "recoverable": !blocked,
                    "reasonCode": if blocked { "policy_blocked" } else { "fetch_failed" },
                    "error": err.to_string()
                })))
            }
        }
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if let Some(fmt) = v.get("_formatted").and_then(Value::as_str) {
            return fmt.to_string();
        }
        format!(
            "\n\n【网页抓取失败】{}\n",
            v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
        )
    }
}

// =========================================================================
// 3. weather
// =========================================================================

pub struct WeatherTool;

#[async_trait]
impl Tool for WeatherTool {
    fn name(&self) -> &'static str {
        "weather"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::All
    }

    fn description(&self) -> &'static str {
        "查询指定城市的实时天气和未来几天预报；中文城市优先高德地图，英文/国际城市直连 OpenWeatherMap。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "weather",
                "description": "查询指定城市的实时天气和未来几天预报；国际城市请优先传入英文城市名",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "city": {
                            "type": "string",
                            "description": "城市名称，如\"北京\"、\"深圳\"或\"Tokyo\"、\"London\""
                        }
                    },
                    "required": ["city"]
                }
            }
        })
    }

    fn validate_args(&self, args: &Value) -> bool {
        args.get("city")
            .or_else(|| args.get("query"))
            .or_else(|| args.get("location"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let city = args
            .get("city")
            .or_else(|| args.get("query"))
            .or_else(|| args.get("location"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if city.is_empty() {
            return Ok(ToolRawResult::Text("\n\n【天气查询失败】未指定城市名称。\n".into()));
        }
        let cfg = ctx.config.get();
        let amap = cfg.models.features.weather_api_key.as_deref();
        let owm = cfg.models.features.openweathermap_api_key.as_deref();
        if amap.map(str::trim).unwrap_or("").is_empty()
            && owm.map(str::trim).unwrap_or("").is_empty()
        {
            return Ok(ToolRawResult::Text(
                "\n\n【天气查询失败】未配置任何天气 API Key，请联系管理员。\n".into(),
            ));
        }

        match query_weather(city, amap, owm, None, None, &ctx.cancel).await {
            Ok(text) => Ok(ToolRawResult::Text(text)),
            Err(NetError::Cancelled) => Err(ToolError::Cancelled),
            Err(err) => Ok(ToolRawResult::Text(format!("\n\n【天气查询失败】{err}\n"))),
        }
    }
}
