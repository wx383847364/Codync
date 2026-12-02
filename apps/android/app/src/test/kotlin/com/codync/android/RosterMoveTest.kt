package com.codync.android

import com.codync.android.core.Bot
import org.junit.Assert.*
import org.junit.Test

class RosterMoveTest {
    private val roster = listOf(Bot("pin", pinned = true), Bot("a"), Bot("b"), Bot("c"))

    @Test fun moveUpAndDownSwapWithTheNeighbor() {
        assertEquals(listOf("pin", "b", "a", "c"), moved(roster, "b", -1))
        assertEquals(listOf("pin", "a", "c", "b"), moved(roster, "b", 1))
    }

    @Test fun aBotStaysAmongBotsWithItsPinStateAndInsideTheList() {
        assertNull(moved(roster, "a", -1))
        assertNull(moved(roster, "pin", 1))
        assertNull(moved(roster, "c", 1))
        assertNull(moved(roster, "missing", 1))
    }

    @Test fun aBotMovesPastOtherSectionsToTheNextBotInItsOwn() {
        val sectioned = listOf(Bot("pin", pinned = true, section = "Work"), Bot("pin2", pinned = true), Bot("a", section = "Work"),
            Bot("b"), Bot("c", section = "Work"))
        assertEquals(listOf("pin", "pin2", "c", "b", "a"), moved(sectioned, "a", 1))
        assertNull(moved(sectioned, "b", -1))
        assertNull(moved(sectioned, "b", 1))
        // Pinned bots show together whatever their section, so they move among each other.
        assertEquals(listOf("pin2", "pin", "a", "b", "c"), moved(sectioned, "pin", 1))
    }

    /** 群隐藏、恢复只影响独用成员的列表展示，单独隐藏依旧有效。 */
    @Test fun aHiddenGroupHidesItsOwnBotsUntilRestored() {
        val own = Bot("own")
        val shared = Bot("shared")
        val detached = Bot("detached")
        val manual = Bot("manual", hidden = true)
        val lead = Bot("lead", lead = true)
        val group = Bot("hidden", kind = "group", hidden = true, members = listOf("own", "shared", "manual", "lead"),
            groupSessionOwnedMembers = listOf("detached"))
        val other = Bot("visible", kind = "group", members = listOf("shared"))
        val bots = listOf(own, shared, detached, manual, lead, other)
        assertTrue(roster(bots + group).any { it.id == "own" })
        assertEquals(setOf("shared", "lead", "visible"), sidebarRoster(bots + group).map(Bot::id).toSet())
        assertEquals(setOf("own", "shared", "detached", "lead", "hidden", "visible"),
            sidebarRoster(bots + group.copy(hidden = false)).map(Bot::id).toSet())
    }

    @Test fun theLeadIsPlacedAndMovedLikeAnyBot() {
        val bots = listOf(Bot("pin", pinned = true, lastAt = 9), Bot("a", position = 1, lastAt = 5), Bot("lead", lead = true, position = 3, lastAt = 1))
        val sorted = roster(bots)
        assertEquals(listOf("pin", "a", "lead"), sorted.map(Bot::id))
        assertEquals(listOf("pin", "lead", "a"), moved(sorted, "lead", -1))
        assertNull(moved(sorted, "lead", 1))
    }
}
