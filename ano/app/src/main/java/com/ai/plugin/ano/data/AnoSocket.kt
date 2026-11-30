package com.ai.plugin.ano.data

import com.ai.plugin.ano.BuildConfig
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okio.ByteString
import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.util.Base64
import java.util.UUID
import java.util.concurrent.Executor
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

/** Call public methods and dispatch callbacks on the same serial executor (the UI thread). */
class AnoSocket(
    private val listener: Listener,
    private val callbacks: Executor,
    private val client: OkHttpClient = OkHttpClient.Builder()
        .pingInterval(25, TimeUnit.SECONDS)
        .connectTimeout(12, TimeUnit.SECONDS)
        .readTimeout(0, TimeUnit.MILLISECONDS)
        .build()
) {
    interface Listener {
        fun onStateChanged(state: ConnectionState)
        fun onHello(registrationEnabled: Boolean, protocol: Int, maxTextChars: Int, adminEnrollmentEnabled: Boolean,
                    imageInputEnabled: Boolean, maxMessageBytes: Long, availableModelGroups: List<String>,
                    defaultModelGroup: String, drawImageEnabled: Boolean, passwordResetEnabled: Boolean)
        fun onAuthenticated(result: AnoAuthResult)
        fun onAccountUpdated(account: AnoAccount)
        fun onAdminEnrollmentPending(requestId: String?, expiresAt: Long)
        fun onAdminEnrollmentCompleted(requestId: String?, account: AnoAccount)
        fun onAdminEnrollmentAlreadyAdmin(requestId: String?, account: AnoAccount)
        fun onPasswordResetCompleted(requestId: String?)
        fun onRoleChanged(account: AnoAccount)
        fun onChatStarted(requestId: String)
        fun onChatImage(requestId: String, mimeType: String, bytes: ByteArray, caption: String?)
        fun onChatDone(requestId: String, text: String, format: String, saved: Boolean, metrics: ChatMetrics?)
        fun onChatCancelled(requestId: String)
        fun onLoggedOut()
        fun onError(requestId: String?, code: String, message: String?)
        fun onInvalidated(code: String)
    }

    private var socket: WebSocket? = null
    private var generation = 0L
    private var open = false
    private var chunkedImageUploadEnabled = false
    private var imageInputEnabled = false
    private var chatOptionsEnabled = false
    private var availableModelGroups = listOf("flash")
    private var drawImageEnabled = false
    private var passwordResetEnabled = false
    private var pendingOutputImage: PendingOutputImage? = null
    private val pendingImageUploads = mutableMapOf<String, PendingImageUpload>()
    private var maxImageChunkBytes = DEFAULT_IMAGE_CHUNK_BYTES
    private val imageUploadExecutor = Executors.newSingleThreadExecutor { task ->
        Thread(task, "ano-image-upload").apply { isDaemon = true }
    }

    private data class PendingImageUpload(
        val requestId: String,
        val text: String,
        val images: List<ChatImage>,
        val modelGroup: String,
        val allowDraw: Boolean,
        val connectionGeneration: Long,
        var uploadId: String = "",
        var imageIndex: Int = 0,
        var offset: Int = 0
    )
    private data class PendingOutputImage(
        val requestId: String,
        val imageId: String,
        val mimeType: String,
        val sizeBytes: Int,
        val caption: String?,
        val output: ByteArrayOutputStream = ByteArrayOutputStream()
    )
    private var maxMessageBytes = 100L * 1024 * 1024

    fun connect(rawUrl: String, accessCode: String) {
        close()
        val url = try { normalizeServerUrl(rawUrl) } catch (error: IllegalArgumentException) {
            listener.onError(null, "invalid_server_url", error.message)
            return
        }
        if (!TOKEN_PATTERN.matches(accessCode.trim())) {
            listener.onError(null, "invalid_access_code", "请填写控制台中的 43 位服务器接入码")
            return
        }
        val attempt = generation
        listener.onStateChanged(ConnectionState.Connecting)
        val request = Request.Builder()
            .url(url)
            .header("Authorization", "Bearer ${accessCode.trim()}")
            .header("User-Agent", "ANO/${BuildConfig.VERSION_NAME} Android")
            .build()
        socket = client.newWebSocket(request, object : WebSocketListener() {
            private fun dispatch(action: () -> Unit) {
                callbacks.execute { if (attempt == generation) action() }
            }

            override fun onOpen(webSocket: WebSocket, response: Response) = dispatch {
                open = true
                listener.onStateChanged(ConnectionState.Connected)
            }

            override fun onMessage(webSocket: WebSocket, text: String) = dispatch {
                handleMessage(text)
            }

            override fun onMessage(webSocket: WebSocket, bytes: ByteString) = dispatch {
                close()
                listener.onError(null, "binary_frame", "服务器返回了不支持的数据格式")
            }

            override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
                webSocket.close(code, reason)
            }

            override fun onClosed(webSocket: WebSocket, code: Int, reason: String) = dispatch {
                open = false
                socket = null
                pendingImageUploads.clear()
                listener.onStateChanged(ConnectionState.Disconnected)
            }

            override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) = dispatch {
                open = false
                socket = null
                pendingImageUploads.clear()
                listener.onStateChanged(ConnectionState.Disconnected)
                val code = when (response?.code) {
                    401 -> "server_access_rejected"
                    403 -> "server_access_forbidden"
                    429 -> "handshake_rate_limited"
                    503 -> "server_busy"
                    else -> "connection_failed"
                }
                // Do not expose URLs, handshake headers or transport exception details to logs/UI.
                listener.onError(null, code, null)
            }
        })
    }

    fun close() {
        generation++
        open = false
        socket?.cancel()
        socket = null
        pendingImageUploads.clear()
        chunkedImageUploadEnabled = false
        imageInputEnabled = false
        chatOptionsEnabled = false
        availableModelGroups = listOf("flash")
        drawImageEnabled = false
        passwordResetEnabled = false
        pendingOutputImage = null
        maxImageChunkBytes = DEFAULT_IMAGE_CHUNK_BYTES
        listener.onStateChanged(ConnectionState.Disconnected)
    }

    fun register(username: String, password: String, deviceName: String): Boolean =
        sendAuth("account.register", username, password, deviceName)

    fun login(username: String, password: String, deviceName: String): Boolean =
        sendAuth("account.login", username, password, deviceName)

    fun resetPassword(requestId: String, username: String, token: String, newPassword: String): Boolean = send(
        JSONObject().put("type", "account.password_reset").put("username", username)
            .put("token", token).put("new_password", newPassword).put("request_id", requestId)
    )

    fun resume(token: String, deviceName: String): Boolean = send(
        JSONObject().put("type", "account.session").put("token", token)
            .put("device_name", deviceName).put("request_id", requestId())
    )

    fun sendChat(
        requestId: String,
        text: String,
        images: List<ChatImage> = emptyList(),
        modelGroup: String = "flash",
        allowDraw: Boolean = false
    ): Boolean {
        if (chatOptionsEnabled && modelGroup !in availableModelGroups) {
            listener.onError(requestId, "model_group_unavailable", "所选模型组当前不可用，请重新选择")
            return false
        }
        if (allowDraw && (!chatOptionsEnabled || !drawImageEnabled)) {
            listener.onError(requestId, "draw_image_unavailable", "服务器未启用绘图功能")
            return false
        }
        val chatMessage = JSONObject().put("type", "chat.send").put("text", text).put("request_id", requestId)
        if (chatOptionsEnabled) chatMessage.put("model_group", modelGroup).put("allow_draw", allowDraw)
        if (images.isNotEmpty() && !imageInputEnabled) {
            listener.onError(requestId, "image_input_unavailable", "服务器暂不支持图片，请检查 WebSocket 图片接收配置")
            return false
        }
        if (images.any { it.mimeType !in ALLOWED_IMAGE_TYPES || it.bytes.isEmpty() }) {
            listener.onError(requestId, "invalid_image_input", "图片格式无法识别，请重新选择")
            return false
        }
        if (images.isEmpty()) {
            return sendRaw(chatMessage.toString(), requestId)
        }
        val imageBytes = images.sumOf { it.bytes.size.toLong() }
        if (imageBytes > maxMessageBytes) {
            listener.onError(requestId, "message_too_large", "原图总字节数超过服务端配置的单轮图片预算")
            return false
        }
        if (chunkedImageUploadEnabled) {
            if (pendingImageUploads.isNotEmpty()) {
                listener.onError(requestId, "image_upload_in_progress", "请等待当前图片上传完成")
                return false
            }
            val upload = PendingImageUpload(requestId, text, images, modelGroup, allowDraw, generation)
            pendingImageUploads[requestId] = upload
            val start = JSONObject().put("type", "chat.image_upload.start").put("request_id", requestId)
                .put("images", JSONArray().apply {
                    images.forEach { image -> put(JSONObject().put("mime_type", image.mimeType).put("size_bytes", image.bytes.size)) }
                })
            if (sendRaw(start.toString(), requestId)) return true
            pendingImageUploads.remove(requestId)
            return false
        }
        if (imageBytes > minOf(maxMessageBytes, LEGACY_IMAGE_MAX_RAW_BYTES)) {
            listener.onError(requestId, "message_too_large", "此旧版服务端不支持大图分块上传；请更新服务端或减少本条图片内容")
            return false
        }
        val legacy = chatMessage
            .put("images", JSONArray().apply {
                images.forEach { image -> put(JSONObject().put("mime_type", image.mimeType)
                    .put("data", Base64.getEncoder().encodeToString(image.bytes))) }
            }).toString()
        if (legacy.toByteArray(Charsets.UTF_8).size.toLong() > LEGACY_IMAGE_FRAME_LIMIT_BYTES) {
            listener.onError(requestId, "message_too_large", "此旧版服务端不支持分块图片上传；请更新服务端或减少本条图片")
            return false
        }
        return sendRaw(legacy, requestId)
    }

    fun cancelChat(requestId: String): Boolean {
        pendingImageUploads.remove(requestId)
        return send(JSONObject().put("type", "chat.cancel").put("request_id", requestId))
    }

    private fun sendNextImageChunk(upload: PendingImageUpload) {
        val image = upload.images.getOrNull(upload.imageIndex)
        if (image == null || upload.offset !in 0 until image.bytes.size) {
            pendingImageUploads.remove(upload.requestId)
            listener.onError(upload.requestId, "invalid_image_upload_state", "图片上传状态无效，请重试")
            return
        }
        val offset = upload.offset
        val length = minOf(maxImageChunkBytes, image.bytes.size - offset)
        imageUploadExecutor.execute {
            try {
                val encoded = Base64.getEncoder().encodeToString(image.bytes.copyOfRange(offset, offset + length))
                callbacks.execute callback@{
                    if (pendingImageUploads[upload.requestId] !== upload || upload.connectionGeneration != generation) return@callback
                    val frame = JSONObject().put("type", "chat.image_upload.chunk")
                        .put("request_id", upload.requestId).put("upload_id", upload.uploadId)
                        .put("image_index", upload.imageIndex).put("offset", offset).put("data", encoded)
                    if (!sendRaw(frame.toString(), upload.requestId)) pendingImageUploads.remove(upload.requestId)
                }
            } catch (_: Exception) {
                callbacks.execute callback@{
                    if (pendingImageUploads[upload.requestId] !== upload) return@callback
                    pendingImageUploads.remove(upload.requestId)
                    listener.onError(upload.requestId, "image_upload_encode_failed", "图片上传失败，请重试")
                }
            }
        }
    }

    fun requestAdminEnrollment(requestId: String): Boolean = send(
        JSONObject().put("type", "admin.enrollment.request").put("request_id", requestId)
    )

    fun confirmAdminEnrollment(requestId: String, code: String): Boolean = send(
        JSONObject().put("type", "admin.enrollment.confirm").put("code", code).put("request_id", requestId)
    )

    fun bindQq(qq: String, pairingToken: String): Boolean = send(
        JSONObject().put("type", "account.bind_qq").put("qq", qq)
            .put("token", pairingToken).put("request_id", requestId())
    )

    fun logout(): Boolean = send(JSONObject().put("type", "account.logout").put("request_id", requestId()))

    fun ping() { if (open) socket?.send(JSONObject().put("type", "ping").put("id", requestId()).toString()) }

    private fun sendAuth(type: String, username: String, password: String, deviceName: String): Boolean = send(
        JSONObject().put("type", type).put("username", username).put("password", password)
            .put("device_name", deviceName).put("request_id", requestId())
    )

    private fun send(message: JSONObject): Boolean = sendRaw(message.toString(), message.optString("request_id").ifBlank { null })

    private fun sendRaw(raw: String, requestId: String?): Boolean {
        if (open && socket?.send(raw) == true) return true
        listener.onError(requestId, "not_connected", null)
        return false
    }

    private fun handleMessage(raw: String) {
        val message = try { JSONObject(raw) } catch (_: Exception) {
            listener.onError(null, "invalid_json", "服务器返回的数据无法解析")
            return
        }
        val id = message.optString("request_id").ifBlank { null }
        when (message.optString("type")) {
            "server.hello" -> {
                val limits = message.optJSONObject("limits")
                val features = message.optJSONObject("features")
                val groups = message.optJSONObject("model_groups")
                val advertisedGroups = groups?.optJSONArray("available")?.let { values ->
                    (0 until values.length()).mapNotNull { index -> values.optString(index).takeIf { it in SUPPORTED_MODEL_GROUPS } }
                }.orEmpty().distinct().ifEmpty { listOf("flash") }
                val advertisedDefault = groups?.optString("default")?.takeIf { it in advertisedGroups } ?: advertisedGroups.first()
                imageInputEnabled = features?.optBoolean("image_input", false) ?: false
                chunkedImageUploadEnabled = features?.optBoolean("chunked_image_upload", false) ?: false
                chatOptionsEnabled = features?.optBoolean("chat_options", false) ?: false
                availableModelGroups = if (chatOptionsEnabled) advertisedGroups else listOf("flash")
                passwordResetEnabled = features?.optBoolean("password_reset", false) ?: false
                drawImageEnabled = chatOptionsEnabled && (features?.optBoolean("draw_image", false) ?: false)
                maxImageChunkBytes = (limits?.optInt("max_image_chunk_bytes", DEFAULT_IMAGE_CHUNK_BYTES) ?: DEFAULT_IMAGE_CHUNK_BYTES).coerceIn(1_024, DEFAULT_IMAGE_CHUNK_BYTES)
                maxMessageBytes = (limits?.optLong("max_message_bytes", 32_768) ?: 32_768).coerceIn(1_024, 1024L * 1024 * 1024)
                listener.onHello(
                    message.optBoolean("registration_enabled", false), message.optInt("protocol", 0),
                    (limits?.optInt("max_text_chars", 12000) ?: 12000).coerceIn(1, 12000),
                    features?.optBoolean("admin_enrollment", false) ?: false,
                    imageInputEnabled, maxMessageBytes, availableModelGroups,
                    advertisedDefault.takeIf { it in availableModelGroups } ?: availableModelGroups.first(), drawImageEnabled,
                    passwordResetEnabled
                )
            }
            "account.password_reset.completed" -> listener.onPasswordResetCompleted(id)
            "account.authenticated" -> {
                val account = accountFrom(message.optJSONObject("account"))
                val session = message.optJSONObject("session")
                val token = session?.optString("token").orEmpty()
                if (account == null || session == null || !TOKEN_PATTERN.matches(token) ||
                    session.optString("id").isBlank() || session.optLong("expires_at") <= 0
                ) {
                    close()
                    listener.onError(null, "invalid_auth_response", "登录响应不完整，请重新登录")
                    return
                }
                listener.onAuthenticated(AnoAuthResult(account, AnoSession(
                    session.optString("id"), token, session.optLong("expires_at")
                )))
            }
            "account.info", "account.bound", "account.changed" ->
                accountFrom(message.optJSONObject("account"))?.let(listener::onAccountUpdated)
            "admin.enrollment.pending" -> listener.onAdminEnrollmentPending(id, message.optLong("expires_at"))
            "admin.enrollment.completed" -> accountFrom(message.optJSONObject("account"))?.let {
                listener.onAdminEnrollmentCompleted(id, it)
            }
            "admin.enrollment.already_admin" -> accountFrom(message.optJSONObject("account"))?.let {
                listener.onAdminEnrollmentAlreadyAdmin(id, it)
            }
            "account.role_changed" -> accountFrom(message.optJSONObject("account"))?.let(listener::onRoleChanged)
            "account.logged_out" -> listener.onLoggedOut()
            "chat.image_upload.ready", "chat.image_upload.chunk_accepted" -> {
                val upload = id?.let(pendingImageUploads::get) ?: return
                val uploadId = message.optString("upload_id")
                val imageIndex = message.optInt("image_index", -1)
                val offset = message.optInt("next_offset", -1)
                val image = upload.images.getOrNull(imageIndex)
                if (uploadId.isBlank() || (upload.uploadId.isNotEmpty() && upload.uploadId != uploadId)
                    || image == null || offset !in 0 until image.bytes.size) {
                    failImageUpload(upload.requestId, "invalid_image_upload_state")
                    return
                }
                upload.uploadId = uploadId
                upload.imageIndex = imageIndex
                upload.offset = offset
                sendNextImageChunk(upload)
            }
            "chat.image_upload.completed" -> {
                val upload = id?.let(pendingImageUploads::get) ?: return
                val expectedBytes = upload.images.sumOf { it.bytes.size.toLong() }
                if (upload.uploadId != message.optString("upload_id") || expectedBytes != message.optLong("total_bytes", -1)) {
                    failImageUpload(upload.requestId, "invalid_image_upload_state")
                    return
                }
                pendingImageUploads.remove(upload.requestId)
                val sendMessage = JSONObject().put("type", "chat.send").put("request_id", upload.requestId)
                    .put("text", upload.text).put("upload_id", upload.uploadId)
                if (chatOptionsEnabled) sendMessage.put("model_group", upload.modelGroup).put("allow_draw", upload.allowDraw)
                sendRaw(sendMessage.toString(), upload.requestId)
            }
            "chat.image.start" -> {
                val requestId = id ?: return
                val imageId = message.optString("image_id")
                val mimeType = message.optString("mime_type")
                val sizeBytes = message.optInt("size_bytes", -1)
                if (pendingOutputImage != null || imageId.isBlank() || imageId.length > 80
                    || mimeType !in ALLOWED_IMAGE_TYPES || sizeBytes !in 1..MAX_OUTPUT_IMAGE_BYTES) {
                    pendingOutputImage = null
                    listener.onError(requestId, "invalid_output_image", "服务器返回的图片信息无效")
                    return
                }
                pendingOutputImage = PendingOutputImage(
                    requestId, imageId, mimeType, sizeBytes,
                    message.optString("caption").ifBlank { null }
                )
            }
            "chat.image.chunk" -> {
                val image = pendingOutputImage ?: return
                val encoded = message.optString("data")
                val chunk = try { Base64.getDecoder().decode(encoded) } catch (_: IllegalArgumentException) { null }
                val offset = message.optInt("offset", -1)
                if (id != image.requestId || message.optString("image_id") != image.imageId
                    || chunk == null || chunk.isEmpty() || chunk.size > MAX_OUTPUT_IMAGE_CHUNK_BYTES
                    || Base64.getEncoder().encodeToString(chunk) != encoded
                    || offset != image.output.size() || offset.toLong() + chunk.size > image.sizeBytes) {
                    pendingOutputImage = null
                    listener.onError(image.requestId, "invalid_output_image", "生成图片传输不完整，请重试")
                    return
                }
                image.output.write(chunk)
            }
            "chat.image.end" -> {
                val image = pendingOutputImage ?: return
                if (id != image.requestId || message.optString("image_id") != image.imageId
                    || message.optInt("size_bytes", -1) != image.sizeBytes || image.output.size() != image.sizeBytes) {
                    pendingOutputImage = null
                    listener.onError(image.requestId, "invalid_output_image", "生成图片传输不完整，请重试")
                    return
                }
                pendingOutputImage = null
                listener.onChatImage(image.requestId, image.mimeType, image.output.toByteArray(), image.caption)
            }
            "chat.started" -> id?.let(listener::onChatStarted)
            "chat.done" -> id?.let {
                val usage = message.optJSONObject("usage")
                val metrics = ChatMetrics(
                    inputTokens = usage?.takeIf { value -> value.has("input_tokens") && !value.isNull("input_tokens") }
                        ?.optLong("input_tokens", -1)?.takeIf { value -> value >= 0 },
                    outputTokens = usage?.takeIf { value -> value.has("output_tokens") && !value.isNull("output_tokens") }
                        ?.optLong("output_tokens", -1)?.takeIf { value -> value >= 0 },
                    elapsedMs = message.takeIf { value -> value.has("elapsed_ms") && !value.isNull("elapsed_ms") }
                        ?.optLong("elapsed_ms", -1)?.takeIf { value -> value >= 0 },
                    usageIncomplete = usage?.optBoolean("incomplete", false) ?: false
                ).takeIf { it.inputTokens != null || it.outputTokens != null || it.elapsedMs != null || it.usageIncomplete }
                listener.onChatDone(it, message.optString("text"), message.optString("format", "markdown"), message.optBoolean("saved"), metrics)
            }
            "chat.cancelled" -> id?.let {
                pendingImageUploads.remove(it)
                if (pendingOutputImage?.requestId == it) pendingOutputImage = null
                listener.onChatCancelled(it)
            }
            "account.invalidated" -> listener.onInvalidated(message.optString("code", "session_expired"))
            "chat.blocked" -> {
                if (id != null) pendingImageUploads.remove(id)
                if (pendingOutputImage?.requestId == id) pendingOutputImage = null
                listener.onError(id, "content_blocked", message.optString("message").ifBlank { null })
            }
            "chat.error", "error" -> {
                if (id != null) pendingImageUploads.remove(id)
                if (pendingOutputImage?.requestId == id) pendingOutputImage = null
                listener.onError(id, message.optString("code", "request_failed"), message.optString("message").ifBlank { null })
            }
        }
    }

    private fun failImageUpload(requestId: String, code: String) {
        pendingImageUploads.remove(requestId)
        listener.onError(requestId, code, "图片上传状态无效，请重新发送")
    }
    private fun accountFrom(value: JSONObject?): AnoAccount? {
        if (value == null) return null
        val id = value.optString("id")
        val username = value.optString("username")
        if (id.isBlank() || username.isBlank()) return null
        val qq = if (value.isNull("qq_user_id")) null else value.optString("qq_user_id").ifBlank { null }
        val role = value.optString("role", "user").takeIf { it == "admin" } ?: "user"
        return AnoAccount(id, username, qq, role)
    }

    private fun requestId(): String = UUID.randomUUID().toString()

    companion object {
        private val TOKEN_PATTERN = Regex("^[A-Za-z0-9_-]{43}$")
        private val ALLOWED_IMAGE_TYPES = setOf("image/jpeg", "image/png", "image/webp", "image/gif")
        private const val DEFAULT_IMAGE_CHUNK_BYTES = 4 * 1024 * 1024
        private const val MAX_OUTPUT_IMAGE_BYTES = 16 * 1024 * 1024
        private const val MAX_OUTPUT_IMAGE_CHUNK_BYTES = 24 * 1024
        private const val LEGACY_IMAGE_MAX_RAW_BYTES = 5L * 1024 * 1024
        private const val LEGACY_IMAGE_FRAME_LIMIT_BYTES = 7L * 1024 * 1024
        private val SUPPORTED_MODEL_GROUPS = setOf("flash", "pro", "ultra")
    }
}
