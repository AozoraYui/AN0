package com.ai.plugin.ano.data

import okhttp3.OkHttpClient
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.io.ByteArrayOutputStream
import java.util.Base64
import java.io.File
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.Executor

class AnoSocketTest {
    private class SerialCallbacks : Executor {
        private val queue = LinkedBlockingQueue<Runnable>()
        override fun execute(command: Runnable) { queue.add(command) }
        fun until(condition: () -> Boolean) {
            val end = System.nanoTime() + TimeUnit.SECONDS.toNanos(8)
            while (!condition() && System.nanoTime() < end) queue.poll(100, TimeUnit.MILLISECONDS)?.run()
            assertTrue("Timed out waiting for WebSocket event", condition())
        }
        fun drain() { while (true) (queue.poll() ?: break).run() }
    }

    private class Recorder : AnoSocket.Listener {
        val states = mutableListOf<ConnectionState>()
        val errors = mutableListOf<String>()
        var hello = false
        var adminEnrollmentEnabled = false
        var imageInputEnabled = false
        var modelGroups = emptyList<String>()
        var defaultModelGroup = "flash"
        var drawImageEnabled = false
        var receivedImage: ChatImage? = null
        var passwordResetEnabled = false
        var maxMessageBytes = 0L
        var adminPendingUntil: Long? = null
        var adminCompleted: AnoAccount? = null
        var roleChanged: AnoAccount? = null
        var authenticated: AnoAuthResult? = null
        var answer = ""
        var metrics: ChatMetrics? = null
        var account: AnoAccount? = null
        var loggedOut = false
        var passwordResetCompleted: String? = null
        override fun onStateChanged(state: ConnectionState) { states += state }
        override fun onHello(registrationEnabled: Boolean, protocol: Int, maxTextChars: Int, adminEnrollmentEnabled: Boolean,
                             imageInputEnabled: Boolean, maxMessageBytes: Long, availableModelGroups: List<String>,
                             defaultModelGroup: String, drawImageEnabled: Boolean, passwordResetEnabled: Boolean) {
            hello = protocol == 3; this.adminEnrollmentEnabled = adminEnrollmentEnabled
            this.imageInputEnabled = imageInputEnabled; this.maxMessageBytes = maxMessageBytes
            this.modelGroups = availableModelGroups; this.defaultModelGroup = defaultModelGroup
            this.passwordResetEnabled = passwordResetEnabled
            this.drawImageEnabled = drawImageEnabled
        }
        override fun onAuthenticated(result: AnoAuthResult) { authenticated = result }
        override fun onAccountUpdated(account: AnoAccount) { this.account = account }
        override fun onAdminEnrollmentPending(requestId: String?, expiresAt: Long) { adminPendingUntil = expiresAt }
        override fun onAdminEnrollmentCompleted(requestId: String?, account: AnoAccount) { adminCompleted = account }
        override fun onAdminEnrollmentAlreadyAdmin(requestId: String?, account: AnoAccount) { this.account = account }
        override fun onRoleChanged(account: AnoAccount) { roleChanged = account }
        override fun onPasswordResetCompleted(requestId: String?) { passwordResetCompleted = requestId }
        override fun onChatStarted(requestId: String) {}
        override fun onChatImage(requestId: String, mimeType: String, bytes: ByteArray, caption: String?) {
            receivedImage = ChatImage(mimeType, bytes, caption = caption)
        }
        override fun onChatDone(requestId: String, text: String, format: String, saved: Boolean, metrics: ChatMetrics?) {
            answer = text
            this.metrics = metrics
        }
        override fun onChatCancelled(requestId: String) {}
        override fun onLoggedOut() { loggedOut = true }
        override fun onError(requestId: String?, code: String, message: String?) { errors += code }

        override fun onInvalidated(code: String) {}
    }

