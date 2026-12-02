import CodyncKit
import Foundation
import os

private let log = Logger(subsystem: "com.pokai.Codync", category: "BotStore")

extension BotStore {
    /// The client while the link is really up: not during a reconnect the grace period keeps
    /// quiet, nor right after coming back to the foreground, when the old link is already gone.
    var live: HostClient? {
        connection == .online && heldDrop == nil && eventsTask != nil && !retired ? client : nil
    }

    /// The client once the link is up. A reconnect in progress is waited out (headers show it,
    /// see `shownConnection`), and an unreachable computer gets one fresh attempt first. A computer
    /// that is off or refusing this device throws at once; so does a reconnect that outlasts `deadline`.
    func ready(until deadline: ContinuousClock.Instant = .now + BotStore.actionPatience) async throws -> HostClient {
        var counted = false
        var retried = false
        defer { if counted { Motion.animate { waiting -= 1 } } }
        while !retired {
            if let live { return live }
            switch connection {
            case .online, .connecting: break
            case .offline where !retried:
                // The link retries on a backoff of up to 30 s: with someone waiting, try now.
                retried = true
                restartStream()
            case .offline, .unpaired: throw HostError.unreachable
            // The relay reports when it comes back, so there is no attempt of ours to wait for.
            case let .computerOffline(lastSeen): throw HostError.computerOffline(lastSeen: lastSeen)
            case let .unauthorized(message): throw HostError.unauthorized(message)
            }
            guard ContinuousClock.now < deadline else { break }
            if !counted {
                counted = true
                Motion.animate { waiting += 1 }
            }
            try await Task.sleep(for: .milliseconds(100))
        }
        throw HostError.unreachable
    }

    /// Runs `op` once the link is up. With `replay`, only for calls the computer can safely get
    /// twice, a call the link dropped under is tried again after the reconnect.
    func withLink<T>(replay: Bool = false, _ op: @MainActor (HostClient) async throws -> T) async throws -> T {
        let deadline = ContinuousClock.now + Self.actionPatience
        while true {
            let client = try await ready(until: deadline)
            do {
                return try await op(client)
            } catch let error as HostError where replay && error.isTransient && ContinuousClock.now < deadline {
                log.info("retrying after: \(error.localizedDescription)")
                try await Task.sleep(for: .milliseconds(500))
            }
        }
    }

    /// Fire-and-forget actions; only what waiting and retrying couldn't settle reaches the dialog.
    private func perform(replay: Bool = false, _ op: @escaping @MainActor (HostClient) async throws -> Void) {
        Task { await attempt(replay: replay, op) }
    }

    /// `perform` for a caller that waits: whether the computer took it. A refusal runs `undo`, taking
    /// back what the action already showed, before it reaches the dialog.
    @discardableResult
    private func attempt(replay: Bool = false, undo: @MainActor () -> Void = {},
                         _ op: @MainActor (HostClient) async throws -> Void) async -> Bool {
        do {
            try await withLink(replay: replay, op)
            return true
        } catch {
            undo()
            lastError = error.localizedDescription
            return false
        }
    }

    public func stop(_ botId: String) { perform(replay: true) { try await $0.stop(botId) } }
    /// A call's audio is on: the lead speaks first, on the call (an older host, which has no lead, never gets this).
    public func callStarted(_ botId: String, call: String) {
        guard bots[botId]?.lead == true else { return }
        perform { try await $0.callStarted(botId, call: call) }
    }
    /// The bot's own agent again, off the fallback it runs on.
    public func switchBack(_ botId: String) { perform(replay: true) { try await $0.switchBack(botId) } }

    // MARK: dev servers

    /// A refusal shows; the bot's next update shows the rest.
    public func devServerAction(_ action: DevServer.Action, botId: String, id: String) {
        perform { try await $0.devServer(action, botId: botId, id: id) }
    }

    func devServerLogs(botId: String, id: String) async throws -> String {
        try await withLink(replay: true) { try await $0.devServerLogs(botId: botId, id: id) }
    }

    // MARK: remote screen

    /// Takes control from bots (they can still look) or hands it back.
    public func screenTakeover(_ on: Bool) {
        perform(replay: true) { [weak self] in self?.screen = try await $0.screenTakeover(on) }
    }

    /// Quick reactions offered on every message (Slack's hover bar).
    public static let quickReactions = ["👍", "❤️", "😂", "🎉", "👀", "✅"]

