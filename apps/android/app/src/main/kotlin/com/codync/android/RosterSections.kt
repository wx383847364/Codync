package com.codync.android

import android.content.Context
import androidx.core.content.edit
import com.codync.android.core.AppVersion
import com.codync.android.core.Bot
import java.text.Collator
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put

/** One line of the roster as it shows: a bot, a section's header, or the "Bots" label (docs/plans/roster-sections.md). */
internal sealed interface RosterLine {
    val key: String

    data class Row(val bot: Bot) : RosterLine {
        override val key: String get() = bot.id
    }

    /** [count] and [unread] cover the section's unpinned bots, the ones shown under it. */
    data class Header(val name: String, val count: Int, val unread: Int, val folded: Boolean) : RosterLine {
        override val key: String get() = "section:$name"
    }

    /** The plain "Bots" label over the bots in no section. */
    data object Label : RosterLine {
        override val key: String get() = "label:bots"
    }
}

/**
 * The sorted [roster] as it shows: the pinned bots, then each section by name (its header, then its
 * bots in roster order unless it's [folded]), then bots without a section, under [RosterLine.Label]
 * when there are sections. A pinned bot shows only on top.
 */
internal fun rosterLines(roster: List<Bot>, folded: Set<String>, order: List<String> = emptyList(), moving: Boolean = false): List<RosterLine> = buildList {
    val (pinned, unpinned) = roster.partition { it.pinned }
    val sections = unpinned.groupBy(Bot::section)
    pinned.forEach { add(RosterLine.Row(it)) }
    val custom = sectionNames(unpinned)
    val names = orderedSections(custom + if (sections[null].isNullOrEmpty()) emptyList() else listOf(""), order)
    for (name in names) {
        if (name.isEmpty()) {
            if (custom.isNotEmpty()) add(RosterLine.Label)
            if (!moving) sections[null].orEmpty().forEach { add(RosterLine.Row(it)) }
        } else {
            val bots = sections.getValue(name)
            val header = RosterLine.Header(name, bots.size, bots.sumOf { it.unread }, moving || name in folded)
            add(header)
            if (!header.folded) {
                // 项目先展示群聊，各类别内部维持原来的顺序。
                for (bot in bots.filter { it.kind == "group" } + bots.filter { it.kind != "group" }) add(RosterLine.Row(bot))
            }
        }
    }
}

/** 从侧栏收起隐藏群的专属 Bot，同时保留共享成员和领队入口。 */
internal fun sidebarRoster(bots: List<Bot>): List<Bot> {
    val hiddenMembers = mutableSetOf<String>()
    val visibleMembers = mutableSetOf<String>()
    for (group in bots) {
        if (group.deleted || group.kind != "group") continue
        val members = if (group.hidden) hiddenMembers else visibleMembers
        members.addAll(group.members)
        // 被移出成员列表的专属角色仍跟随拥有它的群。
        members.addAll(group.stage?.ownedMembers ?: group.groupSessionOwnedMembers)
    }
    // 单独隐藏的设置始终优先，恢复群时不会解除它。
    return roster(bots.filter { bot ->
        bot.kind == "group" || bot.lead || bot.id !in hiddenMembers || bot.id in visibleMembers
    })
}

/** 为每位成员选择唯一侧栏归属，活跃群优先，每层先取专属再取共享成员。 */
internal fun rosterMemberParents(bots: List<Bot>): Map<String, String> = buildMap {
    val groups = bots.filter { it.kind == "group" }.sortedWith(compareBy<Bot> { it.createdAt }.thenBy { it.id })
    for (archived in listOf(false, true)) {
        val candidates = groups.filter { (it.stage?.archivedAt != null) == archived }
        for (group in candidates) {
            for (id in group.stage?.ownedMembers ?: group.groupSessionOwnedMembers) {
                if (id in group.members && id !in this) put(id, group.id)
            }
        }
        for (group in candidates) {
            for (id in group.members) if (id !in this) put(id, group.id)
        }
    }
}

/** 群成员只在其归属群下面出现，归属基于完整未折叠名单。 */
internal fun stageRoots(bots: List<Bot>, parents: Map<String, String> = rosterMemberParents(bots)): List<Bot> =
    bots.filter { it.kind == "group" || it.id !in parents }

/** The sections [bots] are in, sorted the way the phone's language sorts ("İş" where Turkish puts it). */
internal fun sectionNames(bots: List<Bot>): List<String> = bots.mapNotNull(Bot::section).distinct().sortedWith(Collator.getInstance())

/** The sections a row's "Move to section" offers: hidden bots' too, though the roster leaves those out (iOS `BotStore.sections`). */
internal fun menuSections(bots: List<Bot>): List<String> = sectionNames(bots.filterNot(Bot::deleted))

/** The first host version that keeps sections (`section` on bots, `renameSection`). */
private const val SECTIONS_HOST = "2.32.0"

/** 新版 Host 支持复制角色和按需回查阶段资料。 */
internal val AppState.supportsTaskGroupContexts: Boolean
    get() = hello?.get("taskGroupContexts")?.jsonPrimitive?.booleanOrNull == true

/** 仅在来源电脑支持复制时显示入口。 */
internal val AppState.supportsBotDuplication: Boolean
    get() = hello?.get("duplicateBot")?.jsonPrimitive?.booleanOrNull == true

/** 根据当前群所属 Host 公布的能力显示独立会话入口。 */
internal val AppState.supportsGroupSessions: Boolean
    get() = hello?.get("groupSessions")?.jsonPrimitive?.booleanOrNull == true

