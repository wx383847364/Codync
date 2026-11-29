import CodyncKit
import SwiftUI
import UIKit

/// One endless conversation with a bot or a group chat. Only deliberate messages show
/// here; tool calls and thinking live in the "Full conversation" sheet. Any message can be
/// quoted in a reply.
public struct ThreadView: View {
    let botId: String

    public init(botId: String) { self.botId = botId }
    @Environment(BotStore.self) var model
    @State var showTrace = false
    /// The message the composer's next send quotes.
    @State var replyingTo: Entry?
    @State var botChat: BotChatTarget?
    @State var openArtifact: ArtifactTarget?
    @State var openCall: Entry?
    @State var editingGroup = false
    @State var details: DetailsRequest?
    @State var calling = false
    @State var callSpeaking = false
    @State var interruptCall: (() -> Void)?
    /// The chat stays on the newest message until the reader scrolls away.
    @State var following = true
    @State var loadingEarlier = false
    @State private var jumpTo: UUID?
    @State private var jumpEntryId: String?
    @State private var expandedDispatch: String?
    @State private var groupContexts: GroupSessionContexts?
    @State private var inspectingContext: String?
    @State private var reviewingContext: String?
    @State private var privateGroupReview: Entry?
    @Environment(\.accessibilityReduceMotion) var reduceMotion

    var bot: Bot? { model.bots[botId] }

    /// The messages (each platform's own `transcript`, in its `ThreadView+` file) and the
    /// composer, without the platform's top chrome.
    private var chat: some View {
        transcript
        .background(Palette.background)
        .safeAreaInset(edge: .bottom) {
            VStack(spacing: 6) {
                if let mismatch = model.mismatch {
                    // Nothing sent now could be read on the other side.
                    UpdateNeededCard(store: model, mismatch: mismatch)
                        .padding(.horizontal, 16)
                        .padding(.bottom, 8)
                        .transition(.opacity)
                } else {
                    Composer(botId: botId, replyingTo: $replyingTo,
                             queued: model.chat(botId).hidingCalls().queue(working: busy),
                             onCall: !calling && bot != nil ? { calling = true } : nil,
                             onInterrupt: callSpeaking ? interruptCall : nil)
                }
            }
            .animation(Motion.reduced(Motion.layout, reduceMotion), value: model.mismatch)
        }
        // Grok Bot's call: a bar floating over the chat, which stays readable and usable.
        .overlay(alignment: .top) {
            if calling {
                CallView(botId: botId, isSpeaking: $callSpeaking, interrupt: $interruptCall) {
                    withAnimation(Motion.reduced(Motion.layout, reduceMotion)) { calling = false }
                }
                    .padding(.top, 4)
                    .transition(.move(edge: .top).combined(with: .opacity))
            }
        }
        .animation(Motion.reduced(Motion.layout, reduceMotion), value: calling)
    }

    /// 关闭与聊天相连的弹层并定位到已加载的原条目。
    private func jumpToChatEntry(_ id: String) {
        guard model.entries[botId]?.contains(where: { $0.id == id }) == true else { return }
        inspectingContext = nil
        details = nil
        editingGroup = false
        expandedDispatch = id
        following = false
        jumpEntryId = id
        jumpTo = UUID()
    }

