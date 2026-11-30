package com.ai.plugin.ano.ui

import android.app.Application
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Build
import androidx.core.content.ContextCompat
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.ai.plugin.ano.data.AnoAccount
import com.ai.plugin.ano.data.AnoAuthResult
import com.ai.plugin.ano.data.AnoSecureStore
import com.ai.plugin.ano.data.AnoSession
import com.ai.plugin.ano.data.ChatMetrics
import com.ai.plugin.ano.data.ChatImage
import com.ai.plugin.ano.data.AnoSocket
import com.ai.plugin.ano.data.ChatItem
import com.ai.plugin.ano.data.ChatRole
import com.ai.plugin.ano.data.ConnectionState
import com.ai.plugin.ano.data.normalizeServerUrl
import kotlinx.coroutines.Job
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.ByteArrayOutputStream
import java.util.Locale
import java.util.UUID

enum class AnoScreen { Setup, Login, Chat, Mine, Binding }
enum class AuthMode { Login, Register, PasswordReset }

data class AnoUiState(
    val screen: AnoScreen,
    val authMode: AuthMode = AuthMode.Login,
    val connectionState: ConnectionState = ConnectionState.Disconnected,
    val protocolReady: Boolean = false,
    val serverUrl: String = "",
    val account: AnoAccount? = null,
    val session: AnoSession? = null,
    val registrationEnabled: Boolean = false,
    val passwordResetEnabled: Boolean = false,
    val adminEnrollmentEnabled: Boolean = false,
    val adminEnrollmentPendingUntil: Long? = null,
    val adminEnrollmentBusy: Boolean = false,
    val messages: List<ChatItem> = emptyList(),
    val pendingRequestId: String? = null,
    val maxTextChars: Int = 12000,
    val imageInputEnabled: Boolean = false,
    val availableModelGroups: List<String> = listOf("flash"),
    val selectedModelGroup: String = "flash",
    val drawImageEnabled: Boolean = false,
    val allowDrawThisTurn: Boolean = false,
    val maxMessageBytes: Long = 32_768,
    val selectedImages: List<ChatImage> = emptyList(),
    val imageProcessing: Boolean = false,
    val notice: String? = null,
    val isBusy: Boolean = false,
    val largeText: Boolean = false
)

class AnoViewModel(application: Application) : AndroidViewModel(application), AnoSocket.Listener {
    private data class RetryPayload(
        val requestId: String,
        val text: String,
        val images: List<ChatImage>,
        val modelGroup: String,
        val allowDraw: Boolean,
        val needsConfirmation: Boolean = false
    )

    private val store = AnoSecureStore(application)
    private val _state = MutableStateFlow(AnoUiState(
        screen = if (store.getServerUrl().isBlank() || store.getServerAccessCode().isBlank()) AnoScreen.Setup else AnoScreen.Login,
        serverUrl = store.getServerUrl(),
        account = store.getSavedAccount(),
        largeText = store.getLargeText()
    ))
    val state: StateFlow<AnoUiState> = _state.asStateFlow()
    private val socket = AnoSocket(this, ContextCompat.getMainExecutor(application))
    private var operationTimeout: Job? = null
    private var resumingSession = false
    private var loggingOut = false
    private var foreground = false
    private var adminEnrollmentRequestId: String? = null
    private var adminEnrollmentConfirmId: String? = null
    private var adminEnrollmentTimeout: Job? = null
    private var passwordResetRequestId: String? = null
    private var retryPayload: RetryPayload? = null
    private val generatedImageJobs = mutableMapOf<String, MutableList<Deferred<ChatImage>>>()
    val deviceLabel: String = "ANO · ${Build.MANUFACTURER} ${Build.MODEL}".take(80)

    init {
        viewModelScope.launch {
            while (true) {
                delay(60_000)
                if (foreground && _state.value.protocolReady) socket.ping()
            }
        }
    }

    fun onForeground() {
        foreground = true
        if (_state.value.screen != AnoScreen.Setup && _state.value.connectionState == ConnectionState.Disconnected) connect()
    }

    fun onBackground() { foreground = false }

    fun saveServerAndConnect(url: String, accessCode: String): Boolean {
        val normalizedUrl = try { normalizeServerUrl(url) } catch (error: IllegalArgumentException) {
            notice(error.message ?: "服务器地址格式不正确")
            return false
        }
        val code = accessCode.trim().ifBlank {
            if (normalizedUrl == store.getServerUrl()) store.getServerAccessCode() else ""
        }
        if (!TOKEN_PATTERN.matches(code)) {
            notice("服务器接入码格式不正确，请复制控制台中的 43 位接入码")
            return false
        }
        val changed = normalizedUrl != store.getServerUrl()
        socket.close()
        if (changed) {
            store.clearSession()
            retryPayload = null
        }
        store.saveServer(normalizedUrl, code)
        _state.value = _state.value.copy(
            screen = AnoScreen.Login, serverUrl = normalizedUrl, account = null, session = null,
            messages = if (changed) emptyList() else _state.value.messages,
            pendingRequestId = null, notice = null
        )
        connect()
        return true
    }

