package com.codync.android

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyItemScope
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.items
import android.content.Context
import androidx.compose.ui.unit.Dp
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.zIndex
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.semantics.CustomAccessibilityAction
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.customActions
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import coil3.compose.AsyncImage
import com.codync.android.core.Bot
import com.codync.android.core.ComputerSelection
import com.codync.android.core.LinkState
import com.codync.android.core.mixesAgents
import com.codync.android.core.runningAgent
import com.codync.android.design.*
import com.kyant.shapes.Capsule
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put

/** One computer's roster while the list shows it: its rows' and sections' drags and its section order (kept on this device). */
private class ComputerRoster(private val context: Context, val key: String) {
    val reorder = RosterReorder()
    val sections = ListReorder()
    var order by mutableStateOf(SectionOrders.load(context, key))

    /** 拖动和项目排序都使用可见根节点，群成员原来的项目不会成为空拖动目标。 */
    fun sync(state: AppState, list: LazyListState) {
        val bots = stageRoots(sidebarRoster(state.bots)).filter { it.stage?.archivedAt == null }
        reorder.roster = bots
        sections.names = orderedSections(sectionNames(bots.filterNot { it.pinned }) +
            if (bots.any { !it.pinned && it.section == null }) listOf("") else emptyList(), order)
        sections.save = { order = it; sections.names = it; SectionOrders.save(context, key, it) }
        sections.position = { name ->
            val item = "${state.computer.id}:" + if (name.isEmpty()) "label:bots" else "section:$name"
            list.layoutInfo.visibleItemsInfo.firstOrNull { it.key == item }?.offset?.toFloat() ?: 0f
        }
    }
}

/**
 * The roster, as iOS `BotListView` draws it: every bot on every computer is a person you can message. One
 * computer shows a flat list; more get a heading each, which folds its bots and drags to reorder the computers.
 */