    var conversation: some View {
        chrome(chat)
            .readingConversation(botId)
            .groupContextUpdates(room: bot, model: model, snapshot: $groupContexts, failure: .constant(nil))
            .groupContextInspection(roomId: botId, snapshot: groupContexts, inspecting: $inspectingContext, model: model)
            .codyncSheet(isPresented: Binding(
                // 入口只记录目标，关闭时释放该成员的摘要页。
                get: { reviewingContext != nil }, set: { if !$0 { reviewingContext = nil } }
            )) {
                if let bot, let reviewingContext {
                    GroupContexts(room: bot, members: model.members(of: bot), remove: { _ in /* 摘要页不修改群名单。 */ },
                        canLeaveEditor: { true }, reviewBotId: reviewingContext)
                }
            }
            .onChange(of: model.voiceCallRequest, initial: true) { _, _ in
                if model.takeVoiceCallRequest(for: botId) { startShortcutCall() }
            }
            // The details sheet's Library presents its own downloads.
            .fileExportSheet(model, botId: botId, active: details == nil)
            .task(id: model.privateGroupHandoff) {
                guard let target = model.privateGroupHandoff, target.botId == botId else { return }
                do {
                    struct Reply: Decodable { let entry: Entry }
                    let result: Reply = try await model.ready().call("privateGroupHandoff", ["botId": botId, "entryId": target.entryId])
                    guard !Task.isCancelled else { return }
                    privateGroupReview = result.entry
                    model.privateGroupHandoff = nil
                } catch is CancellationError {
                } catch {
                    model.lastError = error.localizedDescription
                    model.privateGroupHandoff = nil
                }
            }
            .codyncSheet(item: $privateGroupReview) { PrivateGroupHandoffReview(entry: $0) }
            .codyncSheet(isPresented: $showTrace) {
                TraceView(botId: botId)
            }
            .codyncSheet(item: $botChat) { BotConversationView(botId: botId, peerId: $0.id) }
            .codyncSheet(item: $openArtifact) { ArtifactView(target: $0) }
            .codyncSheet(item: $openCall) { CallConversationView(line: $0) }
            .codyncSheet(item: $details) { request in
                BotDetailsView(botId: request.botId ?? botId, request: request) { artifact in
                    details = nil
                    openArtifact = artifact
                }
            }
            .codyncSheet(isPresented: $editingGroup) {
                if let bot {
                    GroupEditorView(group: bot) {
                        // 群设置开始关闭时即可忽略迟到的私聊导航。
                        editingGroup
                    }
                }
            }
            .environment(\.jumpToChatEntry, jumpToChatEntry)
    }

    /// Open Live Mode from Shortcuts: closes whatever covers the chat, then starts the call.
    private func startShortcutCall() {
        showTrace = false
        botChat = nil
        openArtifact = nil
        editingGroup = false
        details = nil
        if model.fileDownloads.export?.botId == botId { model.fileDownloads.dismissExport() }
        withAnimation(Motion.reduced(Motion.layout, reduceMotion)) { calling = true }
    }

    // MARK: rows

    @ViewBuilder func row(_ item: ChatItem) -> some View {
        switch item.kind {
        case .separator(let date):
            TimeSeparator(date: date)
        case .exchanges(let group):
            BotMessageRow(group: group) { botChat = BotChatTarget(id: group.peerId) }
        case .entry(let e, let groupStart):
            if e.kind == "notice", let id = e.data.routineId {
                RoutineNoticeRow(entry: e) { openRoutine(id) }
            } else {
                let reading = item.latestAuthor ? groupContexts?.members.first { $0.botId == e.data.author } : nil
                // 窗口未知时仍显示已上报的 token 数。
                let label = reading?.used.map { used in
                    let amount = groupContextCompact(used)
                    if let percent = groupContextPercent(used, reading?.size) { return "\(amount) · \(percent)" }
                    return amount
                }
                let waiting = ["approved", "switched"].contains(reading?.handoff?.phase ?? "")
                let canReview = !waiting && (reading?.recommended == true || reading?.handoff?.phase == "draft")
                ChatRow(entry: e, groupStart: groupStart, handoffPending: item.handoffPending, groupContextLabel: label,
                        contextModel: reading?.actualModelName, contextReasoning: reading?.reasoning,
                        inspectContext: { inspectingContext = e.data.author },
                        contextRecommended: reading?.recommended == true, contextWaiting: waiting,
                        newSession: canReview ? { /* 原成员摘要编辑器保留普通群私聊确认边界。 */ reviewingContext = e.data.author } : nil, chat: bot, openTrace: { showTrace = true },
                        // An update card takes the composer's place, so there's nothing to reply with.
                        reply: e.isReplyable && model.mismatch == nil ? { reply(to: e) } : nil,
                        // In a group, the bot whose agent failed.
                        addFallback: { details = DetailsRequest(botId: e.data.author ?? e.botId) },
                        openArtifact: { openArtifact = ArtifactTarget(botId: e.botId, id: $0.id, title: $0.title) },
                        openCall: { openCall = e })
                    .equatable()
            }
        }
    }

    private func reply(to entry: Entry) {
        withAnimation(Motion.reduced(Motion.layout, reduceMotion)) { replyingTo = entry }
    }

    // MARK: chrome