    fun connect() {
        if (_state.value.connectionState in setOf(ConnectionState.Connecting, ConnectionState.Authenticating)) return
        val url = store.getServerUrl()
        val accessCode = store.getServerAccessCode()
        if (url.isBlank() || accessCode.isBlank()) {
            _state.value = _state.value.copy(screen = AnoScreen.Setup)
            return
        }
        resumingSession = false
        socket.connect(url, accessCode)
    }

    fun openSetup() {
        socket.close()
        _state.value = _state.value.copy(screen = AnoScreen.Setup, notice = null)
    }

    fun leaveSetup() {
        if (store.getServerUrl().isNotBlank() && store.getServerAccessCode().isNotBlank()) {
            _state.value = _state.value.copy(screen = AnoScreen.Login, notice = null)
            connect()
        }
    }

    fun openChat() { navigate(AnoScreen.Chat) }
    fun openMine() { navigate(AnoScreen.Mine) }
    fun openBinding() { navigate(AnoScreen.Binding) }

    fun requestAdminEnrollment() {
        val current = _state.value
        if (current.account == null || current.account.role == "admin" || !current.adminEnrollmentEnabled || current.adminEnrollmentBusy) return
        if (current.connectionState != ConnectionState.Ready) { notice("请先重新连接服务器"); return }
        val requestId = UUID.randomUUID().toString()
        adminEnrollmentRequestId = requestId
        _state.value = current.copy(adminEnrollmentBusy = true, adminEnrollmentPendingUntil = null, notice = null)
        armAdminEnrollmentTimeout()
        socket.requestAdminEnrollment(requestId)
    }

    fun confirmAdminEnrollment(rawCode: String) {
        val current = _state.value
        if (current.adminEnrollmentPendingUntil == null || current.adminEnrollmentBusy) return
        if (current.connectionState != ConnectionState.Ready) { notice("连接已断开，请重新连接后重新申请授权码"); return }
        if (System.currentTimeMillis() >= current.adminEnrollmentPendingUntil) {
            clearAdminEnrollment("授权申请已过期，请重新申请")
            return
        }
        val code = rawCode.trim()
        if (!Regex("^[A-Za-z0-9_-]{12}$").matches(code)) { notice("授权码应为控制台输出的 12 位字符"); return }
        val requestId = UUID.randomUUID().toString()
        adminEnrollmentConfirmId = requestId
        _state.value = current.copy(adminEnrollmentBusy = true, notice = null)
        armAdminEnrollmentTimeout()
        socket.confirmAdminEnrollment(requestId, code)
    }

    private fun armAdminEnrollmentTimeout() {
        adminEnrollmentTimeout?.cancel()
        adminEnrollmentTimeout = viewModelScope.launch {
            delay(15_000)
            clearAdminEnrollment("管理员授权请求超时，请检查连接后重试")
        }
    }

    private fun clearAdminEnrollment(message: String? = null) {
        adminEnrollmentTimeout?.cancel()
        adminEnrollmentTimeout = null
        adminEnrollmentRequestId = null
        adminEnrollmentConfirmId = null
        _state.value = _state.value.copy(
            adminEnrollmentPendingUntil = null,
            adminEnrollmentBusy = false,
            notice = message ?: _state.value.notice
        )
    }

    private fun navigate(screen: AnoScreen) {
        _state.value = _state.value.copy(screen = if (_state.value.account != null) screen else AnoScreen.Login, notice = null)
    }

    fun toggleAuthMode() {
        val current = _state.value
        if (current.isBusy) return
        val next = if (current.authMode == AuthMode.Register || current.authMode == AuthMode.PasswordReset) AuthMode.Login else AuthMode.Register
        if (next == AuthMode.Register && !current.registrationEnabled) return
        _state.value = current.copy(authMode = next, notice = null)
    }

    fun openPasswordReset() {
        val current = _state.value
        if (current.isBusy || !current.passwordResetEnabled) return
        _state.value = current.copy(authMode = AuthMode.PasswordReset, notice = null)
    }