@Composable internal fun BotListView(app: AccountContext, states: List<AppState>, accounts: AccountStore, account: () -> Unit, manage: () -> Unit,
    newBot: (String) -> Unit, newGroup: (String) -> Unit, edit: (String, Bot) -> Unit, extensions: (String) -> Unit, bottomInset: Dp) {
    var sessionTarget by remember { mutableStateOf<Pair<String, Bot>?>(null) }
    var stageTarget by remember { mutableStateOf<Pair<String, Bot>?>(null) }
    var stageDetails by remember { mutableStateOf<Pair<String, Bot>?>(null) }
    var confirmDelete by remember { mutableStateOf<Pair<String, Bot>?>(null) }
    var naming by remember { mutableStateOf<SectionNaming?>(null) }
    val context = LocalContext.current
    var folded by remember { mutableStateOf(FoldedSections.load(context)) }
    var hidden by remember { mutableStateOf(RosterComputers.hidden(context)) }
    var collapsed by remember { mutableStateOf(RosterComputers.folded(context)) }
    val listState = rememberLazyListState()
    val rosters = remember(app.contextId) { mutableMapOf<String, ComputerRoster>() }
    val shownIds = ComputerSelection(states.map { it.computer.id }, hidden).shown
    val shown = states.filter { it.computer.id in shownIds }
    val grouped = shown.size > 1
    // Computers that can take a new bot once they're connected, and the ones that can right now (iOS `availableStores`, `onlineStores`).
    val available = availableComputers(app, states)
    val online = available.filter { it.actualConnection is LinkState.Ready }
    val computerReorder = remember { ListReorder() }
    computerReorder.names = shown.map { it.computer.id }
    computerReorder.save = { ids -> accounts.orderComputers(ids) }
    computerReorder.position = { id -> listState.layoutInfo.visibleItemsInfo.firstOrNull { it.key == "computer:$id" }?.offset?.toFloat() ?: 0f }
    // A lifted heading folds every computer's bots into their headings while it moves.
    val movingComputer = computerReorder.dragged != null
    val ordered = computerReorder.shown.mapNotNull { id -> shown.firstOrNull { it.computer.id == id } }
    for (state in shown) rosters.getOrPut(state.computer.id) { ComputerRoster(context, SectionOrders.key(app.contextId, state.computer.id)) }
        .sync(state, listState)
    // A folded section renamed or removed here stays folded under its new name, at once, like its bots; a refusal puts the
    // folds back, reading and writing the stored ones, as the list may have left the screen.
    val renameSection = { roster: ComputerRoster, store: AppStore, from: String, to: String? ->
        val orderBefore = roster.order
        val orderAfter = renamedSectionOrder(roster.sections.names, from, to)
        roster.sections.save(orderAfter)
        val before = folded
        val renamed = foldsAfterRename(before, from, to)
        folded = renamed
        FoldedSections.save(context, renamed)
        store.renameSection(from, to) {
            if (SectionOrders.load(context, roster.key) == orderAfter) roster.sections.save(orderBefore)
            folded = foldsAfterRefusal(FoldedSections.load(context), renamed, before).also { FoldedSections.save(context, it) }
        }
    }
    val toggleSection = { name: String -> folded = if (name in folded) folded - name else folded + name; FoldedSections.save(context, folded) }
    val agentLogos by AppearancePreferences.agentLogos.collectAsStateWithLifecycle()
    val top = WindowInsets.statusBars.asPaddingValues().calculateTopPadding()
    GlassStage(Modifier.fillMaxSize().background(Palette.background), chrome = {
        ScrollEdge(Edge.Top, top + 64.dp)
        Row(Modifier.fillMaxWidth().statusBarsPadding().padding(top = 6.dp).padding(horizontal = 16.dp).height(44.dp),
            verticalAlignment = Alignment.CenterVertically) {
            AccountSwitcherButton(app, account)
            Box(Modifier.weight(1f), contentAlignment = Alignment.Center) {
                ComputerFilterHeader(states, hidden, { hidden = it; RosterComputers.setHidden(context, it) },
                    { for (state in shown) accounts.store(state.computer.id)?.reconnect() }, manage)
            }
            // A new bot starts on the first computer online (its dialog can move it); a group chat gathers one computer's bots.
            NewMenuButton(enabled = available.isNotEmpty(), groupEnabled = online.isNotEmpty(),
                { (online.firstOrNull() ?: available.firstOrNull())?.let { newBot(it.computer.id) } },
                { online.firstOrNull()?.let { newGroup(it.computer.id) } })
        }
    }) {
        // Pull to refresh reconnects every computer and asks the account for its computers again (iOS `refreshable`).
        PullToRefresh({ accounts.refreshRoster() }, Modifier.fillMaxSize(), indicatorTop = top + 50.dp) {
        LazyColumn(Modifier.fillMaxSize(), state = listState, contentPadding = PaddingValues(start = 16.dp, end = 16.dp, top = top + 56.dp, bottom = bottomInset)) {
            // A newer app release (dismissible; everything still works). Computers update themselves, so a newer host gets no reminder here.
            item("appUpdate") { AppUpdateReminder(Modifier.padding(vertical = 4.dp)) }
            // One computer: its update notice leads the list. A computer waiting for an update has its card instead; its bots may not be readable yet.
            if (!grouped) for (state in shown) state.mismatch?.let { mismatch -> item("update:${state.computer.id}") {
                accounts.store(state.computer.id)?.let { store -> UpdateNeededCard(state, mismatch, store::requestHostUpdate, Modifier.padding(vertical = 8.dp)) }
            } }
            if (shown.all { sidebarRoster(it.bots).isEmpty() && it.mismatch == null }) item("empty") {
                // Computers that turned this phone away count as none: the way on is in Computers.
                EmptyRoster(canCreate = available.isNotEmpty(), hasComputer = states.any { !app.isStale(it, states) },
                    create = { (online.firstOrNull() ?: available.firstOrNull())?.let { newBot(it.computer.id) } }, showComputers = manage)
            }
            for (state in ordered) {
                val id = state.computer.id
                val store = accounts.store(id) ?: continue
                val roster = rosters[id] ?: continue
                if (grouped) item("computer:$id") {
                    ComputerHeading(state, store, computerReorder, folded = movingComputer || id in collapsed, stale = app.isStale(state, states),
                        toggle = { collapsed = if (id in collapsed) collapsed - id else collapsed + id; RosterComputers.setFolded(context, collapsed) },
                        extensions = { extensions(id) })
                }
                if (grouped && (movingComputer || id in collapsed)) continue
                botLines(state, store, roster, folded, grouped, agentLogos, RosterActions(toggleSection,
                    rename = { name -> naming = SectionNaming("Rename section", name) { renameSection(roster, store, name, it) } },
                    remove = { name -> renameSection(roster, store, name, null) },
                    newSection = { bot -> naming = SectionNaming("New section", "") { store.setSection(bot.id, it) } },
                    edit = { bot -> edit(id, bot) }, delete = { bot -> confirmDelete = id to bot },
                    createSession = { bot -> sessionTarget = id to bot },
                    createStage = { bot -> stageTarget = id to bot }, stageDetails = { bot -> stageDetails = id to bot }))
            }
        }
        }
    }
    CodyncSheet(sessionTarget, { sessionTarget = null }) { (computer, group) ->
        val state = states.firstOrNull { it.computer.id == computer }
        val store = accounts.store(computer)
        if (state != null && store != null) {
            if (state.supportsTaskGroupContexts) StageGroupEditor(group, state, store, independent = true)
            else NewGroupView(state, store, source = group)
        }
    }
    CodyncSheet(stageTarget, { stageTarget = null }) { (computer, group) ->
        // 用来源电脑上的成员和连接状态显示阶段表单。
        val state = states.firstOrNull { it.computer.id == computer }
        val store = accounts.store(computer)
        if (state != null && store != null) StageGroupEditor(group, state, store)
    }
    CodyncSheet(stageDetails, { stageDetails = null }) { (computer, group) ->
        // 阶段详情使用来源电脑，关群不会影响其它电脑或私聊。
        val state = states.firstOrNull { it.computer.id == computer }
        val store = accounts.store(computer)
        if (state != null && store != null) StageDetailsEditor(group.id, state, store)
    }
    val target = confirmDelete
    val supportsPurge = states.firstOrNull { it.computer.id == target?.first }?.supportsGroupPurge == true
    // 群归属哪台电脑，删除请求就发给哪台电脑。
    DeleteBotDialog(target?.second, supportsPurge, { confirmDelete = null }) { bot, purge ->
        target?.first?.let { accounts.store(it)?.deleteBot(bot, purge) {} }
    }
    SectionNameDialog(naming) { naming = null }
}