    /// Toggles the user's reaction; shown at once, then replaced by the host's copy.
    public func react(_ entry: Entry, _ emoji: String) {
        guard let i = entries[entry.botId]?.firstIndex(where: { $0.id == entry.id }) else { return }
        var reactions = entries[entry.botId]?[i].data.reactions ?? []
        if let at = reactions.firstIndex(of: emoji) { reactions.remove(at: at) } else { reactions.append(emoji) }
        entries[entry.botId]?[i].data.reactions = reactions
        perform { client in
            let e = try await client.react(entryId: entry.id, emoji: emoji)
            self.upsert(e)
        }
    }

    /// Sends a queued message now: into the bot's running turn when its agent can take it, else as its next turn. It
    /// leaves the queue once the computer says so.
    public func steer(_ entry: Entry) {
        answer(entry, "steer") { try await $0.steer(botId: entry.botId, entryId: entry.id) }
    }

    /// Takes back a queued message, which never goes out: gone at once, back if the computer refuses.
    public func unqueue(_ entry: Entry) {
        let mark = { (removed: Bool?) in
            guard let i = self.entries[entry.botId]?.firstIndex(where: { $0.id == entry.id }) else { return }
            Motion.animate { self.entries[entry.botId]?[i].data.removed = removed }
        }
        mark(true)
        Task { await attempt(undo: { mark(nil) }) { try await $0.unqueue(botId: entry.botId, entryId: entry.id) } }
    }

    /// A card's button: `entry` shows `choice` as answering (its spinner) while `op` runs.
    private func answer(_ entry: Entry, _ choice: String, _ op: @escaping @MainActor (HostClient) async throws -> Void) {
        guard answering[entry.id] == nil else { return }
        Motion.animate { answering[entry.id] = choice }
        Task {
            do {
                try await withLink(replay: true, op)
            } catch {
                lastError = error.localizedDescription
            }
            Motion.animate { answering[entry.id] = nil }
        }
    }

    public func respond(_ entry: Entry, option: String?) {
        answer(entry, option ?? "") {
            try await $0.respondPermission(entryId: entry.id, optionId: option)
            // The card's own update follows on the events stream; hold the spinner until then.
            try? await Task.sleep(for: .seconds(2))
        }
    }

    /// Views register only while visible in an active scene. Multiple windows may
    /// read the same conversation without unregistering each other.
    func setReading(_ token: UUID, botId: String, active: Bool) {
        if active {
            readingViews[token] = botId
            if connection == .online { markRead(botId) }
        } else {
            readingViews[token] = nil
        }
    }

    func acknowledgeVisibleConversations(_ botId: String, entry: Entry? = nil) {
        guard connection == .online else { return }
        guard readingViews.values.contains(botId), entry?.isChat != false else { return }
        markRead(botId)
    }

    /// The chat on screen is read; the host ignores it when nothing there is unread.
    public func markRead(_ botId: String) {
        // Entry events may arrive before the roster's unread count. The host is
        // authoritative and treats a redundant scoped acknowledgement as a no-op.
        Task {
            // Opening a cached conversation can race the foreground reconnect.
            // This background acknowledgement must never interrupt the conversation.
            if live == nil {
                try? await Task.sleep(for: Self.initialConnectionGrace)
            }
            guard !Task.isCancelled, isActive, let client = live else { return }
            do {
                try await client.markRead(botId)
            } catch {
                // The visible scope is acknowledged again when the link recovers.
                log.debug("read acknowledgement deferred: \(error.localizedDescription)")
            }
        }
    }

    /// The roster's "Mark as read": everything in the chat.
    public func markAllRead(_ botId: String) {
        guard (bots[botId]?.unread ?? 0) > 0 else { return }
        bots[botId]?.unread = 0
        perform(replay: true) { try await $0.markRead(botId) }
    }

    public func setPinned(_ bot: Bot, _ pinned: Bool) {
        var d = BotDraft(bot)
        d.pinned = pinned
        bots[bot.id]?.pinned = pinned
        perform(replay: true) { _ = try await $0.updateBot(d) }
    }

    /// Makes `bot` the lead, in place of the one before; a refusal gives the star back.
    public func setLead(_ bot: Bot) {
        let before = bots.values.first(where: \.lead)?.id
        let show = { (lead: String?) in for id in self.bots.keys { self.bots[id]?.lead = id == lead } }
        show(bot.id)
        Task { await attempt(replay: true, undo: { show(before) }) { try await $0.setLead(bot.id) } }
    }

    public func setHidden(_ bot: Bot, _ hidden: Bool) {
        var d = BotDraft(bot)
        d.hidden = hidden
        bots[bot.id]?.hidden = hidden
        perform(replay: true) { _ = try await $0.updateBot(d) }
    }