    fun requestPasswordReset(username: String, token: String, newPassword: String, confirmPassword: String) {
        val current = _state.value
        if (current.isBusy) return
        if (!current.passwordResetEnabled) { notice("当前服务端不支持密码找回，请先更新插件"); return }
        if (!current.protocolReady || current.connectionState != ConnectionState.Connected) {
            notice("请先连接服务器，再重置密码")
            return
        }
        val name = username.trim().lowercase(Locale.ROOT)
        if (!Regex("^[a-z0-9_.-]{3,32}$").matches(name)) {
            notice("用户名需为 3-32 位字母、数字或 ._-")
            return
        }
        val recoveryCode = token.trim()
        if (!TOKEN_PATTERN.matches(recoveryCode)) { notice("恢复码格式不正确，请填写控制台生成的 43 位恢复码"); return }
        if (newPassword.codePointCount(0, newPassword.length) !in 10..128 || newPassword.toByteArray(Charsets.UTF_8).size > 512) {
            notice("新密码需为 10-128 个字符，最多 512 字节")
            return
        }
        if (newPassword != confirmPassword) { notice("两次输入的新密码不一致"); return }
        val requestId = UUID.randomUUID().toString()
        passwordResetRequestId = requestId
        _state.value = current.copy(isBusy = true, notice = null)
        armTimeout()
        socket.resetPassword(requestId, name, recoveryCode, newPassword)
    }

    fun authenticate(username: String, password: String, confirmPassword: String) {
        if (_state.value.isBusy) return
        if (_state.value.authMode == AuthMode.PasswordReset) return
        if (!_state.value.protocolReady || _state.value.connectionState != ConnectionState.Connected) {
            notice("请先连接服务器，再登录账号")
            return
        }
        val name = username.trim().lowercase(Locale.ROOT)
        if (!Regex("^[a-z0-9_.-]{3,32}$").matches(name)) {
            notice("用户名需为 3-32 位字母、数字或 ._-")
            return
        }
        if (password.codePointCount(0, password.length) !in 10..128 || password.toByteArray(Charsets.UTF_8).size > 512) {
            notice("密码需为 10-128 个字符，最多 512 字节")
            return
        }
        val register = _state.value.authMode == AuthMode.Register
        if (register && (!_state.value.registrationEnabled || password != confirmPassword)) {
            notice(if (!_state.value.registrationEnabled) "服务器已关闭注册" else "两次输入的密码不一致")
            return
        }
        _state.value = _state.value.copy(isBusy = true, connectionState = ConnectionState.Authenticating, notice = null)
        armTimeout()
        if (register) socket.register(name, password, deviceLabel) else socket.login(name, password, deviceLabel)
    }

    fun pickImages(uris: List<Uri>) {
        val current = _state.value
        if (uris.isEmpty() || current.imageProcessing) return
        if (!current.imageInputEnabled) { notice("服务器暂不支持图片，请检查 WebSocket 图片接收配置"); return }
        if (current.pendingRequestId != null) { notice("请等待当前回复完成后再添加图片"); return }
        _state.value = current.copy(imageProcessing = true, notice = null)
        viewModelScope.launch {
            try {
                val images = withContext(Dispatchers.IO) { uris.map(::readOriginalImage) }
                val now = _state.value
                _state.value = now.copy(selectedImages = now.selectedImages + images, notice = null)
            } catch (error: Exception) {
                notice(error.message ?: "原图读取失败，请重新选择")
            } finally {
                _state.value = _state.value.copy(imageProcessing = false)
            }
        }
    }

    fun removeSelectedImage(index: Int) {
        val current = _state.value
        if (index !in current.selectedImages.indices || current.pendingRequestId != null) return
        _state.value = current.copy(selectedImages = current.selectedImages.toMutableList().also { it.removeAt(index) })
    }

    fun sendMessage(text: String): Boolean {
        val cleanText = text.trim()
        val current = _state.value
        val images = current.selectedImages
        if ((cleanText.isBlank() && images.isEmpty()) || current.pendingRequestId != null || current.imageProcessing) return false
        if (current.connectionState != ConnectionState.Ready) { notice("连接已断开，请先重新连接"); return false }
        if (cleanText.length > current.maxTextChars) { notice("单条消息最多 ${current.maxTextChars} 个字符"); return false }
        if (images.isNotEmpty() && !current.imageInputEnabled) { notice("服务器暂不支持图片，请检查 WebSocket 配置"); return false }
        val requestId = UUID.randomUUID().toString()
        val allowDraw = current.allowDrawThisTurn
        if (!socket.sendChat(requestId, cleanText, images, current.selectedModelGroup, allowDraw)) return false
        retryPayload = RetryPayload(requestId, cleanText, images.toList(), current.selectedModelGroup, allowDraw)
        val messages = current.messages.map {
            if (it.retryable) it.copy(retryable = false, retryNeedsConfirmation = false) else it
        }
        _state.value = current.copy(
            messages = messages + ChatItem(requestId, ChatRole.User, cleanText, format = "plain", images = images.map { it.copy(bytes = ByteArray(0)) }),
            selectedImages = emptyList(), pendingRequestId = requestId, allowDrawThisTurn = false, notice = null
        )
        return true
    }