/** A computer's heading (and, while it needs one, its update notice) that drags to reorder the computers. */
@Composable private fun LazyItemScope.ComputerHeading(state: AppState, store: AppStore, reorder: ListReorder, folded: Boolean, stale: Boolean,
    toggle: () -> Unit, extensions: () -> Unit) {
    val id = state.computer.id
    Column(reorderable(reorder, id)) {
        // Not synced while it needs an update: "No bots yet" wouldn't be true.
        ComputerSection(state, empty = state.mismatch == null && sidebarRoster(state.bots).isEmpty(), folded = folded, stale = stale, toggle = toggle,
            move = { reorder.move(id, it) }, extensions = extensions.takeIf { state.connection is LinkState.Ready && state.mismatch == null },
            drag = reorder.handle(id))
        state.mismatch?.let { UpdateNeededCard(state, it, store::requestHostUpdate, Modifier.padding(vertical = 8.dp)) }
    }
}

/** What a computer's rows and section headings ask of the roster. */
private class RosterActions(val toggleSection: (String) -> Unit, val rename: (String) -> Unit, val remove: (String) -> Unit,
    val newSection: (Bot) -> Unit, val edit: (Bot) -> Unit, val delete: (Bot) -> Unit,
    val createSession: (Bot) -> Unit, val createStage: (Bot) -> Unit, val stageDetails: (Bot) -> Unit)

