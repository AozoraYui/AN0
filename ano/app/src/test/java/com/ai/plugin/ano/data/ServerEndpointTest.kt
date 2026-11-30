package com.ai.plugin.ano.data

import org.junit.Assert.*
import org.junit.Test

class ServerEndpointTest {
    @Test fun canonicalizesDefaultPathPortAndHost() {
        assertEquals("wss://example.com/ai-plugin/mobile", normalizeServerUrl(" wss://EXAMPLE.com:443/ "))
        assertEquals("ws://127.0.0.1:8700/ai-plugin/mobile", normalizeServerUrl("ws://127.0.0.1:8700"))
        assertEquals("wss://1.13.179.251:8700/ai-plugin/mobile", normalizeServerUrl("wss://1.13.179.251:8700"))
        assertEquals("wss://example.com/custom/path", normalizeServerUrl("wss://example.com/custom/path/"))
        assertEquals("ws://[::1]:8700/ai-plugin/mobile", normalizeServerUrl("ws://[::1]:8700"))
    }

    @Test fun rejectsCredentialQueriesBadPortsAndUnencryptedRemoteHosts() {
        listOf("http://example.com", "wss://", "wss://example.com:99999", "wss://user:pass@example.com",
            "wss://example.com?token=secret", "wss://example.com#token", "ws://192.168.1.2:8700", "ws://public.example.com")
            .forEach { url ->
                assertThrows("Accepted invalid endpoint: $url", IllegalArgumentException::class.java) { normalizeServerUrl(url) }
            }
    }

    @Test fun responseAndRequestHaveDifferentListKeys() {
        val user = ChatItem("same-request-id", ChatRole.User, "你好")
        val assistant = ChatItem("same-request-id", ChatRole.Assistant, "你好")
        assertNotEquals(user.key, assistant.key)
    }
}