    var connectionSubtitle: some View {
        HStack(spacing: 6) {
            Group {
                if model.shownConnection == .connecting {
                    Spinner(size: 8)
                } else {
                    Image(systemName: connectionSymbol).font(.system(size: 8, weight: .medium))
                }
            }
            .frame(width: 12)
            .accessibilityHidden(true)
            HStack(spacing: 3) {
                Text(L10n.tr(model.connectionLabel))
                    .lineLimit(1)
                    .truncationMode(.middle)
                if let devServerLabel {
                    Text("·")
                    if devServerSummary == .starting { Spinner(size: 8) }
                    Text(devServerLabel)
                        .monospacedDigit()
                        .lineLimit(1)
                        .foregroundStyle(devServerSummary == .failed ? Palette.danger : Palette.secondary)
                }
            }
        }
        .font(.system(size: 10, weight: .medium))
        .foregroundStyle(Palette.secondary)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel([model.hostName, L10n.tr(connectionDescription), devServerLabel].compactMap(\.self).joined(separator: ", "))
        .help("\(model.hostName) · \(L10n.tr(connectionDescription))")
    }

    private var devServerSummary: DevServerSummary { DevServerSummary(bot?.devServers ?? []) }

    private var devServerLabel: String? {
        switch devServerSummary {
        case .none: nil
        case .starting: L10n.tr("Starting")
        case .failed: L10n.tr("Failed to start")
        case let .running(text): text
        }
    }

    private var connectionSymbol: String {
        guard model.connection == .online else { return "wifi.slash" }
        switch model.hostRoute {
        case .relay: return "cloud"
        case .direct: return "wifi"
        case nil: return "network"
        }
    }

    private var connectionDescription: String {
        switch model.shownConnection {
        case .connecting: return "Connecting"
        case .computerOffline, .offline: return "Offline"
        case .unauthorized: return "No access"
        case .unpaired: return "Not paired"
        case .online: break
        }
        if model.mismatch != nil { return "Needs update" }
        switch model.hostRoute {
        case .relay: return RelayCopy.connected(cloud: model.computer.cloud)
        case .direct: return "Connected over Wi-Fi or Tailscale"
        case nil: return "Connected"
        }
    }

    var title: some View {
        HStack(spacing: 7) {
            if let bot {
                let size: CGFloat = 22
                if bot.isGroup { GroupAvatar(members: model.members(of: bot), size: size) } else { CharacterAvatar(bot: bot, size: size) }
            }
            Text(bot?.name ?? "")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(Palette.text)
                .lineLimit(1)
        }
    }

    func openRoutine(_ id: String) {
        withAnimation(Motion.reduced(Motion.layout, reduceMotion)) {
            details = DetailsRequest(tab: .details, routineId: id)
        }
    }
}

// MARK: - Chat model

struct ChatItem: Identifiable {
    enum Kind {
        case separator(Date)
        case entry(Entry, groupStart: Bool)
        /// Main chat only: consecutive bot-to-bot exchanges with one peer.
        case exchanges(BotExchangeGroup)
    }

    let id: String
    let kind: Kind
    var handoffPending = false
    var latestAuthor = false

    /// Chat-visible entries plus time separators (gaps > 1 h) and author grouping. A bot's
    /// messages arrive whole (Grok Bot's `send_message`); what it writes along the way is trace. Runs of
    /// bot exchanges with one peer fold into one item.
    static func build(_ entries: [Entry]) -> [ChatItem] {
        var out: [ChatItem] = []
        var lastDate: Date?
        var lastAuthor: String?
        for slot in BotExchangeGroup.collapse(entries) {
            let date = slot.date
            // Bot-originated messages carry an empty nonce. Their entry IDs
            // distinguish them; only real nonces identify optimistic echoes.
            let id = if case .entry(let e) = slot, e.kind == "user", let nonce = e.data.clientNonce, !nonce.isEmpty { "user-\(nonce)" } else { slot.id }
            if lastDate.map({ date.timeIntervalSince($0) > 3600 }) ?? true {
                out.append(ChatItem(id: "sep-\(id)", kind: .separator(date)))
                lastAuthor = nil
            }
            lastDate = date
            switch slot {
            case .exchanges(let group):
                out.append(ChatItem(id: id, kind: .exchanges(group)))
                lastAuthor = nil
            case .entry(let e):
                // In a group each bot is its own author.
                let author = e.kind == "user" ? "user" : e.kind == "agent" ? "agent:\(e.data.author ?? "")" : e.kind
                out.append(ChatItem(id: id, kind: .entry(e, groupStart: author != lastAuthor)))
                lastAuthor = (author == "user" || e.kind == "agent") ? author : nil
            }
        }
        // 从可见作者分组找最新标题，避免隐藏工具记录切断同一组。
        var headers: [String: Int] = [:]
        var pending = Set<String>()
        for (index, item) in out.enumerated() {
            guard case let .entry(entry, starts) = item.kind else { continue }
            if entry.kind == "agent", starts, let author = entry.data.author { headers[author] = index }
            for row in entry.data.deliveryRows ?? [] where row.groupHandoff?.phase == "draft" {
                pending.insert(row.targetBotId)
            }
        }
        for index in headers.values { out[index].latestAuthor = true }
        for author in pending {
            if let index = headers[author] { out[index].handoffPending = true }
        }
        return out
    }

