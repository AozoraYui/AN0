package com.ai.plugin.ano.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.IntrinsicSize
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.ContentCopy
import androidx.compose.material3.ColorScheme
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.LinkAnnotation
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextLinkStyles
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.withLink
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import android.content.ClipData
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.commonmark.ext.gfm.tables.TableBlock
import org.commonmark.ext.gfm.tables.TableCell
import org.commonmark.ext.gfm.tables.TableHead
import org.commonmark.ext.gfm.tables.TableRow
import org.commonmark.node.BlockQuote
import org.commonmark.node.BulletList
import org.commonmark.node.Code
import org.commonmark.node.Emphasis
import org.commonmark.node.FencedCodeBlock
import org.commonmark.node.HardLineBreak
import org.commonmark.node.Heading
import org.commonmark.node.HtmlBlock
import org.commonmark.node.HtmlInline
import org.commonmark.node.Image
import org.commonmark.node.IndentedCodeBlock
import org.commonmark.node.Link
import org.commonmark.node.Node
import org.commonmark.node.OrderedList
import org.commonmark.node.Paragraph
import org.commonmark.node.SoftLineBreak
import org.commonmark.node.StrongEmphasis
import org.commonmark.node.ThematicBreak
import org.commonmark.node.Text as MarkdownLiteral

@Composable
fun MarkdownText(markdown: String, modifier: Modifier = Modifier, largeText: Boolean = false) {
    val document = remember(markdown) { parseMarkdown(markdown) }
    SelectionContainer(modifier) {
        MarkdownBlocks(document, largeText)
    }
}

@Composable
private fun MarkdownBlocks(parent: Node, largeText: Boolean, depth: Int = 0) {
    if (depth > 24) return
    Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
        parent.children().forEach { node ->
            when (node) {
                is Paragraph -> MarkdownInline(node, largeText)
                is Heading -> MarkdownInline(node, largeText, node.level)
                is FencedCodeBlock -> CodeBlock(node.literal.trimEnd('\n'), node.info.substringBefore(' '))
                is IndentedCodeBlock -> CodeBlock(node.literal.trimEnd('\n'), "")
                is BlockQuote -> Row(Modifier.fillMaxWidth().height(IntrinsicSize.Min)) {
                    Box(Modifier.width(3.dp).fillMaxHeight().background(MaterialTheme.colorScheme.primary))
                    Spacer(Modifier.width(12.dp))
                    Box(Modifier.weight(1f)) { MarkdownBlocks(node, largeText, depth + 1) }
                }
                is BulletList, is OrderedList -> Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    val start = (node as? OrderedList)?.markerStartNumber ?: 1
                    node.children().forEachIndexed { index, item ->
                        Row(Modifier.fillMaxWidth()) {
                            Text(if (node is OrderedList) "${start + index}." else "•",
                                modifier = Modifier.width(30.dp),
                                style = MaterialTheme.typography.bodyLarge,
                                fontSize = if (largeText) 18.sp else 16.sp)
                            Box(Modifier.weight(1f)) { MarkdownBlocks(item, largeText, depth + 1) }
                        }
                    }
                }
                is TableBlock -> MarkdownTable(node, largeText)
                is ThematicBreak -> HorizontalDivider()
                is HtmlBlock -> Text(node.literal, style = MaterialTheme.typography.bodyMedium)
                else -> MarkdownBlocks(node, largeText, depth + 1)
            }
        }
    }
}

@Composable
private fun MarkdownInline(node: Node, largeText: Boolean, heading: Int = 0) {
    val colors = MaterialTheme.colorScheme
    val text = remember(node, colors) { inlineMarkdown(node, colors) }
    Text(
        text = text,
        color = colors.onSurface,
        fontSize = when (heading) { 1 -> 26.sp; 2 -> 22.sp; 3, 4, 5, 6 -> 19.sp; else -> if (largeText) 18.sp else 16.sp },
        lineHeight = when (heading) { 1 -> 34.sp; 2 -> 30.sp; else -> if (largeText) 28.sp else 25.sp },
        fontWeight = if (heading > 0) FontWeight.SemiBold else FontWeight.Normal,
        modifier = Modifier.fillMaxWidth()
    )
}