/** One computer's bots: pinned ones, then each section's heading with its bots (none while folded), then the bots in no section. */
private fun LazyListScope.botLines(state: AppState, store: AppStore, roster: ComputerRoster, folded: Set<String>, grouped: Boolean,
    agentLogos: Boolean, actions: RosterActions) {
    val id = state.computer.id
    val sectionReorder = roster.sections
    val reorder = roster.reorder
    val sections = menuSections(state.bots)
    // The agent's logo marks each avatar only while the computer's bots mix agents. Not before hello: it names
    // the logos, and without it every badge would be the same generic one.
    val visible = sidebarRoster(state.bots)
    val logos = agentLogos && state.hello != null && visible.mixesAgents()
    val parents = rosterMemberParents(visible)
    val unread = visible.groupingBy { parents[it.id] }.fold(0) { count, bot -> count + bot.unread }
    val active = stageRoots(visible, parents).filter { it.stage?.archivedAt == null }
    val branches = reorder.shown(active).filter { !it.pinned && it.section != null }.groupBy { it.section to (it.kind == "group") }
    val archives = visible.filter { it.stage?.archivedAt != null }.groupBy { it.section }
    items(rosterLines(reorder.shown(active), folded, sectionReorder.shown, sectionReorder.dragged != null), key = { "$id:${it.key}" }) { line ->
        when (line) {
            // Folding drops the section's rows from the list; animateItem fades them out and slides the rest up.
            is RosterLine.Header -> SectionHeader(line.copy(unread = line.unread + active
                .filter { !it.pinned && it.section == line.name }.sumOf { unread[it.id] ?: 0 }), toggle = { actions.toggleSection(line.name) },
                actions = if (state.supportsSections) sectionActions(rename = { actions.rename(line.name) }, remove = { actions.remove(line.name) }) else emptyList(),
                modifier = reorderable(sectionReorder, line.name),
                drag = sectionReorder.handle(line.name),
                move = { sectionReorder.move(line.name, it) })
            RosterLine.Label -> SectionLabel(reorderable(sectionReorder, ""), sectionReorder.handle("")) { sectionReorder.move("", it) }
            is RosterLine.Row -> {
                val bot = line.bot
                val lifted = reorder.dragged == bot.id
                val agent = bot.runningAgent.takeIf { logos && bot.kind != "group" }?.let { AgentMark(agentRegistry(state, it), backendName(state, it)) }
                Box(Modifier.onSizeChanged { reorder.heights[bot.id] = it.height }
                    .then(if (lifted) Modifier.zIndex(1f).graphicsLayer { translationY = reorder.offset; scaleX = 1.02f; scaleY = 1.02f }
                        else Modifier.animateItem())) {
                    val branch = branches[bot.section to (bot.kind == "group")].takeUnless { bot.pinned }
                    val lineColor = Palette.border
                    val indent = if (branch == null) Modifier else Modifier.padding(start = 9.dp).drawBehind {
                        // 左侧连接线把群聊区和机器人区归到同一项目标题。
                        drawLine(lineColor, Offset.Zero, Offset(0f, size.height), 1.dp.toPx())
                    }.padding(start = 13.dp)
                    Column(indent) {
                        if (branch?.first()?.id == bot.id) {
                            val title = tr(if (bot.kind == "group") "Group chats" else "Ungrouped bots")
                            Text("$title  ${branch.size}", Modifier.padding(vertical = 5.dp), style = Type.footnote, color = Palette.secondary)
                        }
                        StageRosterRow(bot, state, store, reorder.handle(bot.id) { store.reorder(it) }, sections, grouped, agent, actions, parents)
                    }
                }
            }
        }
    }
    for ((section, groups) in archives) {
        item(key = "$id:archived:$section") {
            var expanded by remember { mutableStateOf(false) }
            val title = listOfNotNull(tr("Archived stages"), section).joinToString(" · ")
            Column {
                // 归档区关闭时，仍显示其中私聊与群聊的未读。
                SectionHeader(RosterLine.Header(title, groups.size, groups.sumOf { it.unread + (unread[it.id] ?: 0) }, !expanded), toggle = { expanded = !expanded }, actions = emptyList())
                AnimatedVisibility(expanded) {
                    Column {
                        for (group in groups) StageRosterRow(group, state, store, null, sections, grouped, null, actions, parents)
                    }
                }
            }
        }
    }
}