    fun retryMessage(failedRequestId: String, confirmUncertain: Boolean = false) {
        val current = _state.value
        val payload = retryPayload?.takeIf { it.requestId == failedRequestId } ?: return
        if (current.pendingRequestId != null) return
        if (payload.needsConfirmation && !confirmUncertain) return
        if (current.connectionState != ConnectionState.Ready) {
            notice("请先重新连接服务器，再重试这条消息")
            return
        }
        val requestId = UUID.randomUUID().toString()
        if (!socket.sendChat(requestId, payload.text, payload.images, payload.modelGroup, payload.allowDraw)) return
        retryPayload = payload.copy(requestId = requestId, needsConfirmation = false)
        val messages = current.messages.map {
            when {
                it.role == ChatRole.User && it.id == failedRequestId -> it.copy(
                    id = requestId,
                    failed = false,
                    statusText = null,
                    retryable = false,
                    retryNeedsConfirmation = false
                )
                it.retryable -> it.copy(retryable = false, retryNeedsConfirmation = false)
                else -> it
            }
        }
        _state.value = current.copy(messages = messages, pendingRequestId = requestId, notice = null)
    }

    fun selectModelGroup(modelGroup: String) {
        val current = _state.value
        if (modelGroup !in current.availableModelGroups || current.pendingRequestId != null) return
        _state.value = current.copy(selectedModelGroup = modelGroup)
    }

    fun setAllowDrawThisTurn(enabled: Boolean) {
        val current = _state.value
        if (current.pendingRequestId != null) return
        _state.value = current.copy(allowDrawThisTurn = enabled && current.drawImageEnabled)
    }

    private fun readOriginalImage(uri: Uri): ChatImage {
        val resolver = getApplication<Application>().contentResolver
        val source = (uri.authority ?: uri.scheme ?: "未知来源").take(80)
        val bytes = try {
            resolver.openInputStream(uri)?.use { it.readBytes() }
                ?: throw IllegalArgumentException("图片提供方未返回可读取的数据流")
        } catch (error: Exception) {
            throw IllegalArgumentException("无法读取所选图片（来源：$source），请重新选择或先保存到设备后重试", error)
        }
        if (bytes.isEmpty()) throw IllegalArgumentException("所选图片内容为空，请重新选择")
        val mimeType = detectImageMimeType(bytes)
            ?: throw IllegalArgumentException("仅支持 JPEG、PNG、WebP 和 GIF 原图")
        return ChatImage(mimeType, bytes, createImagePreview(bytes))
    }

    private fun createImagePreview(bytes: ByteArray): ByteArray {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
        if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return byteArrayOf()
        var sample = 1
        while (bounds.outWidth / sample > 960 || bounds.outHeight / sample > 960) sample *= 2
        val options = BitmapFactory.Options().apply { inSampleSize = sample; inPreferredConfig = Bitmap.Config.RGB_565 }
        val bitmap = BitmapFactory.decodeByteArray(bytes, 0, bytes.size, options) ?: return byteArrayOf()
        return try {
            val preview = if (bitmap.width <= 480 && bitmap.height <= 480) bitmap else {
                val scale = minOf(480f / bitmap.width, 480f / bitmap.height)
                Bitmap.createScaledBitmap(bitmap, (bitmap.width * scale).toInt().coerceAtLeast(1),
                    (bitmap.height * scale).toInt().coerceAtLeast(1), true)
            }
            try {
                ByteArrayOutputStream().use { output ->
                    if (preview.compress(Bitmap.CompressFormat.JPEG, 72, output)) output.toByteArray() else byteArrayOf()
                }
            } finally { if (preview !== bitmap) preview.recycle() }
        } finally { bitmap.recycle() }
    }

    private fun detectImageMimeType(bytes: ByteArray): String? {
        if (bytes.size >= 8 && bytes.copyOfRange(0, 8).contentEquals(byteArrayOf(0x89.toByte(), 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a))) return "image/png"
        if (bytes.size >= 2 && bytes[0] == 0xff.toByte() && bytes[1] == 0xd8.toByte()) return "image/jpeg"
        if (bytes.size >= 4 && String(bytes, 0, 4, Charsets.US_ASCII) == "GIF8") return "image/gif"
        if (bytes.size >= 12 && String(bytes, 0, 4, Charsets.US_ASCII) == "RIFF" && String(bytes, 8, 4, Charsets.US_ASCII) == "WEBP") return "image/webp"
        return null
    }

    fun cancelMessage() { _state.value.pendingRequestId?.let(socket::cancelChat) }