    var isUserMessage: Bool {
        if case let .entry(entry, _) = kind { entry.kind == "user" } else { false }
    }

}

/// The start of an empty group chat: who's in it and how the room works.
struct GroupIntroCard: View {
    let group: Bot
    @Environment(BotStore.self) private var model

    var body: some View {
        VStack(spacing: 12) {
            GroupAvatar(members: model.members(of: group), size: 72)
            Text(group.name).font(.title2.weight(.semibold)).foregroundStyle(Palette.text)
            let names = model.members(of: group).map(\.name)
            if group.name != names.joined(separator: ", ") {
                Text(names.joined(separator: " · "))
                    .font(.subheadline)
                    .foregroundStyle(Palette.secondary)
                    .multilineTextAlignment(.center)
            }
            if !group.description.isEmpty {
                Text(group.description)
                    .font(.subheadline)
                    .foregroundStyle(Palette.secondary)
                    .multilineTextAlignment(.center)
            }
            let lead = model.members(of: group).first { $0.id == (group.stage?.leaderId ?? group.groupLeaderId) }
            Text(lead.map { L10n.tr("Ask {name} · @ to choose another recipient").replacingOccurrences(of: "{name}", with: $0.name) }
                 ?? L10n.tr(group.stage?.leaderId.isEmpty == false ? "Choose a recipient with @" : "Everyone answers in turn. @mention a bot to ask just that one."))
                .font(.subheadline)
                .foregroundStyle(Palette.secondary)
                .multilineTextAlignment(.center)
                .padding(.top, 4)
        }
        .frame(maxWidth: .infinity)
        .padding(.horizontal, 24)
    }
}

struct IntroCard: View {
    let bot: Bot
    @Environment(BotStore.self) private var model

    var body: some View {
        VStack(spacing: 12) {
            CharacterAvatar(bot: bot, size: 72)
            Text(bot.name).font(.title2.weight(.semibold)).foregroundStyle(Palette.text)
            Text(bot.managedWorkspace
                 ? "\(model.backendName(bot.backend)) · \(L10n.tr("Personal workspace"))"
                 : L10n.fill(L10n.tr("{agent} in {path}"), ["agent": model.backendName(bot.backend), "path": bot.cwd]))
                .font(.subheadline)
                .foregroundStyle(Palette.secondary)
                .multilineTextAlignment(.center)
            if !bot.description.isEmpty {
                Text(bot.description)
                    .font(.subheadline)
                    .foregroundStyle(Palette.secondary)
                    .multilineTextAlignment(.center)
            }
            Text(L10n.tr("Tell it what you need. You'll get a notification when it's done or needs you."))
                .font(.subheadline)
                .foregroundStyle(Palette.secondary)
                .multilineTextAlignment(.center)
                .padding(.top, 4)
        }
        .frame(maxWidth: .infinity)
        .padding(.horizontal, 24)
    }
}

extension ThreadView {
    public var body: some View {
        conversation
            .tracked(.screenViewed(.chat))
    }