/** 阶段成员默认折叠，展开后点击成员打开该机器人的聊天。 */
@Composable private fun StageRosterRow(bot: Bot, state: AppState, store: AppStore, drag: ContextDrag?, sections: List<String>,
    grouped: Boolean, agent: AgentMark?, actions: RosterActions, parents: Map<String, String>) {
    val isGroup = bot.kind == "group"
    var expanded by remember(bot.id) { mutableStateOf(false) }
    val members = state.bots.filter { !it.hidden && !it.deleted && parents[it.id] == bot.id }.associateBy { it.id }
    val memberUnread = if (expanded) 0 else members.values.sumOf { it.unread }
    Column {
        Row(verticalAlignment = Alignment.CenterVertically) {
            if (isGroup) {
                val disclosure = tr(if (expanded) "Collapse stage members" else "Expand stage members")
                Box(Modifier.size(40.dp).clickable(role = Role.Button) { expanded = !expanded }
                    .semantics { contentDescription = disclosure },
                    contentAlignment = Alignment.Center) {
                    Symbol(if (expanded) "chevron.down" else "chevron.right", size = 13.dp)
                }
            }
            Box(Modifier.weight(1f)) {
                BotRowItem(bot, state, store, drag, sections, grouped, agent, edit = { actions.edit(bot) },
                    delete = { actions.delete(bot) }, newSection = { actions.newSection(bot) },
                    createSession = { actions.createSession(bot) }, createStage = { actions.createStage(bot) },
                    stageDetails = { actions.stageDetails(bot) }, memberUnread = memberUnread)
            }
        }
        if (isGroup) AnimatedVisibility(expanded) {
            val lineColor = Palette.border
            Column(Modifier.padding(start = 18.dp).drawBehind {
                // 群成员连接线与项目连接线错开一级。
                drawLine(lineColor, Offset.Zero, Offset(0f, size.height), 1.dp.toPx())
            }.padding(start = 10.dp)) {
                for (member in bot.members.mapNotNull(members::get)) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        // 成员只有群内入口时仍可编辑、复制或删除，排序由群名单管理。
                        Box(Modifier.weight(1f)) {
                            BotRowItem(member, state, store, null, sections, grouped, null, edit = { actions.edit(member) },
                                delete = { actions.delete(member) }, newSection = { actions.newSection(member) },
                                createSession = { actions.createSession(member) }, createStage = { actions.createStage(member) },
                                stageDetails = { actions.stageDetails(member) }, nested = true)
                        }
                        if (member.id == (bot.stage?.leaderId ?: bot.groupLeaderId)) Text(tr("Lead"), style = Type.footnote, color = Palette.secondary)
                    }
                }
            }
        }
    }
}

/**
 * Drag-to-reorder for the roster (iOS `List.onMove`): long-press a row, then move it. The order
 * shown follows the finger until the host's synced order catches up.
 */
private class RosterReorder {
    var roster: List<Bot> = emptyList()
    var order by mutableStateOf<List<String>?>(null)
    var dragged by mutableStateOf<String?>(null)
    var offset by mutableFloatStateOf(0f)
    val heights = mutableMapOf<String, Int>()
    private val handles = mutableMapOf<String, ContextDrag>()
    private val synced: List<String> get() = roster.map(Bot::id)

    fun shown(bots: List<Bot>): List<Bot> {
        val ids = order ?: return bots
        // Dropped and synced: the host's order is the one to show again.
        if (dragged == null && ids == synced) { order = null; return bots }
        return ids.mapNotNull { id -> bots.firstOrNull { it.id == id } } + bots.filter { it.id !in ids }
    }

    fun handle(id: String, save: (List<String>) -> Unit): ContextDrag = handles.getOrPut(id) {
        ContextDrag(start = { order = order ?: synced; dragged = id; offset = 0f }, move = { step -> offset += step; swap(id) }, end = {
            val dropped = order
            dragged = null; offset = 0f
            if (dropped != null && dropped != synced) save(dropped) else order = null
        })
    }

    /** Past half its height, the row takes the place of the next bot it may pass ([moved]): headers and other sections stay put. */
    private fun swap(id: String) {
        val bots = shown(roster)
        val direction = if (offset > 0) 1 else -1
        val swapped = moved(bots, id, direction) ?: return
        val height = heights[swapped[bots.indexOfFirst { it.id == id }]] ?: return
        if (kotlin.math.abs(offset) < height / 2f) return
        order = swapped
        offset -= direction * height
    }
}

/** 名单排序保留手动可见的 Bot，供成员选择等操作使用。 */
internal fun roster(bots: List<Bot>): List<Bot> = bots.filter { !it.deleted && !it.hidden }
    .sortedWith(compareBy<Bot> { it.band }.thenBy { it.position }.thenByDescending { it.lastAt })

/**
 * The roster order with a bot swapped with the next bot up (-1) or down (+1) that shows beside it, or null when there's none:
 * a bot stays in its band (`Bot.band`: pinned bots, the rest); pinned bots move among all the pinned, the others
 * among bots of their section (or of none), skipping the bots between.
 */
internal fun moved(roster: List<Bot>, id: String, offset: Int): List<String>? {
    val at = roster.indexOfFirst { it.id == id }
    if (at < 0) return null
    val next = generateSequence(at + offset) { it + offset }.takeWhile { it in roster.indices }
        .firstOrNull { roster[it].movesWith(roster[at]) } ?: return null
    return roster.map(Bot::id).toMutableList().apply { this[at] = roster[next].id; this[next] = id }
}