    fun bindQq(qq: String, pairingToken: String) {
        if (_state.value.isBusy || _state.value.account?.qqUserId != null) return
        if (_state.value.connectionState != ConnectionState.Ready) { notice("请先重新连接服务器"); return }
        if (!Regex("^\\d{5,12}$").matches(qq.trim())) { notice("QQ 号格式不正确"); return }
        if (!TOKEN_PATTERN.matches(pairingToken.trim())) { notice("请复制控制台中的 43 位一次性绑定码"); return }
        _state.value = _state.value.copy(isBusy = true, notice = null)
        armTimeout()
        socket.bindQq(qq.trim(), pairingToken.trim())
    }

    fun logout() {
        if (loggingOut) return
        loggingOut = true
        _state.value = _state.value.copy(isBusy = true, notice = null)
        if (!socket.logout()) { finishLogout(); return }
        operationTimeout?.cancel()
        operationTimeout = viewModelScope.launch { delay(8_000); finishLogout() }
    }

    override fun onLoggedOut() = finishLogout()

    private fun finishLogout() {
        loggingOut = false
        retryPayload = null
        operationTimeout?.cancel()
        store.clearSession()
        _state.value = _state.value.copy(screen = AnoScreen.Login, account = null, session = null,
            messages = emptyList(), pendingRequestId = null, isBusy = false, notice = "已退出当前账号")
        socket.close()
    }

    fun toggleLargeText() {
        val enabled = !_state.value.largeText
        store.saveLargeText(enabled)
        _state.value = _state.value.copy(largeText = enabled)
    }

    fun clearNotice(expected: String? = null) {
        if (expected == null || _state.value.notice == expected) _state.value = _state.value.copy(notice = null)
    }

    override fun onStateChanged(state: ConnectionState) {
        val current = _state.value
        val disconnected = state == ConnectionState.Disconnected
        val interruptedPasswordReset = disconnected && passwordResetRequestId != null
        val interruptedRetry = retryPayload?.takeIf { it.requestId == current.pendingRequestId }
        if (disconnected && interruptedRetry != null) {
            retryPayload = interruptedRetry.copy(needsConfirmation = true)
        }
        if (disconnected) operationTimeout?.cancel()
        if (interruptedPasswordReset) passwordResetRequestId = null
        _state.value = current.copy(
            connectionState = state,
            adminEnrollmentPendingUntil = if (disconnected) null else current.adminEnrollmentPendingUntil,
            adminEnrollmentBusy = if (disconnected) false else current.adminEnrollmentBusy,
            protocolReady = if (disconnected || state == ConnectionState.Connecting) false else current.protocolReady,
            isBusy = if (disconnected) false else current.isBusy,
            pendingRequestId = if (disconnected) null else current.pendingRequestId,
            messages = if (disconnected) markMessage(
                current.messages,
                current.pendingRequestId,
                "连接中断，结果未知；未自动重发",
                retryable = interruptedRetry != null,
                retryNeedsConfirmation = interruptedRetry != null
            ) else current.messages,
            notice = when {
                disconnected && current.pendingRequestId != null -> "连接中断，本轮结果未知；请确认后再重试"
                interruptedPasswordReset -> "重置请求连接中断，结果未知。请尝试用新密码登录；若失败，请联系管理员重新生成恢复码。"
                else -> current.notice
            }
        )
        if (disconnected) clearAdminEnrollment()
        if (disconnected && loggingOut) finishLogout()
    }

    override fun onHello(
        registrationEnabled: Boolean,
        protocol: Int,
        maxTextChars: Int,
        adminEnrollmentEnabled: Boolean,
        imageInputEnabled: Boolean,
        maxMessageBytes: Long,
        availableModelGroups: List<String>,
        defaultModelGroup: String,
        drawImageEnabled: Boolean,
        passwordResetEnabled: Boolean
    ) {
        if (protocol != 3) {
            socket.close()
            notice("服务器协议 v$protocol 不兼容，请使用协议 v3")
            return
        }
        _state.value = _state.value.copy(protocolReady = true, registrationEnabled = registrationEnabled,
            passwordResetEnabled = passwordResetEnabled,
            adminEnrollmentEnabled = adminEnrollmentEnabled, adminEnrollmentPendingUntil = null,
            maxTextChars = maxTextChars, imageInputEnabled = imageInputEnabled, maxMessageBytes = maxMessageBytes,
            availableModelGroups = availableModelGroups,
            selectedModelGroup = _state.value.selectedModelGroup.takeIf { it in availableModelGroups } ?: defaultModelGroup,
            drawImageEnabled = drawImageEnabled, allowDrawThisTurn = false,
            selectedImages = emptyList(), imageProcessing = false,
            authMode = when {
                _state.value.authMode == AuthMode.PasswordReset && passwordResetEnabled -> AuthMode.PasswordReset
                _state.value.authMode == AuthMode.Register && registrationEnabled -> AuthMode.Register
                else -> AuthMode.Login
            })
        val token = store.getSessionToken()
        if (token.isNotBlank()) {
            resumingSession = true
            _state.value = _state.value.copy(isBusy = true, connectionState = ConnectionState.Authenticating, notice = null)
            armTimeout()
            socket.resume(token, deviceLabel)
        } else {
            _state.value = _state.value.copy(screen = AnoScreen.Login, isBusy = false, notice = null, account = null, session = null)
        }
    }