    /// Whether the bot may see and use the computer's screen.
    public func setComputer(_ bot: Bot, _ computer: Bool) {
        var d = BotDraft(bot)
        d.computer = computer
        bots[bot.id]?.computer = computer
        perform(replay: true) { _ = try await $0.updateBot(d) }
    }

    /// Whether the bot uses the memory all bots share.
    public func setSharedMemory(_ bot: Bot, _ shared: Bool) {
        var d = BotDraft(bot)
        d.sharedMemory = shared
        bots[bot.id]?.sharedMemory = shared
        perform(replay: true) { _ = try await $0.updateBot(d) }
    }

    /// Whether the bot's harness keeps its own memory on beside Codync's.
    public func setHarnessMemory(_ bot: Bot, _ on: Bool) {
        var d = BotDraft(bot)
        d.harnessMemory = on
        bots[bot.id]?.harnessMemory = on
        perform(replay: true) { _ = try await $0.updateBot(d) }
    }

    /// Saves the user's version of a handoff that hasn't been sent. Whether it did.
    public func editHandoff(_ entry: Entry, text: String) async -> Bool {
        do {
            try await withLink(replay: true) { try await $0.editHandoff(entryId: entry.id, text: text) }
            return true
        } catch {
            lastError = error.localizedDescription
            return false
        }
    }

    /// Carries on with the bot's current conversation instead of the handoff.
    public func keepConversation(_ entry: Entry) {
        answer(entry, "handoff") { try await $0.keepConversation(entryId: entry.id) }
    }

    /// 确认后用交接摘要执行已经排队的任务。
    func startHandoff(_ entry: Entry) {
        // 与编辑、沿用旧会话共享防重复提交状态。
        answer(entry, "handoff") { client in
            let _: Empty = try await client.call("startHandoff", ["entryId": entry.id])
        }
    }

    /// Runs a failed routine run's work again, from its notice; the notice's update drops the button.
    public func retryRoutineRun(_ entry: Entry) {
        guard let runId = entry.data.runId else { return }
        answer(entry, "retry") { try await $0.retryRoutineRun(botId: entry.botId, runId: runId) }
    }

    public func setFastMode(_ bot: Bot, _ fastMode: Bool) {
        var d = BotDraft(bot)
        d.fastMode = fastMode
        bots[bot.id]?.fastMode = fastMode
        perform(replay: true) { _ = try await $0.updateBot(d) }
    }

    /// The composer's `/fast`: the bot's Fast mode flips; in a group, every member that shows it
    /// goes to the opposite of the group's state.
    public func toggleFastMode(_ bot: Bot) {
        guard bot.isGroup else { return setFastMode(bot, !bot.fastMode) }
        let group = GroupFastMode(members(of: bot))
        for member in group.members { setFastMode(member, group.state == .off) }
    }

    // MARK: roster order

    /// Puts the roster in `ids` order (the lead and pinned bots still sort first) and sends it; the host
    /// syncs it to every device. The order it already has sends nothing.
    public func reorder(_ ids: [String]) {
        guard ids != roster.map(\.id) else { return }
        for (position, id) in ids.enumerated() { bots[id]?.position = position }
        perform(replay: true) { try await $0.reorderBots(ids) }
    }

    /// 按当前可见项目树枝上下移动，群成员不占用项目列表的排序位置。
    public func move(_ botId: String, by offset: Int) {
        guard let bot = bots[botId] else { return }
        let visible = sidebarRoster
        let parents = RosterSection.memberParents(in: visible)
        var peers = visible.filter {
            parents[$0.id] == nil && $0.stage?.archivedAt == nil && $0.isRosterPeer(of: bot)
                && (bot.pinned || $0.isGroup == bot.isGroup)
        }.map(\.id)
        guard let i = peers.firstIndex(of: botId), peers.indices.contains(i + offset) else { return }
        peers.swapAt(i, i + offset)
        drop(botId, in: peers)
    }

    /// A drop of `botId` where `order` (the rows on screen, top first) puts it among the bots it
    /// moves with. 折叠和归档的行保留自己的位置，只重排界面提交的同级成员。
    public func drop(_ botId: String, in order: [String]) {
        guard let bot = bots[botId] else { return }
        let ids = roster.map(\.id)
        let visible = Set(ids)
        let placed = order.filter { id in
            // 群聊和未入群机器人在各自树枝内重排。
            guard visible.contains(id), let peer = bots[id] else { return false }
            return peer.isRosterPeer(of: bot) && (bot.pinned || peer.isGroup == bot.isGroup)
        }
        let slots = Set(placed)
        guard slots.contains(botId), slots.count == placed.count else { return }
        var next = placed.makeIterator()
        reorder(ids.map { slots.contains($0) ? next.next() ?? $0 : $0 })
    }