/** 置顶共享原来的排序区，普通行只能在同一项目的同类树枝中移动。 */
private fun Bot.movesWith(other: Bot) =
    band == other.band && (pinned || (section == other.section && kind == other.kind))

/** 根据来源电脑的能力为单个机器人提供复制操作。 */
private fun duplicateAction(bot: Bot, state: AppState, store: AppStore): MenuItem? {
    if (bot.kind == "group" || !state.supportsBotDuplication) return null
    // 发送来源 ID，由 Host 保存副本配置。
    return MenuItem("Duplicate bot", icon = "square.on.square") { store.duplicateBot(bot.id) }
}

/** 显示群所属电脑支持的操作；新群创建成功后由 Store 打开。 */
@Composable private fun BotRowItem(bot: Bot, state: AppState, store: AppStore, drag: ContextDrag?, sections: List<String>, grouped: Boolean,
    agent: AgentMark?, edit: () -> Unit, delete: () -> Unit, newSection: () -> Unit, createSession: () -> Unit, createStage: () -> Unit,
    stageDetails: () -> Unit, nested: Boolean = false, memberUnread: Int = 0) {
    Box(Modifier.fillMaxWidth().contextActions(onClick = { store.openBot(bot.id) }, reorder = drag, preview = {
        Box(Modifier.padding(horizontal = 8.dp)) { BotRow(bot, state, agent, inTree = nested || !bot.pinned && bot.section != null) }
    }) {
        listOfNotNull(
            MenuItem(if (bot.pinned) "Unpin" else "Pin", icon = if (bot.pinned) "pin.slash" else "pin") {
                store.command("updateBot", buildJsonObject { put("id", bot.id); put("pinned", !bot.pinned) }, "roster:" + bot.id)
            },
            if (state.supportsSections) sectionMenu(bot, sections, { store.setSection(bot.id, it) }, newSection) else null,
            if (bot.kind == "group") MenuItem("Edit group", icon = "person.2", action = edit)
            else MenuItem("Edit profile", icon = "pencil", action = edit),
            duplicateAction(bot, state, store),
            if (bot.kind == "group" && state.supportsGroupSessions) {
                MenuItem("Create new group session", icon = "bubble.left.and.bubble.right",
                    detail = if (state.supportsTaskGroupContexts) "Start a new task with fresh bots." else if (state.supportsGroupMemberPicker) "Original members are preselected. You can change them." else "Reuse the same bots in a fresh chat.") {
                    // 仅发送来源群 ID，名单和编号由 Host 确定。
                    if (state.supportsGroupMemberPicker) createSession() else store.createGroupSession(bot.id)
                }
            } else null,
            if (bot.kind == "group" && state.supportsStageGroups) {
                val stage = bot.stage
                val detail = when {
                    state.supportsTaskGroupContexts -> "Let fresh bots consult this group when needed."
                    state.supportsOptionalStageSetup -> null
                    stage == null -> "Create new bots and choose a lead."
                    stage.handoff?.acceptedAt == null -> "Review and accept a handoff in Stage details first."
                    else -> "Create new bots and use the accepted handoff."
                }
                MenuItem("Create next stage group", icon = "person.2", detail = detail, action = createStage)
            } else null,
            if (bot.stage != null && state.supportsStageGroups)
                MenuItem("Stage details", icon = "doc.text", action = stageDetails) else null,
            bot.stage?.takeIf { state.supportsStageRoster }?.let { stage ->
                MenuItem(if (stage.archivedAt == null) "Archive stage" else "Restore stage", icon = "archivebox") {
                    store.command("changeStage", buildJsonObject {
                        put("botId", bot.id)
                        put("action", if (stage.archivedAt == null) "archive" else "restore")
                    }, "roster:" + bot.id)
                }
            },
            MenuItem("Mark as read", icon = "checkmark.message") {
                store.command("markRead", buildJsonObject { put("botId", bot.id) }, "roster:" + bot.id)
            },
            MenuItem("Make lead agent", icon = "star") {
                store.command("setLead", buildJsonObject { put("botId", bot.id) }, "roster:" + bot.id)
            }.takeIf { !bot.lead && bot.kind != "group" && state.supportsLeadChoice },
            // The lead stays in the list.
            MenuItem("Hide from list", icon = "eye.slash") {
                store.command("updateBot", buildJsonObject { put("id", bot.id); put("hidden", true) }, "roster:" + bot.id)
            }.takeUnless { bot.lead },
            // An older computer keeps its lead.
            MenuItem("Delete", icon = "trash", destructive = true, action = delete).takeIf { !bot.lead || state.supportsLeadChoice },
        )
    }.semantics {
        // With several computers, which one it's on.
        contentDescription = if (grouped) "${bot.name}, on ${state.hostName}" else bot.name
        // TalkBack's way to reorder (the drag needs a touch and hold, then a move).
        if (!nested && bot.stage?.archivedAt == null) {
            val roots = stageRoots(sidebarRoster(state.bots)).filter { it.stage?.archivedAt == null }
            customActions = listOf(-1 to "Move up", 1 to "Move down").map { (offset, title) ->
                CustomAccessibilityAction(title) { moved(roots, bot.id, offset)?.let(store::reorder) != null }
            }
        }
    }) {
        // 群折叠时仅显示成员未读的汇总，菜单操作仍针对群本身。
        BotRow(bot.copy(unread = bot.unread + memberUnread), state, agent, inTree = nested || !bot.pinned && bot.section != null)
    }
}

