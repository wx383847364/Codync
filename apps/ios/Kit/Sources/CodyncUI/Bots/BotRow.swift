import CodyncKit
import SwiftUI

public struct BotRow: View {
    let bot: Bot
    /// The agent whose logo marks the avatar, if any.
    let agent: String?
    let inTree: Bool
    @Environment(BotStore.self) private var model

    /// 初始化机器人行，项目树已通过缩进表达归属。
    public init(bot: Bot, agent: String? = nil, inTree: Bool = false) {
        self.bot = bot
        self.agent = agent
        self.inTree = inTree
    }

    private let avatar: CGFloat = 46
    private let rowPadding: CGFloat = 10
    private let lineSpacing: CGFloat = 4

    public var body: some View {
        HStack(spacing: 12) {
            AvatarWithStatus(bot: bot, members: model.members(of: bot), size: avatar)
                .overlay(alignment: .bottomLeading) {
                    if let agent {
                        AgentBadge(registry: model.agentRegistry(agent), size: avatar * 0.4)
                    }
                }
            VStack(alignment: .leading, spacing: lineSpacing) {
                HStack(alignment: .firstTextBaseline) {
                    if bot.pinned {
                        Image(systemName: "pin.fill").font(.caption2).foregroundStyle(Palette.tertiary)
                    }
                    Text(bot.name)
                        .font(.body.weight(.semibold))
                        .foregroundStyle(Palette.text)
                        .lineLimit(1)
                    if !inTree, !bot.isGroup, let affiliation = owner?.name ?? bot.section ?? (bot.managedWorkspace ? nil : bot.folderName) {
                        Text(affiliation).font(.caption2).foregroundStyle(Palette.tertiary).lineLimit(1)
                    }
                    if model.screen?.agentBot == bot.id {
                        Image(systemName: "cursorarrow.motionlines")
                            .font(.caption)
                            .foregroundStyle(Palette.accent)
                            .accessibilityLabel("Using the computer")
                    }
                    Spacer(minLength: 8)
                    Text(RelativeTime.day(Date(milliseconds: bot.lastAt)))
                        .font(.subheadline)
                        .foregroundStyle(bot.unread > 0 ? Palette.text : Palette.tertiary)
                }
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    preview
                    Spacer(minLength: 4)
                    if bot.unread > 0 { UnreadBadge(count: bot.unread) }
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.vertical, rowPadding)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }

    /// 阶段机器人使用所属群名称作为归属，原机器人显示项目名称。
    private var owner: Bot? {
        model.bots.values.first { ($0.stage?.ownedMembers ?? $0.groupSessionOwnedMembers)?.contains(bot.id) == true && $0.members.contains(bot.id) }
    }

    /// Live activity while working, otherwise the last message (Grok Bot row behavior).
    @ViewBuilder private var preview: some View {
        if bot.stage?.archivedAt != nil {
            Text(L10n.tr("Stage archived")).font(.subheadline).foregroundStyle(Palette.secondary)
        } else if bot.needsInput {
            Label {
                Text(L10n.tr(bot.activity.isEmpty ? "Needs your approval" : bot.activity))
            } icon: {
                ThinkingOrb(state: .listening, size: 16, color: Palette.warning)
            }
                .font(.subheadline)
                .foregroundStyle(Palette.warning)
                .lineLimit(1)
        } else if bot.isWorking {
            HStack(spacing: 6) {
                ThinkingOrb(size: 13, color: Palette.secondary)
                Text(L10n.tr(bot.activity.isEmpty ? "Working…" : bot.activity))
                    .lineLimit(1)
            }
            .font(.subheadline)
            .foregroundStyle(Palette.secondary)
        } else if bot.status == "error" {
            Text(MessagePreview.text(bot.lastMessage ?? "Something went wrong"))
                .font(.subheadline)
                .foregroundStyle(Palette.danger)
                .lineLimit(1)
        } else {
            let place = bot.managedWorkspace ? L10n.tr("Personal workspace") : bot.folderName
            let detail = bot.isGroup ? "\(bot.members.count) bots"
                : "\(model.backendName(bot.backend)) · \(place)"
            Text(MessagePreview.text(bot.lastMessage ?? detail))
                .font(.subheadline)
                .foregroundStyle(Palette.secondary)
                .lineLimit(1)
        }
    }
}

/// An unread count in an accent capsule: a bot's, or a folded section's.
public struct UnreadBadge: View {
    let count: Int

    public init(count: Int) { self.count = count }

    public var body: some View {
        Text("\(count)")
            .font(.caption2.bold())
            .foregroundStyle(Palette.onAccent)
            .padding(.horizontal, 6)
            .frame(minWidth: 18, minHeight: 18)
            .background(Palette.accentFill, in: Capsule())
    }
}
