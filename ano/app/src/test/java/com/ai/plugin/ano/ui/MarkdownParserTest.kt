package com.ai.plugin.ano.ui

import org.commonmark.ext.gfm.tables.TableBlock
import org.commonmark.node.*
import org.junit.Assert.*
import org.junit.Test

class MarkdownParserTest {
    private fun descendants(node: Node): List<Node> = node.children().flatMap { sequenceOf(it) + descendants(it).asSequence() }.toList()

    @Test fun handlesNestedInlineFormattingCodeAndUnicode() {
        val document = parseMarkdown("## 你好 ANO\n\n**加粗和 *斜体*** [链接](https://example.com) `a < b`\n\n```kotlin\n  val x = 1\n```")
        val nodes = descendants(document)
        assertTrue(nodes.any { it is Heading })
        assertTrue(nodes.any { it is StrongEmphasis })
        assertTrue(nodes.any { it is Emphasis })
        assertTrue(nodes.any { it is Link })
        assertEquals("a < b", nodes.filterIsInstance<Code>().single().literal)
        assertEquals("  val x = 1\n", nodes.filterIsInstance<FencedCodeBlock>().single().literal)
    }

    @Test fun supportsTableEscapesAndNestedLists() {
        val source = "| A | B |\n| --- | --- |\n| left \\| right | 中文 |\n\n3. third\n   - nested\n\n> quote"
        val nodes = descendants(parseMarkdown(source))
        assertEquals(1, nodes.filterIsInstance<TableBlock>().size)
        assertTrue(nodes.any { it is OrderedList && it.markerStartNumber == 3 })
        assertTrue(nodes.any { it is BulletList })
        assertTrue(nodes.any { it is BlockQuote })
        assertTrue(nodes.filterIsInstance<Text>().any { it.literal.contains("left | right") })
    }

    @Test fun allowsOnlyValidHttpLinksWithoutEmbeddedCredentials() {
        assertEquals("https://example.com/a?q=1", safeMarkdownUrl("https://example.com/a?q=1"))
        listOf("javascript:alert(1)", "file:///etc/passwd", "intent://settings", "data:text/html,script", "https://user:pass@example.com", "https://").forEach {
            assertNull(safeMarkdownUrl(it))
        }
    }
}