/** 显示头像、状态与会话摘要，树形侧栏用缩进代替行内归属名称。 */
@Composable internal fun BotRow(bot: Bot, state: AppState, agent: AgentMark? = null, inTree: Boolean = false) {
    val owner = if (inTree) null else state.bots.firstOrNull { bot.id in (it.stage?.ownedMembers ?: it.groupSessionOwnedMembers) && bot.id in it.members }
    val affiliation = if (inTree) null else (owner?.name ?: bot.section ?: bot.cwd.trimEnd('/').substringAfterLast('/')
        .takeIf { !bot.managedWorkspace && it.isNotBlank() }).takeIf { bot.kind != "group" }
    Row(Modifier.fillMaxWidth().padding(vertical = 10.dp), verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp)) {
        AvatarWithStatus(bot, state.bots, 46.dp, agent)
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Row(Modifier.weight(1f), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    if (bot.pinned) Symbol("pin.fill", size = 13.dp, tint = Palette.tertiary)
                    Text(bot.name, Modifier.weight(1f, fill = false), style = Type.body.semibold, color = Palette.text, maxLines = 1,
                        overflow = TextOverflow.Ellipsis)
                    if (affiliation != null) Text(affiliation, style = Type.caption2, color = Palette.tertiary,
                        maxLines = 1, overflow = TextOverflow.Ellipsis)
                    if (state.screen?.agentBot == bot.id) Symbol("cursorarrow.motionlines", size = 14.dp, tint = Palette.accent,
                        contentDescription = tr("Using the computer"))
                }
                Spacer(Modifier.width(8.dp))
                if (bot.lastAt > 0) Text(RelativeTime.day(bot.lastAt, yesterday = tr("Yesterday")), style = Type.subheadline,
                    color = if (bot.unread > 0) Palette.text else Palette.tertiary, maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                Box(Modifier.weight(1f)) { Preview(bot, state) }
                if (bot.unread > 0) UnreadBadge(bot.unread)
            }
        }
    }
}

/** A count of unread messages in the accent capsule (a row, a folded section). */
@Composable internal fun UnreadBadge(count: Int) {
    Box(Modifier.height(18.dp).widthIn(min = 18.dp).clip(Capsule()).background(Palette.accentFill)
        .padding(horizontal = 6.dp).semantics { contentDescription = "$count unread" }, contentAlignment = Alignment.Center) {
        Text("$count", style = Type.caption2.bold, color = Palette.onAccent)
    }
}