    @Test fun submitsOneTimePasswordRecoveryOverAuthenticatedTransport() {
        val server = MockWebServer()
        val received = LinkedBlockingQueue<JSONObject>()
        server.enqueue(MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
            override fun onOpen(webSocket: WebSocket, response: Response) {
                webSocket.send("""{"type":"server.hello","protocol":3,"features":{"password_reset":true}}""")
            }
            override fun onMessage(webSocket: WebSocket, text: String) {
                val message = JSONObject(text)
                received.add(message)
                if (message.getString("type") == "account.password_reset") {
                    webSocket.send(JSONObject().put("type", "account.password_reset.completed")
                        .put("request_id", message.getString("request_id")).toString())
                }
            }
        }))
        server.start()
        val recorder = Recorder()
        val callbacks = SerialCallbacks()
        val socket = AnoSocket(recorder, callbacks)
        try {
            socket.connect(server.url("/ai-plugin/mobile").toString().replace("http://", "ws://"), "a".repeat(43))
            callbacks.until { recorder.hello }
            assertTrue(recorder.passwordResetEnabled)
            assertTrue(socket.resetPassword("reset-1", "alice", "b".repeat(43), "new-password-123"))
            callbacks.until { recorder.passwordResetCompleted != null }
            val request = received.poll(2, TimeUnit.SECONDS)!!
            assertEquals("account.password_reset", request.getString("type"))
            assertEquals("alice", request.getString("username"))
            assertEquals("b".repeat(43), request.getString("token"))
            assertEquals("new-password-123", request.getString("new_password"))
            assertEquals("reset-1", recorder.passwordResetCompleted)
        } finally { socket.close(); server.shutdown() }
    }

    @Test fun authenticatesUsingHeaderParsesNullQqAndRotatedSession() {
        val server = MockWebServer()
        val received = LinkedBlockingQueue<JSONObject>()
        server.enqueue(MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
            override fun onOpen(webSocket: WebSocket, response: Response) {
                webSocket.send("""{"type":"server.hello","protocol":3,"registration_enabled":true,"model_groups":{"default":"pro","available":["flash","pro"]},"limits":{"max_message_bytes":20971520},"features":{"image_input":true,"chat_options":true,"draw_image":true,"output_images":true,"password_reset":true}}""")
            }
            override fun onMessage(webSocket: WebSocket, text: String) {
                val message = JSONObject(text)
                received.add(message)
                when (message.getString("type")) {
                    "account.session" -> webSocket.send(JSONObject().put("type", "account.authenticated")
                        .put("account", JSONObject().put("id", "account-1").put("username", "alice").put("qq_user_id", JSONObject.NULL))
                        .put("session", JSONObject().put("id", "session-1").put("token", "b".repeat(43)).put("expires_at", 1900000000000L)).toString())
                    "chat.send" -> {
                        val requestId = message.getString("request_id")
                        webSocket.send(JSONObject().put("type", "chat.image.start").put("request_id", requestId)
                            .put("image_id", "image-1").put("mime_type", "image/png").put("size_bytes", 3).put("caption", "生成完成").toString())
                        webSocket.send(JSONObject().put("type", "chat.image.chunk").put("request_id", requestId)
                            .put("image_id", "image-1").put("offset", 0).put("data", "AQID").toString())
                        webSocket.send(JSONObject().put("type", "chat.image.end").put("request_id", requestId)
                            .put("image_id", "image-1").put("size_bytes", 3).toString())
                        webSocket.send(JSONObject().put("type", "chat.done").put("request_id", requestId)
                            .put("text", "**你好**").put("format", "markdown").put("saved", true)
                            .put("elapsed_ms", 1832)
                            .put("usage", JSONObject().put("input_tokens", 101).put("output_tokens", 27).put("incomplete", false)).toString())
                    }
                }
            }
        }))
        server.start()
        val recorder = Recorder()
        val callbacks = SerialCallbacks()
        val socket = AnoSocket(recorder, callbacks)
        try {
            socket.connect(server.url("/ai-plugin/mobile").toString().replace("http://", "ws://"), "a".repeat(43))
            callbacks.until { recorder.hello }
            assertTrue(recorder.passwordResetEnabled)
            assertTrue(recorder.imageInputEnabled)
            assertEquals(listOf("flash", "pro"), recorder.modelGroups)
            assertEquals("pro", recorder.defaultModelGroup)
            assertTrue(recorder.drawImageEnabled)
            assertEquals(20L * 1024 * 1024, recorder.maxMessageBytes)
            val handshake = server.takeRequest(3, TimeUnit.SECONDS)!!
            assertEquals("Bearer " + "a".repeat(43), handshake.getHeader("Authorization"))
            assertEquals("/ai-plugin/mobile", handshake.path)
            assertTrue(socket.resume("old-token", "ANO test"))
            callbacks.until { recorder.authenticated != null }
            assertNull(recorder.authenticated!!.account.qqUserId)
            assertEquals("user", recorder.authenticated!!.account.role)
            assertEquals("b".repeat(43), recorder.authenticated!!.session.token)
            assertTrue(socket.sendChat("request-1", "你好", listOf(ChatImage("image/jpeg", byteArrayOf(1, 2, 3))), "pro", true))
            callbacks.until { recorder.answer.isNotBlank() }
            assertEquals("**你好**", recorder.answer)
            assertEquals(101L, recorder.metrics?.inputTokens)
            assertEquals(27L, recorder.metrics?.outputTokens)
            assertEquals(1832L, recorder.metrics?.elapsedMs)
            assertFalse(recorder.metrics?.usageIncomplete ?: true)
            assertArrayEquals(byteArrayOf(1, 2, 3), recorder.receivedImage?.bytes)
            assertEquals("生成完成", recorder.receivedImage?.caption)
            assertEquals("account.session", received.poll(2, TimeUnit.SECONDS)!!.getString("type"))
            val sentChat = received.poll(2, TimeUnit.SECONDS)!!
            assertEquals("request-1", sentChat.getString("request_id"))
            assertEquals("你好", sentChat.getString("text"))
            assertEquals("pro", sentChat.getString("model_group"))
            assertTrue(sentChat.getBoolean("allow_draw"))
            val original = ByteArray(4 * 1024 * 1024) { (it % 251).toByte() }.apply { this[0] = 0xff.toByte(); this[1] = 0xd8.toByte() }
            assertTrue(socket.sendChat("large-image", "原图", listOf(ChatImage("image/jpeg", original))))
            val largeSent = received.poll(10, TimeUnit.SECONDS)!!
            val sentBytes = Base64.getDecoder().decode(largeSent.getJSONArray("images").getJSONObject(0).getString("data"))
            assertEquals("large-image", largeSent.getString("request_id"))
            assertTrue(largeSent.toString().toByteArray(Charsets.UTF_8).size < 8 * 1024 * 1024)
            assertArrayEquals(original, sentBytes)
            assertEquals("image/jpeg", sentChat.getJSONArray("images").getJSONObject(0).getString("mime_type"))
            assertEquals("AQID", sentChat.getJSONArray("images").getJSONObject(0).getString("data"))
            assertTrue(recorder.errors.isEmpty())
        } finally { socket.close(); server.shutdown() }
    }

    @Test fun sendsLargeOriginalImageInAcknowledgedChunks() {
        val server = MockWebServer()
        val original = ByteArray(10 * 1024 * 1024) { (it % 251).toByte() }
        val uploaded = ByteArrayOutputStream()
        val frameTypes = LinkedBlockingQueue<String>()
        val chunkSizes = LinkedBlockingQueue<Int>()
        val chatMessages = LinkedBlockingQueue<JSONObject>()
        server.enqueue(MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
            override fun onOpen(webSocket: WebSocket, response: Response) {
                webSocket.send("""{"type":"server.hello","protocol":3,"model_groups":{"default":"flash","available":["flash","pro"]},"limits":{"max_message_bytes":20971520,"max_image_chunk_bytes":4194304},"features":{"image_input":true,"chunked_image_upload":true,"chat_options":true,"draw_image":true}}""")
            }
            override fun onMessage(webSocket: WebSocket, text: String) {
                val message = JSONObject(text)
                val type = message.getString("type")
                frameTypes.add(type)
                when (type) {
                    "chat.image_upload.start" -> webSocket.send(JSONObject().put("type", "chat.image_upload.ready")
                        .put("request_id", message.getString("request_id")).put("upload_id", "upload-1")
                        .put("image_index", 0).put("next_offset", 0).toString())
                    "chat.image_upload.chunk" -> {
                        val chunk = Base64.getDecoder().decode(message.getString("data"))
                        if (message.getInt("offset") != uploaded.size()) return
                        uploaded.write(chunk)
                        chunkSizes.add(chunk.size)
                        if (uploaded.size() == original.size) {
                            webSocket.send(JSONObject().put("type", "chat.image_upload.completed")
                                .put("request_id", message.getString("request_id")).put("upload_id", "upload-1")
                                .put("total_bytes", uploaded.size()).toString())
                        } else {
                            webSocket.send(JSONObject().put("type", "chat.image_upload.chunk_accepted")
                                .put("request_id", message.getString("request_id")).put("upload_id", "upload-1")
                                .put("image_index", 0).put("next_offset", uploaded.size()).toString())
                        }
                    }
                    "chat.send" -> {
                        chatMessages.add(message)
                        webSocket.send(JSONObject().put("type", "chat.done").put("request_id", message.getString("request_id"))
                            .put("text", "chunked image received").put("saved", true).toString())
                    }
                }
            }
        }))
        server.start()
        val recorder = Recorder(); val callbacks = SerialCallbacks(); val socket = AnoSocket(recorder, callbacks)
        try {
            socket.connect(server.url("/ai-plugin/mobile").toString().replace("http://", "ws://"), "a".repeat(43))
            callbacks.until { recorder.hello }
            assertTrue(socket.sendChat("chunked-image", "原图", listOf(ChatImage("image/jpeg", original)), "pro", true))
            callbacks.until { recorder.answer == "chunked image received" }
            assertEquals(3, chunkSizes.size)
            assertEquals(listOf(4, 4, 2).map { it * 1024 * 1024 }, chunkSizes.toList())
            assertArrayEquals(original, uploaded.toByteArray())
            val sent = chatMessages.poll(2, TimeUnit.SECONDS)!!
            assertEquals("原图", sent.getString("text"))
            assertEquals("upload-1", sent.getString("upload_id"))
            assertEquals("pro", sent.getString("model_group"))
            assertTrue(sent.getBoolean("allow_draw"))
            assertFalse(sent.has("images"))
            assertEquals(listOf("chat.image_upload.start", "chat.image_upload.chunk", "chat.image_upload.chunk", "chat.image_upload.chunk", "chat.send"), frameTypes.toList())
        } finally { socket.close(); server.shutdown() }
    }

    @Test fun refusesImageSendWhenServerDoesNotNegotiateImageInput() {
        val server = MockWebServer()
        server.enqueue(MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
            override fun onOpen(webSocket: WebSocket, response: Response) {
                webSocket.send("""{"type":"server.hello","protocol":3,"limits":{"max_message_bytes":32768},"features":{"image_input":false}}""")
            }
        }))
        server.start()
        val recorder = Recorder(); val callbacks = SerialCallbacks(); val socket = AnoSocket(recorder, callbacks)
        try {
            socket.connect(server.url("/ai-plugin/mobile").toString().replace("http://", "ws://"), "a".repeat(43))
            callbacks.until { recorder.hello }
            assertFalse(socket.sendChat("image-1", "看图", listOf(ChatImage("image/jpeg", byteArrayOf(1, 2, 3)))))
            assertTrue(recorder.errors.contains("image_input_unavailable"))
        } finally { socket.close(); server.shutdown() }
    }

    @Test fun ignoresQueuedCallbacksFromSupersededConnection() {
        val first = MockWebServer()
        val second = MockWebServer()
        first.enqueue(MockResponse().setResponseCode(401))
        second.enqueue(MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
            override fun onOpen(webSocket: WebSocket, response: Response) {
                webSocket.send("""{"type":"server.hello","protocol":3}""")
            }
        }))
        first.start(); second.start()
        val recorder = Recorder(); val callbacks = SerialCallbacks(); val socket = AnoSocket(recorder, callbacks)
        try {
            socket.connect(first.url("/ai-plugin/mobile").toString().replace("http://", "ws://"), "a".repeat(43))
            assertNotNull(first.takeRequest(3, TimeUnit.SECONDS))
            socket.connect(second.url("/ai-plugin/mobile").toString().replace("http://", "ws://"), "a".repeat(43))
            callbacks.until { recorder.hello }
            callbacks.drain()
            assertEquals(ConnectionState.Connected, recorder.states.last())
            assertFalse(recorder.errors.contains("server_access_rejected"))
        } finally { socket.close(); first.shutdown(); second.shutdown() }
    }

    @Test(timeout = 45_000) fun integratesWithPluginRegistrationBindingChatResumeAndLogout() {
        val fixture = File("src/test/fixtures/mobile-server.mjs")
        assertTrue("Run from the ano Gradle project", fixture.isFile)
        val process = ProcessBuilder("node", fixture.absolutePath).redirectErrorStream(true).start()
        val reader = process.inputStream.bufferedReader()
        val recorder = Recorder(); val callbacks = SerialCallbacks(); val socket = AnoSocket(recorder, callbacks)
        try {
            var line: String? = null
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(15)
            while (System.nanoTime() < deadline && process.isAlive) {
                if (reader.ready()) {
                    val candidate = reader.readLine()
                    if (candidate?.startsWith("ANO_FIXTURE:") == true) { line = candidate; break }
                } else Thread.sleep(25)
            }
            assertNotNull("Plugin fixture did not start", line)
            val fixtureInfo = JSONObject(line!!.removePrefix("ANO_FIXTURE:"))
            val url = fixtureInfo.getString("url"); val access = fixtureInfo.getString("access")
            socket.connect(url, access)
            callbacks.until { recorder.hello }
            assertTrue(socket.register("ano_test", "test-password-123456789", "ANO integration"))
            callbacks.until { recorder.authenticated != null }
            val first = recorder.authenticated!!
            assertNull(first.account.qqUserId)
            assertTrue(socket.bindQq("123456789", fixtureInfo.getString("pairing")))
            callbacks.until { recorder.account?.qqUserId == "123456789" }
            assertTrue(socket.sendChat("integration-chat", "你好 ANO"))
            callbacks.until { recorder.answer.isNotBlank() }
            assertTrue(recorder.answer.contains("**连接成功**"))
            socket.close()
            recorder.hello = false; recorder.authenticated = null
            socket.connect(url, access)
            callbacks.until { recorder.hello }
            assertTrue(socket.resume(first.session.token, "ANO integration"))
            callbacks.until { recorder.authenticated != null }
            val second = recorder.authenticated!!
            assertEquals(first.session.id, second.session.id)
            assertNotEquals(first.session.token, second.session.token)
            assertEquals("123456789", second.account.qqUserId)
            assertTrue(socket.logout())
            callbacks.until { recorder.loggedOut }
            socket.close(); recorder.hello = false; recorder.authenticated = null
            socket.connect(url, access)
            callbacks.until { recorder.hello }
            assertTrue(socket.resume(second.session.token, "ANO integration"))
            callbacks.until { recorder.errors.contains("authentication_failed") }
            assertNull(recorder.authenticated)
        } finally {
            socket.close()
            process.outputStream.close()
            if (!process.waitFor(5, TimeUnit.SECONDS)) process.destroyForcibly()
        }
    }

    @Test fun requestsAdminEnrollmentAndParsesServerGrantedRole() {
        val server = MockWebServer()
        val received = LinkedBlockingQueue<JSONObject>()
        server.enqueue(MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
            override fun onOpen(webSocket: WebSocket, response: Response) {
                webSocket.send("""{"type":"server.hello","protocol":3,"features":{"admin_enrollment":true}}""")
            }
            override fun onMessage(webSocket: WebSocket, text: String) {
                val message = JSONObject(text)
                received.add(message)
                when (message.getString("type")) {
                    "admin.enrollment.request" -> webSocket.send(JSONObject()
                        .put("type", "admin.enrollment.pending")
                        .put("request_id", message.getString("request_id"))
                        .put("expires_at", 1900000000000L).toString())
                    "admin.enrollment.confirm" -> {
                        val account = JSONObject().put("id", "account-1").put("username", "alice")
                            .put("qq_user_id", JSONObject.NULL).put("role", "admin")
                        webSocket.send(JSONObject().put("type", "account.role_changed").put("account", account).toString())
                        webSocket.send(JSONObject().put("type", "admin.enrollment.completed")
                            .put("request_id", message.getString("request_id")).put("account", account).toString())
                    }
                }
            }
        }))
        server.start()
        val recorder = Recorder(); val callbacks = SerialCallbacks(); val socket = AnoSocket(recorder, callbacks)
        try {
            socket.connect(server.url("/ai-plugin/mobile").toString().replace("http://", "ws://"), "a".repeat(43))
            callbacks.until { recorder.hello }
            assertTrue(recorder.adminEnrollmentEnabled)
            assertTrue(socket.requestAdminEnrollment("enroll-request"))
            callbacks.until { recorder.adminPendingUntil != null }
            assertEquals(1900000000000L, recorder.adminPendingUntil)
            assertEquals("admin.enrollment.request", received.poll(2, TimeUnit.SECONDS)!!.getString("type"))
            assertTrue(socket.confirmAdminEnrollment("enroll-confirm", "Abcdef_12345"))
            callbacks.until { recorder.adminCompleted != null }
            assertEquals("admin", recorder.adminCompleted!!.role)
            assertEquals("admin", recorder.roleChanged?.role)
            val confirmation = received.poll(2, TimeUnit.SECONDS)!!
            assertEquals("admin.enrollment.confirm", confirmation.getString("type"))
            assertEquals("Abcdef_12345", confirmation.getString("code"))
        } finally { socket.close(); server.shutdown() }
    }

    @Test fun rejectedHandshakeReportsAccessErrorAndOfflineSendReturnsFalse() {
        val server = MockWebServer()
        server.enqueue(MockResponse().setResponseCode(401)); server.start()
        val recorder = Recorder(); val callbacks = SerialCallbacks(); val socket = AnoSocket(recorder, callbacks)
        try {
            assertFalse(socket.sendChat("offline", "hello"))
            socket.connect(server.url("/ai-plugin/mobile").toString().replace("http://", "ws://"), "a".repeat(43))
            callbacks.until { recorder.errors.contains("server_access_rejected") }
            assertEquals(ConnectionState.Disconnected, recorder.states.last())
        } finally { socket.close(); server.shutdown() }
    }
}
