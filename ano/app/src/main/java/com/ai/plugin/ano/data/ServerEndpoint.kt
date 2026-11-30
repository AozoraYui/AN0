package com.ai.plugin.ano.data

import java.net.URI
import java.util.Locale

/** Canonicalize the endpoint before comparing servers or sending any credentials. */
fun normalizeServerUrl(raw: String): String {
    val uri = try { URI(raw.trim()) } catch (_: Exception) {
        throw IllegalArgumentException("服务器地址格式不正确")
    }
    val scheme = uri.scheme?.lowercase(Locale.ROOT)
    require(scheme == "ws" || scheme == "wss") { "服务器地址必须以 ws:// 或 wss:// 开头" }
    val host = uri.host?.lowercase(Locale.ROOT)
    require(!host.isNullOrBlank()) { "请填写有效的服务器 IP 或域名" }
    require(uri.rawUserInfo == null && uri.rawQuery == null && uri.rawFragment == null) {
        "服务器地址不能包含用户名、密码、查询参数或片段"
    }
    require(uri.port == -1 || uri.port in 1..65535) { "端口必须在 1-65535 之间" }
    val loopback = host in setOf("127.0.0.1", "localhost", "[::1]", "::1", "10.0.2.2")
    require(scheme == "wss" || loopback) { "远程连接请使用 wss://；ws:// 仅支持本机调试地址" }
    val port = if (uri.port == 443 && scheme == "wss" || uri.port == 80 && scheme == "ws") -1 else uri.port
    val path = uri.rawPath.orEmpty().trimEnd('/').ifBlank { "/ai-plugin/mobile" }
    return "$scheme://$host${if (port == -1) "" else ":$port"}$path"
}
