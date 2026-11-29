import CodyncKit
import SwiftUI

/// 显示用户消息与停止状态，并在同一位置编辑原文。
struct UserBubble: View {
    let entry: Entry
    var reply: (() -> Void)?
    @Environment(BotStore.self) private var model

    @State private var draft: String?
    @State private var sending = false
    @State private var resent = false
    @State private var error: String?
    @State private var nonce = UUID().uuidString
    @State private var submittedText: String?
    @FocusState private var focused: Bool

    /// 阶段群以当前只读状态为准，重发资格由 Host 同步。
    private var editable: Bool {
        let stage = model.bots[entry.botId]?.stage
        return entry.data.stoppedForResend == true && entry.data.resentAs == nil && !resent
            && stage?.archivedAt == nil && stage?.closedAt == nil && model.mismatch == nil
    }

    /// 停止行紧随气泡，编辑期间附件与原引用仍可见。
    var body: some View {
        VStack(alignment: .trailing, spacing: 4) {
            if let attachments = entry.data.attachments, !attachments.isEmpty {
                AttachmentList(attachments: attachments, botId: entry.botId)
            }
            if draft != nil {
                editor
            } else {
                if !(entry.data.text ?? "").isEmpty || entry.data.replyTo != nil { text }
                status
            }
        }
        .frame(maxWidth: .infinity, alignment: .trailing)
        .padding(.leading, draft == nil ? 56 : 16)
        .onChange(of: entry.data.resentAs) {
            // 其他设备已重发时收起当前编辑器；本次提交由任务自身收尾。
            if entry.data.resentAs != nil && !sending { closeEditor() }
        }
    }

    /// 长按菜单与停止行按钮进入同一个编辑状态。
    private var text: some View {
        VStack(alignment: .leading, spacing: 4) {
            if let quote = entry.data.replyTo { QuoteLine(text: quote.text) }
            if let text = entry.data.text, !text.isEmpty {
                Text(text).font(.body).foregroundStyle(Palette.text).textSelection(.enabled)
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .background(Palette.bubbleUser, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
        .contextActions(reactions: model.reactionPick(entry)) {
            var items = [MenuItem("Copy", icon: "square.on.square") { Pasteboard.copy(entry.data.text) }]
            if let reply { items.append(MenuItem("Reply", icon: "arrowshape.turn.up.left", action: reply)) }
            if editable { items.append(MenuItem("Edit and resend", icon: "pencil", action: openEditor)) }
            return items
        }
    }

    /// 独立绑定保证取消和失败时原气泡与普通输入框草稿不受影响。
    private var editor: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let quote = entry.data.replyTo { QuoteLine(text: quote.text) }
            Text(L10n.tr("Edit message")).font(.footnote).foregroundStyle(Palette.secondary)
            TextField(L10n.tr("Edit message"), text: Binding(
                get: { draft ?? "" },
                set: { draft = $0 }
            ), axis: .vertical)
            .textFieldStyle(.plain)
            .lineLimit(3...8)
            .focused($focused)
            .disabled(sending)
            .padding(10)
            .background(Palette.surface, in: RoundedRectangle(cornerRadius: 10))
            .onAppear { focused = true }
            if let error { Text(L10n.tr(error)).font(.footnote).foregroundStyle(Palette.danger) }
            HStack {
                Spacer(minLength: 0)
                Button(L10n.tr("Cancel"), action: closeEditor).buttonStyle(.secondary).disabled(sending)
                Button(L10n.tr(sending ? "Sending…" : "Send again"), action: submit).buttonStyle(.primary)
                    .disabled(!editable || sending || (
                        (draft ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                        && entry.data.attachments?.isEmpty != false
                    ))
            }
        }
        .padding(10)
        .background(Palette.bubbleUser, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
    }

    /// 将原文加载到行内编辑器，普通草稿仍留在输入框。
    private func openEditor() {
        error = nil
        Motion.animate { draft = entry.data.text ?? "" }
    }

    /// 结束行内编辑并释放其键盘焦点。
    private func closeEditor() {
        focused = false
        Motion.animate { draft = nil }
    }

    /// 等待 Host 接受；同一编辑内容重试时沿用原提交 ID。
    private func submit() {
        guard editable, !sending, let draft else { return }
        let text = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        if submittedText != text {
            submittedText = text
            nonce = UUID().uuidString
        }
        sending = true
        error = nil
        // 提交期间保持编辑内容，拒绝时只更新本行错误。
        Task {
            defer { sending = false }
            do {
                try await model.resendStoppedMessage(entry, text: text, nonce: nonce)
                resent = true
                closeEditor()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }

    /// 保留原发送状态，并给真正执行中被停止的消息显示重发入口。
    @ViewBuilder private var status: some View {
        if entry.data.stoppedForResend == true {
            HStack(spacing: 8) {
                Text(L10n.tr("Stopped.")).font(.footnote).foregroundStyle(Palette.secondary)
                if editable {
                    Button(action: openEditor) {
                        Label(L10n.tr("Edit and resend"), systemImage: "pencil")
                    }.buttonStyle(.secondary)
                }
            }
        } else {
            switch entry.data.status {
            case "sending":
                Text(L10n.tr("Sending…")).font(.caption2).foregroundStyle(Palette.tertiary)
            case "failed":
                HStack(spacing: 10) {
                    Text(L10n.tr("Failed to send")).foregroundStyle(Palette.danger)
                    Button(L10n.tr("Resend"), systemImage: "arrow.clockwise") { model.retry(entry) }.labelStyle(.iconOnly).help("Resend")
                    Button(L10n.tr("Delete"), systemImage: "trash") { model.discard(entry) }.labelStyle(.iconOnly).help("Delete")
                }
                .buttonStyle(.plain)
                .font(.caption2.bold())
            case "cancelled":
                Text(L10n.tr("Not sent — stopped")).font(.caption2).foregroundStyle(Palette.tertiary)
            case "waiting", "held":
                HStack(spacing: 10) {
                    Text(L10n.tr("Waiting for the computer to come online")).foregroundStyle(Palette.tertiary)
                    Button(L10n.tr("Cancel"), systemImage: "xmark.circle") { model.cancelQueued(entry) }
                        .labelStyle(.iconOnly)
                        .help("Don't send")
                        .accessibilityLabel("Don't send")
                }
                .buttonStyle(.plain)
                .font(.caption2)
            case "delivering":
                Text(L10n.tr("Delivered to the computer")).font(.caption2).foregroundStyle(Palette.tertiary)
            default:
                EmptyView()
            }
        }
    }
}