    override fun onPasswordResetCompleted(requestId: String?) {
        if (requestId == null || requestId != passwordResetRequestId) return
        passwordResetRequestId = null
        operationTimeout?.cancel()
        _state.value = _state.value.copy(authMode = AuthMode.Login, isBusy = false,
            notice = "密码已重置，请使用新密码登录。连接关闭后点重新连接即可继续。")
    }


    override fun onAuthenticated(result: AnoAuthResult) {
        operationTimeout?.cancel()
        resumingSession = false
        val sameAccount = _state.value.account?.id == result.account.id
        if (!sameAccount) retryPayload = null
        store.saveSession(result)
        _state.value = _state.value.copy(screen = AnoScreen.Chat, account = result.account, session = result.session,
            messages = if (sameAccount) _state.value.messages else emptyList(), isBusy = false, notice = null,
            connectionState = ConnectionState.Ready)
    }

    override fun onAdminEnrollmentPending(requestId: String?, expiresAt: Long) {
        if (requestId == null || requestId != adminEnrollmentRequestId) return
        adminEnrollmentTimeout?.cancel()
        adminEnrollmentTimeout = null
        adminEnrollmentRequestId = null
        _state.value = _state.value.copy(adminEnrollmentPendingUntil = expiresAt, adminEnrollmentBusy = false,
            notice = "授权申请已发送，请从插件服务器控制台复制一次性授权码")
    }

    override fun onAdminEnrollmentCompleted(requestId: String?, account: AnoAccount) {
        if (requestId == null || requestId != adminEnrollmentConfirmId) return
        adminEnrollmentTimeout?.cancel()
        adminEnrollmentTimeout = null
        adminEnrollmentConfirmId = null
        if (account.id != _state.value.account?.id || account.role != "admin") {
            _state.value = _state.value.copy(adminEnrollmentBusy = false, adminEnrollmentPendingUntil = null,
                notice = "服务器返回的管理员身份信息无效，请重新登录确认")
            return
        }
        store.updateAccount(account)
        _state.value = _state.value.copy(account = account, adminEnrollmentBusy = false,
            adminEnrollmentPendingUntil = null, notice = "管理员身份已启用；可使用服务端开放的只读工具")
    }

    override fun onAdminEnrollmentAlreadyAdmin(requestId: String?, account: AnoAccount) {
        if (requestId == null || (requestId != adminEnrollmentRequestId && requestId != adminEnrollmentConfirmId)) return
        adminEnrollmentTimeout?.cancel()
        adminEnrollmentTimeout = null
        adminEnrollmentRequestId = null
        adminEnrollmentConfirmId = null
        if (account.id == _state.value.account?.id && account.role == "admin") {
            store.updateAccount(account)
            _state.value = _state.value.copy(account = account, adminEnrollmentBusy = false,
                adminEnrollmentPendingUntil = null, notice = "当前账号已是管理员")
        } else clearAdminEnrollment("服务器返回的管理员身份信息无效，请重新登录确认")
    }

    override fun onRoleChanged(account: AnoAccount) {
        if (account.id != _state.value.account?.id) return
        store.updateAccount(account)
        val promoted = account.role == "admin"
        val completedHere = promoted && adminEnrollmentConfirmId != null
        clearAdminEnrollment()
        _state.value = _state.value.copy(account = account, adminEnrollmentBusy = false,
            adminEnrollmentPendingUntil = null,
            notice = when {
                completedHere -> "管理员身份已启用；可使用服务端开放的只读工具"
                promoted -> "此账号已在其他设备完成管理员授权"
                else -> "此账号的管理员身份已被撤销"
            })
    }

    override fun onAccountUpdated(account: AnoAccount) {
        operationTimeout?.cancel()
        val changed = account.qqUserId != _state.value.account?.qqUserId
        if (changed) retryPayload = null
        store.updateAccount(account)
        _state.value = _state.value.copy(account = account, isBusy = false,
            messages = if (changed) emptyList() else _state.value.messages,
            notice = if (changed) "QQ 绑定成功，后续对话使用共享记忆" else "账号状态已更新")
    }

    override fun onChatStarted(requestId: String) {
        if (_state.value.pendingRequestId == requestId) clearNotice()
    }