private fun inlineMarkdown(parent: Node, colors: ColorScheme): AnnotatedString = buildAnnotatedString {
    fun appendNodes(node: Node, depth: Int = 0) {
        if (depth > 32) return
        node.children().forEach { child ->
            when (child) {
                is MarkdownLiteral -> append(child.literal)
                is SoftLineBreak, is HardLineBreak -> append('\n')
                is StrongEmphasis -> withStyle(SpanStyle(fontWeight = FontWeight.Bold)) { appendNodes(child, depth + 1) }
                is Emphasis -> withStyle(SpanStyle(fontStyle = FontStyle.Italic)) { appendNodes(child, depth + 1) }
                is Code -> withStyle(SpanStyle(fontFamily = FontFamily.Monospace,
                    background = colors.primaryContainer.copy(alpha = 0.5f), color = colors.primary)) { append(child.literal) }
                is Link -> {
                    val url = safeMarkdownUrl(child.destination)
                    if (url != null) withLink(LinkAnnotation.Url(url,
                        TextLinkStyles(style = SpanStyle(color = colors.primary, textDecoration = TextDecoration.Underline)))) {
                        appendNodes(child, depth + 1)
                    } else appendNodes(child, depth + 1)
                }
                is Image -> { append("[图片："); appendNodes(child, depth + 1); append(']') }
                is HtmlInline -> append(child.literal)
                else -> appendNodes(child, depth + 1)
            }
        }
    }
    appendNodes(parent)
}

@Composable
private fun CodeBlock(code: String, language: String) {
    val clipboard = LocalClipboard.current
    val scope = rememberCoroutineScope()
    var copied by remember(code) { mutableStateOf(false) }
    LaunchedEffect(copied) { if (copied) { delay(1800); copied = false } }
    Surface(
        modifier = Modifier.fillMaxWidth(),
        color = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.45f),
        shape = MaterialTheme.shapes.medium,
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant)
    ) {
        Column {
            Row(Modifier.fillMaxWidth().padding(start = 14.dp, end = 4.dp),
                verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.SpaceBetween) {
                Text(language.ifBlank { "代码" }, style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                IconButton(onClick = { scope.launch {
                    clipboard.setClipEntry(ClipEntry(ClipData.newPlainText("ANO 代码", code)))
                    copied = true
                } }) {
                    Icon(if (copied) Icons.Outlined.Check else Icons.Outlined.ContentCopy,
                        contentDescription = if (copied) "已复制" else "复制代码")
                }
            }
            Text(code, modifier = Modifier.horizontalScroll(rememberScrollState()).padding(14.dp),
                fontFamily = FontFamily.Monospace, fontSize = 13.sp, lineHeight = 21.sp,
                color = MaterialTheme.colorScheme.onSurface)
        }
    }
}

@Composable
private fun MarkdownTable(table: TableBlock, largeText: Boolean) {
    val rows = remember(table) {
        table.children().flatMap { it.children() }.filterIsInstance<TableRow>().toList()
    }
    Column(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState())) {
        rows.forEach { row ->
            val header = row.parent is TableHead
            Row(Modifier.background(if (header) MaterialTheme.colorScheme.primaryContainer.copy(alpha = 0.4f) else Color.Transparent)) {
                row.children().filterIsInstance<TableCell>().forEach { cell ->
                    Box(Modifier.width(152.dp).padding(10.dp)) {
                        MarkdownInline(cell, largeText)
                    }
                }
            }
            HorizontalDivider(Modifier.width((rows.firstOrNull()?.children()?.count() ?: 1).times(152).dp))
        }
    }
}