    // MARK: sections

    /// Puts the bot in `section` (nil: out of its own), shown at once and taken back if the
    /// computer refuses the name (it allows 40 characters, no control characters).
    public func setSection(_ bot: Bot, to section: String?) {
        let moves = show([bot.id], in: section)
        Task { await send(moves) { try await $0.setSection(bot.id, to: section) } }
    }

    /// Moves every bot of this computer in section `name` to `newName` (a name already in use
    /// merges the two); nil removes the section, its bots staying without one. Whether the
    /// computer took it: a refusal is taken back and shown.
    @discardableResult
    public func renameSection(from name: String, to newName: String?) async -> Bool {
        let moves = show(bots.values.filter { $0.section == name }.map(\.id), in: newName)
        return await send(moves) { try await $0.renameSection(from: name, to: newName) }
    }

    /// Shows the bots `ids` in `section` before the computer confirms it (its `bot` events follow),
    /// each move kept as pending until it's answered.
    private func show(_ ids: [String], in section: String?) -> [SectionMove] {
        let moves = ids.map { SectionMove(bot: $0, from: bots[$0]?.section, to: section) }
        pendingSectionMoves += moves
        Motion.animate { for id in ids { bots[id]?.section = section } }
        return moves
    }

    /// Sends `op` for the `moves` shown; a refusal takes back each one nothing changed since.
    private func send(_ moves: [SectionMove], _ op: @MainActor (HostClient) async throws -> Void) async -> Bool {
        let ids = Set(moves.map(\.id))
        defer { pendingSectionMoves.removeAll { ids.contains($0.id) } }
        return await attempt(replay: true, undo: {
            let back = RosterSection.takeBack(ids, pending: &pendingSectionMoves, sections: bots.compactMapValues(\.section))
            Motion.animate { for (id, section) in back { bots[id]?.section = section } }
        }, op)
    }

    /// 普通删除即时更新，彻底删除只根据 Host 的同步消息清除对应群和成员。
    public func delete(_ bot: Bot, purgeGroup: Bool = false) {
        if purgeGroup {
            // Host 统一解析共享成员，只处理它确认删除的身份。
            perform(replay: true) { try await $0.deleteBot(bot.id, purgeGroup: true) }
            return
        }
        removeComposerDrafts(for: bot.id)
        bots[bot.id] = nil
        entries[bot.id] = nil
        perform(replay: true) { try await $0.deleteBot(bot.id) }
    }

    /// 创建匹配名单和负责人的群聊并打开。
    public func createGroup(name: String, description: String = "", members: [String], groupLeaderId: String? = nil) async throws -> Bot {
        let draft = GroupDraft(name: name, description: description, members: members, groupLeaderId: groupLeaderId)
        let group = putHostBot(try await ready().createGroup(draft))
        selection = group.id
        return group
    }

    /// 将副本加入来源电脑的名单并打开聊天，断线恢复时不重放创建请求。
    public func duplicateBot(_ botId: String) {
        // 仅在 Host 返回新身份后导航。
        perform { client in
            self.selection = self.putHostBot(try await client.duplicateBot(botId)).id
        }
    }

    /// 将新群加入当前电脑的名单并发出导航选择，失败由现有提示呈现。
    public func createGroupSession(_ botId: String) {
        // 创建可能已经提交，连接恢复时不能重放请求。
        perform { client in
            self.selection = self.putHostBot(try await client.createGroupSession(botId)).id
        }
    }

    /// 提交新会话表单，失败由表单保留选择和展示错误。
    func saveGroupSession(_ botId: String, members: [String], groupLeaderId: String?) async throws {
        let bot = try await ready().createGroupSession(botId, members: members, groupLeaderId: groupLeaderId)
        selection = putHostBot(bot).id
    }

    /// 将阶段群加入名单，预填首次任务并打开群。现有草稿优先。
    public func createStageGroup(_ draft: StageGroupDraft, independent: Bool = false) async throws {
        let (saved, firstMessage) = try await ready().createStageGroup(draft, independent: independent)
        let bot = putHostBot(saved)
        if !independent, bot.lastMessage == nil, composerDraft(for: bot.id).isEmpty {
            setComposerDraft(firstMessage, for: bot.id)
        }
        selection = bot.id
    }

    /// 读取或修改阶段后更新 Host 投影，保留聊天当前选择。
    public func stageDetails(_ botId: String, change: StageChange? = nil) async throws -> StageDetails {
        let client = try await ready()
        let result: StageDetails
        if let change {
            result = try await client.call("changeStage", change)
        } else {
            struct Request: Encodable { var botId: String }
            result = try await client.call("stageDetails", Request(botId: botId))
        }
        putHostBot(result.bot)
        return result
    }