    override fun onChatImage(requestId: String, mimeType: String, bytes: ByteArray, caption: String?) {
        if (_state.value.pendingRequestId != requestId) return
        generatedImageJobs.getOrPut(requestId) { mutableListOf() }.add(viewModelScope.async(Dispatchers.Default) {
            ChatImage(mimeType, bytes, createImagePreview(bytes), caption)
        })
    }

    override fun onChatDone(requestId: String, text: String, format: String, saved: Boolean, metrics: ChatMetrics?) {
        if (_state.value.pendingRequestId != requestId) return
        viewModelScope.launch {
            val images = takeGeneratedImages(requestId)
            val current = _state.value
            if (current.pendingRequestId != requestId) return@launch
            retryPayload = null
            _state.value = current.copy(messages = current.messages + ChatItem(
                requestId, ChatRole.Assistant, text, format, saved, images = images, metrics = metrics
            ), pendingRequestId = null, notice = null)
        }
    }

    override fun onChatCancelled(requestId: String) {
        if (_state.value.pendingRequestId != requestId) return
        viewModelScope.launch {
            val images = takeGeneratedImages(requestId)
            val current = _state.value
            if (current.pendingRequestId != requestId) return@launch
            retryPayload = retryPayload?.takeIf { it.requestId == requestId }?.copy(needsConfirmation = true)
            val messageList = markMessage(
                current.messages, requestId, "已停止生成",
                retryable = retryPayload?.requestId == requestId,
                retryNeedsConfirmation = true
            ) + generatedImageMessage(requestId, images)
            _state.value = current.copy(pendingRequestId = null, messages = messageList,
                notice = "已停止生成")
        }
    }

    override fun onError(requestId: String?, code: String, message: String?) {
        if (loggingOut) { finishLogout(); return }
        if (requestId != null && requestId == passwordResetRequestId) {
            passwordResetRequestId = null
            operationTimeout?.cancel()
            _state.value = _state.value.copy(isBusy = false, notice = message ?: userMessage(code))
            return
        }
        if (requestId != null && requestId in setOf(adminEnrollmentRequestId, adminEnrollmentConfirmId)) {
            adminEnrollmentTimeout?.cancel()
            adminEnrollmentTimeout = null
            adminEnrollmentRequestId = null
            adminEnrollmentConfirmId = null
            _state.value = _state.value.copy(adminEnrollmentBusy = false,
                adminEnrollmentPendingUntil = if (code == "invalid_admin_code") _state.value.adminEnrollmentPendingUntil else null,
                notice = message ?: userMessage(code))
            return
        }
        if (code == "server_access_rotated") { onInvalidated(code); return }
        val readable = message ?: userMessage(code)
        if (code in setOf("session_expired", "session_revoked", "authentication_required")) { onInvalidated(code); return }
        if (code == "server_access_rejected") {
            socket.close()
            _state.value = _state.value.copy(screen = AnoScreen.Setup, notice = readable)
            return
        }
        if (code == "authentication_failed") {
            operationTimeout?.cancel()
            val resumeFailed = resumingSession
            resumingSession = false
            store.clearSession()
            _state.value = _state.value.copy(screen = AnoScreen.Login, account = null, session = null, isBusy = false,
                connectionState = ConnectionState.Connected, notice = if (resumeFailed) "保存的登录已失效，请用密码重新登录" else "用户名或密码错误")
            return
        }
        val current = _state.value
        if (requestId != null && requestId == current.pendingRequestId) {
            if (code == "request_already_finishing") { notice("回复正在保存，请稍候"); return }
            val canRetry = retryPayload?.requestId == requestId && isRetryableFailure(code)
            val needsConfirmation = canRetry && isUncertainFailure(code)
            retryPayload = if (canRetry) retryPayload?.copy(needsConfirmation = needsConfirmation) else null
            viewModelScope.launch {
                val images = takeGeneratedImages(requestId)
                val now = _state.value
                if (now.pendingRequestId != requestId) return@launch
                _state.value = now.copy(
                    pendingRequestId = null,
                    messages = markMessage(now.messages, requestId, readable, canRetry, needsConfirmation)
                        + generatedImageMessage(requestId, images),
                    notice = readable
                )
            }
        } else {
            operationTimeout?.cancel()
            _state.value = current.copy(isBusy = false,
                connectionState = if (current.connectionState == ConnectionState.Authenticating) ConnectionState.Connected else current.connectionState,
                notice = readable)
        }
    }