    /// 优先使用成员自己的实时状态，群组在投递交接时可显示汇总状态。
    private var activeBots: [Bot] {
        guard !model.isOffline, let bot else { return [] }
        if bot.isGroup {
            // 仅显示正在本群工作的成员，私聊和其他群的活动留在原聊天。
            let members = model.members(of: bot).filter { $0.isWorking(in: botId) }
            if !members.isEmpty { return members }
            // 带来源 lane 的汇总可能还没跟上成员的结束事件。
            if bot.workingChat != nil { return [] }
        }
        return bot.isWorking(in: botId) ? [bot] : []
    }
    /// The bot works anywhere (a room, a routine): the user's messages here wait above the composer.
    private var busy: Bool { bot?.isWorking == true }

    /// 呈现当前聊天的消息和实时活动，向上滚动时加载更早的消息。
    var transcript: some View {
        // What voice calls carried shows in each call's conversation, not in the chat.
        // Messages waiting behind the bot's work show above the composer instead.
        let items = ChatItem.build(model.chat(botId).hidingCalls().hidingQueue(working: busy))
        var rows: [ConversationRow] = []
        if moreOnComputer {
            rows.append(ConversationRow("earlier") {
                Spinner(size: 14)
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 14)
                    .accessibilityLabel("Loading earlier messages")
                    // A chat shorter than the screen never scrolls, so showing the row is the trigger.
                    .onAppear { showEarlier() }
            })
        }
        if items.isEmpty, let bot {
            rows.append(ConversationRow("intro") {
                if bot.isGroup { GroupIntroCard(group: bot).padding(.top, 40) } else { IntroCard(bot: bot).padding(.top, 40) }
            })
        }
        rows += items.map { item in
            ConversationRow(item.id, isUserMessage: item.isUserMessage) {
                row(item).environment(\.openedDispatchId, expandedDispatch)
            }
        }
        let active = activeBots
        if let bot, !active.isEmpty || (!model.isOffline && !bot.deliveryControls.isEmpty) {
            // 聊天末尾保留同一活动行，成员各自开始和结束。
            rows.append(ConversationRow("working") {
                WorkingIndicators(bots: active, entries: model.chat(botId), chat: bot)
                    .padding(.top, 6)
            })
        }
        // Pull to refresh reconnects, like Reconnect in the computer menu, until the link is back.
        // 乐观用户消息用 nonce 保持视图身份，跳转以 Host 的原消息 ID 查找。
        let jumpRow = items.first { item in
            if case .entry(let entry, _) = item.kind { return entry.id == jumpEntryId }
            return false
        }?.id
        return ConversationList(rows: rows, following: $following, jumpTo: jumpTo, jumpEntryId: jumpRow, nearTop: { showEarlier() }, refresh: {
            model.restartStream()
            _ = try? await model.ready()
        })
    }

    private var moreOnComputer: Bool {
        model.canLoadOlder(botId)
    }

    /// The reader scrolled up to the top: fetch earlier messages from the computer.
    private func showEarlier() {
        guard moreOnComputer, !loadingEarlier else { return }
        loadingEarlier = true
        Task {
            await model.loadOlder(botId)
            loadingEarlier = false
        }
    }

    /// The system navigation bar: the title opens the bot's details; the corner is the computer.
    func chrome(_ content: some View) -> some View {
        content
            .navigationBarTitleDisplayMode(.inline)
            .toolbar(.visible, for: .navigationBar)
            .toolbar {
                ToolbarItem(placement: .principal) {
                    VStack(spacing: 0) {
                        header
                        // The port shows here, so a tap on it opens the details too.
                        Button(action: openDetails) { connectionSubtitle }
                            .buttonStyle(.plain)
                    }
                }
                if model.screen != nil {
                    ToolbarItem(placement: .topBarTrailing) { computerButton }
                }
            }
    }

    /// Like Grok Bot: the bot at the top opens its details (a group's editor for a group).
    var header: some View {
        Button(action: openDetails) { title }
            .accessibilityLabel(L10n.tr("{name}, view details").replacingOccurrences(of: "{name}", with: bot?.name ?? ""))
    }

    private func openDetails() {
        if bot?.isGroup == true { editingGroup = true } else { details = DetailsRequest() }
    }

    /// Opens the computer's screen; pulses while this bot is operating it (watch, then take over).
    private var computerButton: some View {
        let operating = model.screen?.agentBot == botId
        return Button(L10n.tr("Computer"), systemImage: "desktopcomputer") {
            model.screenRequest = operating ? ScreenRequest(watching: botId) : ScreenRequest()
        }
        .symbolEffect(.pulse, options: .repeating, isActive: operating)
    }
}