    /// 归档或恢复阶段，失败使用与其他侧栏操作相同的提示。
    public func setStageArchived(_ botId: String, _ archived: Bool) {
        perform { client in
            let change = StageChange(botId: botId, action: archived ? .archive : .restore)
            let result: StageDetails = try await client.call("changeStage", change)
            self.putHostBot(result.bot)
        }
    }

    /// 按需读取阶段用量，独立于阶段详情和写入操作。
    func stageUsage(_ botId: String) async throws -> StageUsage {
        struct Request: Encodable { var botId: String }
        return try await ready().call("stageUsage", Request(botId: botId))
    }

    /// 读取 Host 实报的主会话窗口与近期执行用量。
    func botSessionUsage(_ botId: String) async throws -> BotSessionUsage {
        try await ready().call("botSessionUsage", ["botId": botId])
    }

    /// 先同步交接卡，返回聊天时便可查看摘要。
    func prepareHandoff(_ botId: String) async throws {
        struct Reply: Decodable { var entry: Entry }
        let reply: Reply = try await ready().call("prepareHandoff", ["botId": botId])
        upsert(reply.entry)
    }

    /// 手动恢复未发出的首条任务，已有本地草稿继续保留。
    func restoreStageDraft(_ details: StageDetails) {
        let id = details.bot.id
        if composerDraft(for: id).isEmpty { setComposerDraft(details.initialDraft, for: id) }
        selection = id
    }

    public func updateGroup(_ draft: GroupDraft) async throws {
        putHostBot(try await ready().updateGroup(draft))
    }

    /// What a voice call carried, for its conversation. Never `upsert`ed, like `botConversation`.
    public func callEntries(_ botId: String, call: String) async throws -> [Entry] {
        try await ready().callEntries(botId: botId, call: call)
    }

    /// The bot-to-bot notices between a chat and a peer. Never `upsert`ed: old notices in the
    /// mirror would break `loadOlder`, which pages from the oldest loaded `seq`.
    public func botConversation(_ botId: String, peer: String) async throws -> [Entry] {
        try await ready().botConversation(botId: botId, peerId: peer)
    }

    public func save(_ draft: BotDraft) async throws -> Bot {
        let client = try await ready()
        return putHostBot(draft.id == nil ? try await client.createBot(draft) : try await client.updateBot(draft))
    }

    public func selectWorkspace(_ path: String) async throws -> String {
        try await ready().selectWorkspace(path)
    }

    public func listDirs(_ path: String?) async throws -> DirListing {
        try await ready().listDirs(path)
    }

    /// Whether this computer lists one agent's limits.
    public func setUsageShown(_ id: String, shown: Bool) async {
        do {
            setUsage(try await ready().setUsageShown(id, shown: shown))
        } catch {
            lastError = error.localizedDescription
        }
    }

    /// The order this computer lists its agents in; returns once it's sent. One at a time and only the newest: the host
    /// handles requests side by side, so two sent together could land in either order. A host older than this refuses
    /// the call: the error shows and the order stays.
    public func setUsageOrder(_ ids: [String]) async {
        usageOrderWaiting = ids
        let sending = usageOrderSending ?? Task { await sendUsageOrders() }
        usageOrderSending = sending
        await sending.value
    }

    private func sendUsageOrders() async {
        while let ids = usageOrderWaiting {
            usageOrderWaiting = nil
            do {
                setUsage(try await ready().setUsageOrder(ids))
            } catch {
                lastError = error.localizedDescription
                // The row goes back to the host's order, and what waited was moved from one that didn't land.
                usageOrderWaiting = nil
            }
        }
        usageOrderSending = nil
    }

    public func refreshUsage() async {
        guard !retired, let client else { return }
        if let u = try? await client.usage(refresh: true), !Task.isCancelled { setUsage(u) }
    }

    /// Reads the network again; the host asks the other computers when what it heard is stale, and
    /// the `network` event brings what they answer.
    public func refreshNetwork() async {
        guard !retired, let client else { return }
        if let view = try? await client.networkView(), !Task.isCancelled { network = view }
    }

    public func loadOlder(_ botId: String) async {
        guard let client, !historyComplete.contains(botId) else { return }
        let first = chat(botId).first { $0.seq > 0 && $0.seq != Int64.max }?.seq ?? Int64.max
        guard let older = try? await client.history(botId: botId, beforeSeq: first, limit: 100) else { return }
        if older.count < 100 { historyComplete.insert(botId) }
        for e in older { upsert(e) }
    }
}
