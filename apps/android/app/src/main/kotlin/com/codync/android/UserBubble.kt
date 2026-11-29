package com.codync.android

import androidx.compose.animation.animateContentSize
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import com.codync.android.core.Attachment
import com.codync.android.core.Entry
import com.codync.android.core.ReplyQuote
import com.codync.android.core.WireJson
import com.codync.android.design.*
import com.kyant.shapes.RoundedRectangle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.decodeFromJsonElement
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonPrimitive
import java.util.UUID

/** 在原消息位置编辑停止的请求，独立维护编辑稿和提交状态。 */
@Composable
internal fun UserBubble(entry: Entry, state: AppState, store: AppStore, reply: (() -> Unit)?) {
    val context = LocalContext.current
    val focus = LocalFocusManager.current
    val scope = rememberCoroutineScope()
    val fieldFocus = remember { FocusRequester() }
    var draft by rememberSaveable(entry.id) { mutableStateOf<String?>(null) }
    var submittedText by rememberSaveable(entry.id) { mutableStateOf<String?>(null) }
    var nonce by rememberSaveable(entry.id) { mutableStateOf("") }
    var sending by remember(entry.id) { mutableStateOf(false) }
    var resent by remember(entry.id) { mutableStateOf(false) }
    var error by remember(entry.id) { mutableStateOf<String?>(null) }
    val stopped = entry.data["stoppedForResend"]?.jsonPrimitive?.booleanOrNull == true
    val replacement = entry.data.text("resentAs")
    val stage = state.bots.firstOrNull { it.id == entry.botId }?.stage
    val editable = stopped && replacement == null && !resent && stage?.archivedAt == null &&
        stage?.closedAt == null && state.mismatch == null
    val attachments = entry.data["attachments"]?.jsonArray?.map { WireJson.decodeFromJsonElement<Attachment>(it) }.orEmpty()
    val quote = entry.replyTo

    /** 两个入口都加载原文，底部输入框保持独立。 */
    fun openEditor() {
        error = null
        draft = entry.text
    }

    /** 关闭编辑并让出键盘；未提交文字只存在当前编辑器。 */
    fun closeEditor() {
        focus.clearFocus()
        draft = null
    }

    /** 连接中断后再次提交同一正文时继续使用原 ID。 */
    fun submit() {
        val text = draft?.trim() ?: return
        if (!editable || sending || (text.isEmpty() && attachments.isEmpty())) return
        if (submittedText != text) {
            submittedText = text
            nonce = UUID.randomUUID().toString()
        }
        sending = true
        error = null
        // 等待 Host 接受再关闭编辑器，失败保留输入。
        scope.launch {
            try {
                store.resendStoppedMessage(entry, text, nonce)
                resent = true
                closeEditor()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                error = failure.localizedMessage ?: "Failed to send"
            } finally {
                sending = false
            }
        }
    }

    LaunchedEffect(replacement) {
        // 其他设备已经重发时，关闭当前设备的空闲编辑器。
        if (replacement != null && draft != null && !sending) closeEditor()
    }
    Column(
        Modifier.fillMaxWidth().animateContentSize(Motion.layoutSize).padding(start = if (draft == null) 56.dp else 12.dp),
        horizontalAlignment = Alignment.End,
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        if (attachments.isNotEmpty()) AttachmentList(attachments, entry.botId, state, store)
        val text = draft
        if (text != null) {
            Column(
                Modifier.fillMaxWidth().background(Palette.bubbleUser, RoundedCornerShape(18.dp)).padding(10.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (quote != null) QuoteLine(quote.text)
                val label = tr("Edit message")
                Text(label, style = Type.footnote, color = Palette.secondary)
                PlainTextField(
                    text,
                    // 不修改底部输入框绑定和附件列表。
                    onChange = { draft = it },
                    modifier = Modifier.fillMaxWidth().focusRequester(fieldFocus)
                        .semantics { contentDescription = label }
                        .background(Palette.surface, RoundedCornerShape(10.dp)).padding(10.dp),
                    enabled = !sending,
                    minLines = 3,
                    maxLines = 8,
                )
                LaunchedEffect(Unit) {
                    // 字段挂载后再请求键盘焦点。
                    fieldFocus.requestFocus()
                }
                error?.let { Text(tr(it), style = Type.footnote, color = Palette.danger) }
                Row(Modifier.align(Alignment.End), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    SecondaryButton("Cancel", enabled = !sending, action = ::closeEditor)
                    PrimaryButton(if (sending) "Sending…" else "Send again",
                        enabled = editable && !sending && (text.isNotBlank() || attachments.isNotEmpty()), action = ::submit)
                }
            }
        } else {
            if (entry.text.isNotEmpty() || quote != null) {
                Box(Modifier.clip(RoundedRectangle(18.dp)).background(Palette.bubbleUser).contextActions(
                    reactions = reactionPick(entry, store),
                    // 普通点击只释放底部输入框的焦点。
                    onClick = { focus.clearFocus() },
                    preview = { SelectionContainer { UserText(entry.text, quote) } },
                ) { messageMenu(context, entry, reply, null, if (editable) ::openEditor else null) }) {
                    UserText(entry.text, quote)
                }
            }
            if (stopped) {
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
                    Text(tr("Stopped."), style = Type.footnote, color = Palette.secondary)
                    if (editable) SecondaryButton(action = ::openEditor) {
                        Row(horizontalArrangement = Arrangement.spacedBy(5.dp), verticalAlignment = Alignment.CenterVertically) {
                            Symbol("pencil", size = 12.dp)
                            Text(tr("Edit and resend"))
                        }
                    }
                }
            } else SendStatusLine(entry.status)
        }
    }
}

/** 呈现用户正文和原引用，菜单预览与气泡复用。 */
@Composable internal fun UserText(text: String, quote: ReplyQuote? = null) {
    Column(Modifier.background(Palette.bubbleUser).padding(horizontal = 16.dp, vertical = 10.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        if (quote != null) QuoteLine(quote.text)
        if (text.isNotEmpty()) Text(text, style = Type.body, color = Palette.text)
    }
}
