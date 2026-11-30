package com.ai.plugin.ano.data

enum class ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Authenticating,
    Ready
}

enum class ChatRole {
    User,
    Assistant,
    System
}

data class AnoAccount(
    val id: String,
    val username: String,
    val qqUserId: String? = null,
    /** Server-authoritative role; missing fields from older servers default to least privilege. */
    val role: String = "user"
)

data class AnoSession(
    val id: String,
    val token: String,
    val expiresAt: Long
)

data class ChatImage(
    val mimeType: String,
    val bytes: ByteArray,
    val previewBytes: ByteArray = bytes,
    val caption: String? = null
)

data class ChatMetrics(
    val inputTokens: Long? = null,
    val outputTokens: Long? = null,
    val elapsedMs: Long? = null,
    val usageIncomplete: Boolean = false
)

data class ChatItem(
    val id: String,
    val role: ChatRole,
    val text: String,
    val format: String = "markdown",
    val saved: Boolean = false,
    val failed: Boolean = false,
    val statusText: String? = null,
    val images: List<ChatImage> = emptyList(),
    val retryable: Boolean = false,
    val retryNeedsConfirmation: Boolean = false,
    val metrics: ChatMetrics? = null
) {
    val key: String get() = "${role.name}:$id"
}

data class AnoAuthResult(
    val account: AnoAccount,
    val session: AnoSession
)