    override fun onInvalidated(code: String) {
        operationTimeout?.cancel()
        retryPayload = null
        val rotated = code == "server_access_rotated"
        if (!rotated) store.clearSession()
        socket.close()
        _state.value = _state.value.copy(screen = if (rotated) AnoScreen.Setup else AnoScreen.Login,
            account = null, session = null, pendingRequestId = null, isBusy = false,
            notice = if (rotated) "服务器接入码已更换，请填写新码；账号登录会保留" else "当前登录已失效，请重新登录")
    }

    private fun armTimeout() {
        operationTimeout?.cancel()
        operationTimeout = viewModelScope.launch {
            delay(35_000)
            socket.close()
            notice("操作超时，请重新连接后再试")
        }
    }

    private suspend fun takeGeneratedImages(requestId: String): List<ChatImage> =
        generatedImageJobs.remove(requestId)?.awaitAll().orEmpty()

    private fun generatedImageMessage(requestId: String, images: List<ChatImage>): List<ChatItem> =
        if (images.isEmpty()) emptyList() else listOf(
            ChatItem("generated-$requestId", ChatRole.Assistant, "图片已生成。", images = images)
        )

    private fun markMessage(
        messages: List<ChatItem>,
        id: String?,
        reason: String,
        retryable: Boolean = false,
        retryNeedsConfirmation: Boolean = false
    ): List<ChatItem> =
        if (id == null) messages else messages.map {
            if (it.role == ChatRole.User && it.id == id) it.copy(
                failed = true,
                statusText = reason,
                retryable = retryable,
                retryNeedsConfirmation = retryNeedsConfirmation
            ) else it
        }

    private fun isRetryableFailure(code: String): Boolean = code in setOf(
        "generation_failed", "request_failed", "request_timeout", "memory_save_failed",
        "busy", "server_busy", "rate_limited", "image_upload_timeout", "invalid_image_upload_state"
    )

    private fun isUncertainFailure(code: String): Boolean = code in setOf(
        "request_failed", "request_timeout", "memory_save_failed"
    )

    private fun notice(text: String) { _state.value = _state.value.copy(notice = text, isBusy = false) }

    private fun userMessage(code: String): String = when (code) {
        "invalid_admin_code" -> "授权码不正确，请检查控制台中的一次性授权码"
        "invalid_admin_challenge" -> "授权申请已失效，请重新申请"
        "admin_challenge_expired" -> "授权码已过期，请重新申请"
        "admin_challenge_locked" -> "授权码错误次数过多，请重新申请"
        "admin_enrollment_unavailable" -> "服务端暂时无法发起授权，请稍后再试"
        "admin_config_write_failed" -> "管理员身份未能保存，请检查服务端配置文件"
        "account_daily_limit", "server_daily_limit" -> "今日对话次数已达上限"
        "account_connection_limit" -> "在线设备数量已达上限"
        "duplicate_request_id" -> "这条消息已经提交过，请不要重复发送"
        "rate_limited", "handshake_rate_limited" -> "操作太频繁，请稍后再连接"
        "busy", "server_busy", "authentication_busy" -> "服务器繁忙，请稍后再试"
        "unsafe_model_output" -> "这次回复未通过安全检查"
        "content_blocked" -> "这条消息未通过内容审核"
        "image_input_unavailable" -> "服务器暂不支持图片，请检查 WebSocket 图片接收配置"
        "invalid_image_input" -> "图片格式无效，请重新选择图片"
        "message_too_large" -> "原图未压缩发送，但整条消息超过服务端 WebSocket 帧上限；请调高服务端 max_message_bytes 或减少本条图片"
        "generation_failed", "request_failed" -> "本次生成失败，请稍后再试"
        "request_timeout" -> "等待回复超时，请确认后再重试"
        "memory_save_failed" -> "回复未能保存到记忆，请稍后再试"
        "account_changed" -> "账号绑定状态已改变，请重新发送消息"
        "invalid_recovery_code" -> "恢复码无效、已过期或已使用，请联系管理员重新生成"
        "invalid_password" -> "新密码不符合服务端要求"
        "invalid_username" -> "用户名格式不正确"
        "registration_disabled" -> "服务器已关闭注册，请登录已有账号"
        "username_taken" -> "用户名已被使用，请换一个"
        "server_access_rejected" -> "服务器接入码无效，请填写控制台中的新码"
        "server_access_forbidden" -> "服务器拒绝了连接，请检查代理和访问配置"
        "connection_failed" -> "连接失败，请检查服务器地址、网络和 TLS 证书"
        "authentication_timeout" -> "登录等待超时，请重新连接"
        "not_connected" -> "连接已断开，请重新连接"
        else -> "请求未完成：$code"
    }

    override fun onCleared() {
        adminEnrollmentTimeout?.cancel()
        socket.close()
        super.onCleared()
    }

    companion object {
        private val TOKEN_PATTERN = Regex("^[A-Za-z0-9_-]{43}$")
    }
}