/** 当前 Host 允许仅选择成员就创建阶段群。 */
internal val AppState.supportsOptionalStageSetup: Boolean
    get() = hello?.get("optionalStageSetup")?.jsonPrimitive?.booleanOrNull == true

/** 只有支持阶段归档的 Host 才展示对应菜单。 */
internal val AppState.supportsStageRoster: Boolean
    get() = hello?.get("stageRoster")?.jsonPrimitive?.booleanOrNull == true

/** 新版 Host 支持确认群成员和留空阶段字段。 */
internal val AppState.supportsGroupMemberPicker: Boolean
    get() = hello?.get("groupMemberPicker")?.jsonPrimitive?.booleanOrNull == true

/** 当前电脑支持阶段群时显示创建入口。 */
internal val AppState.supportsStageGroups: Boolean
    get() = hello?.get("stageGroups")?.jsonPrimitive?.booleanOrNull == true

/** 仅在 Host 明确支持彻底删除时提供该选项。 */
internal val AppState.supportsGroupPurge: Boolean
    get() = hello?.get("purgeGroup")?.jsonPrimitive?.booleanOrNull == true

/** Section controls show only for a host that keeps sections; before its `hello` (offline) they stay hidden. */
internal val AppState.supportsSections: Boolean
    get() = hello?.text("version")?.let { !AppVersion.isBelow(it, SECTIONS_HOST) } == true

/** The first host version where the user picks the lead (`setLead`) and may delete it. */
private const val LEAD_CHOICE_HOST = "2.33.0"

/** An older host refuses both, so "Make lead agent" and the lead's Delete wait for its `hello`. */
internal val AppState.supportsLeadChoice: Boolean
    get() = hello?.text("version")?.let { !AppVersion.isBelow(it, LEAD_CHOICE_HOST) } == true

/** `updateBot`'s section patch: null goes as JSON null, which clears it (a missing key keeps it). */
internal fun sectionUpdate(id: String, section: String?): JsonObject = buildJsonObject { put("id", id); put("section", section) }

/** `renameSection`: every bot in [from] moves to [to], merging into a section of that name; null removes the section. */
internal fun sectionRename(from: String, to: String?): JsonObject = buildJsonObject { put("from", from); put("to", to) }

/** The most characters a section name may have (the host refuses more). */
private const val SECTION_NAME_LIMIT = 40

/** What a name field holds: at most [SECTION_NAME_LIMIT] characters (code points, as the host counts them), never cut inside a surrogate pair. */
internal fun limitSectionName(input: String): String =
    if (input.codePointCount(0, input.length) <= SECTION_NAME_LIMIT) input else input.substring(0, input.offsetByCodePoints(0, SECTION_NAME_LIMIT))

/** The section a typed [input] names: trimmed, or null when nothing but whitespace or control characters was typed (the host would clear or remove). */
internal fun sectionName(input: String): String? =
    input.trim().takeIf { name -> name.any { !it.isWhitespace() && !it.isISOControl() } }

/**
 * This device's folded sections after it renames section [from] to [to] (null removes it): a folded [from] stays folded
 * as [to], so a merge folds the section it joins; an unfolded one changes nothing.
 */
internal fun foldsAfterRename(folded: Set<String>, from: String, to: String?): Set<String> =
    if (from in folded) folded - from + listOfNotNull(to) else folded

/** This device's folded sections after the computer refused a rename that changed them from [before] to [set]: [before] again, unless they changed since. */
internal fun foldsAfterRefusal(current: Set<String>, set: Set<String>, before: Set<String>): Set<String> = if (current == set) before else current

/** A section change shown before the computer answered it (iOS `SectionMove`): bot [bot] into [to] (null: none). Told apart by identity. */
internal class SectionMove(val bot: String, val to: String?)

/** [bots] as they show while [pending] (oldest first) waits for the computer: each bot in the section its latest move put it in. */
internal fun withMoves(bots: List<Bot>, pending: List<SectionMove>): List<Bot> {
    if (pending.isEmpty()) return bots
    val sections = pending.associate { it.bot to it.to }
    return bots.map { bot -> if (bot.id in sections) bot.copy(section = sections[bot.id]) else bot }
}

/** The roster's preferences: kept on this device, never synced. */
internal fun rosterPrefs(context: Context) = context.getSharedPreferences("codync-roster", Context.MODE_PRIVATE)

/** The sections folded on this device (iOS `@AppStorage("collapsedRosterSections")`). */
internal object FoldedSections {
    private const val KEY = "collapsedRosterSections"
    fun load(context: Context): Set<String> = rosterPrefs(context).getStringSet(KEY, null).orEmpty().toSet()
    fun save(context: Context, names: Set<String>) { rosterPrefs(context).edit { putStringSet(KEY, names) } }
}

/** Computers left out of the roster (`ComputerSelection`'s list), and computers whose bots are folded away (iOS `@AppStorage`). */
internal object RosterComputers {
    fun hidden(context: Context): String = rosterPrefs(context).getString("hiddenComputers", "").orEmpty()
    fun setHidden(context: Context, value: String) = rosterPrefs(context).edit { putString("hiddenComputers", value) }
    fun folded(context: Context): Set<String> = rosterPrefs(context).getStringSet("foldedComputers", null).orEmpty().toSet()
    fun setFolded(context: Context, ids: Set<String>) = rosterPrefs(context).edit { putStringSet("foldedComputers", ids) }
}
