package com.ai.plugin.ano.ui

import org.commonmark.Extension
import org.commonmark.ext.gfm.tables.TablesExtension
import org.commonmark.node.Node
import org.commonmark.parser.Parser
import java.net.URI

private val parser = Parser.builder().extensions(listOf<Extension>(TablesExtension.create())).build()

internal fun parseMarkdown(source: String): Node = parser.parse(source.take(64_000))

internal fun Node.children(): Sequence<Node> = sequence {
    var child = firstChild
    while (child != null) {
        yield(child)
        child = child.next
    }
}

internal fun safeMarkdownUrl(destination: String): String? = try {
    val uri = URI(destination)
    if (uri.scheme?.lowercase() in setOf("http", "https") && !uri.host.isNullOrBlank() && uri.rawUserInfo == null) {
        uri.toASCIIString()
    } else null
} catch (_: Exception) { null }