/** Live activity while working, otherwise the last message (Grok Bot row behavior). */
@Composable private fun Preview(bot: Bot, state: AppState) {
    val place = if (bot.managedWorkspace) tr("Personal workspace") else bot.cwd.trimEnd('/').substringAfterLast('/')
    when {
        bot.stage?.archivedAt != null -> Text(tr("Stage archived"), style = Type.subheadline, color = Palette.secondary)
        bot.status == "needsInput" -> Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            ThinkingOrb(ThinkingOrbState.Listening, 16.dp, Palette.warning)
            Text(tr(bot.activity.ifEmpty { "Needs your approval" }), style = Type.subheadline, color = Palette.warning, maxLines = 1, overflow = TextOverflow.Ellipsis)
        }
        bot.status == "working" -> Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            ThinkingOrb(size = 13.dp, color = Palette.secondary)
            Text(tr(bot.activity.ifEmpty { "Working…" }), style = Type.subheadline, color = Palette.secondary, maxLines = 1, overflow = TextOverflow.Ellipsis)
        }
        bot.status == "error" -> Text(messagePreview(bot.lastMessage ?: "Something went wrong"), style = Type.subheadline, color = Palette.danger,
            maxLines = 1, overflow = TextOverflow.Ellipsis)
        else -> Text(messagePreview(bot.lastMessage ?: if (bot.kind == "group") "${bot.members.size} bots"
            else "${backendName(state, bot.backend)} · $place"),
            style = Type.subheadline, color = Palette.secondary, maxLines = 1, overflow = TextOverflow.Ellipsis)
    }
}

/** The first non-empty line, without Markdown markers (CodyncKit `MessagePreview`). */
internal fun messagePreview(text: String): String {
    val first = text.lines().map(String::trim).firstOrNull(String::isNotEmpty).orEmpty()
    return first.dropWhile { it in "#>-* " }.replace("**", "").replace("`", "")
}

@Composable private fun EmptyRoster(canCreate: Boolean, hasComputer: Boolean, create: () -> Unit, showComputers: () -> Unit) {
    Column(Modifier.fillMaxWidth().padding(vertical = 40.dp), horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(14.dp)) {
        CharacterAvatar("cloud", "green", 72.dp)
        Text("No bots yet", style = Type.title3.semibold, color = Palette.text)
        Text(if (hasComputer) "Create a bot for each kind of work — a reviewer, a fixer, a docs writer — and point it at a project."
            else "Ask one of your account's computers for access, or pair one with its code.",
            style = Type.subheadline, color = Palette.secondary, textAlign = TextAlign.Center)
        if (canCreate) PrimaryButton("Create your first bot", action = create)
        else if (!hasComputer) PrimaryButton("Computers", action = showComputers)
    }
}

/** The account capsule: who's signed in, opening the account sheet. */
@Composable internal fun AccountSwitcherButton(state: AccountContext, open: () -> Unit) {
    val (source, pressed) = rememberPress()
    val email = state.account.current?.email
    Row(Modifier.height(44.dp).glass(Capsule(), pressed = pressed)
        .clickable(source, null, role = Role.Button, onClick = open)
        .semantics { contentDescription = "Switch account"; stateDescription = email ?: "Local pairing" }
        .padding(start = 7.dp, end = 12.dp), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp)) {
        AccountAvatar(state, 30.dp)
        Symbol("chevron.down", size = 21.dp, tint = Palette.secondary)
    }
}

@Composable private fun NewMenuButton(enabled: Boolean, groupEnabled: Boolean, newBot: () -> Unit, newGroup: () -> Unit) {
    DropdownMenu({
        listOf(MenuItem("New bot", icon = "plus", action = newBot),
            MenuItem("New group chat", icon = "person.2", enabled = groupEnabled, action = newGroup))
    }, Modifier.size(44.dp).glass(Capsule()), enabled = enabled, label = "New") {
        Symbol("plus", size = 30.dp, tint = Palette.text.copy(alpha = if (enabled) 1f else 0.35f))
    }
}

/** 主机目录未加载时使用内置名称，旧 WorkBuddy 机器人仍显示原后端。 */
internal fun backendName(state: AppState?, id: String): String =
    state?.hello?.get("backends")?.let { it as? kotlinx.serialization.json.JsonArray }
        ?.firstOrNull { (it as? kotlinx.serialization.json.JsonObject)?.get("id") == JsonPrimitive(id) }
        ?.let { ((it as kotlinx.serialization.json.JsonObject)["name"] as? JsonPrimitive)?.content }
        ?: when (id) {
            "claude" -> "Claude Code"
            "codex" -> "Codex"
            "opencode" -> "OpenCode"
            "grok" -> "Grok Build"
            "gemini" -> "Gemini CLI"
            "codebuddy" -> "CodeBuddy (WorkBuddy)"
            "workbuddy" -> "WorkBuddy"
            else -> "Custom agent"
        }
