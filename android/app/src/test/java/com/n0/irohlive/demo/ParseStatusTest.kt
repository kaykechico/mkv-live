package com.n0.irohlive.demo

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** The 6-line status protocol Rust writes (`getStatusLine`) and Kotlin parses. */
class ParseStatusTest {
    @Test
    fun liveDirect() {
        val s = parseStatus("live\n720p\ndirect 14\naudio\n120")
        assertFalse(s.ended)
        assertEquals("720p", s.rendition)
        assertFalse(s.relayed)
        assertEquals(14L, s.pingMs)
        assertFalse(s.muted)
        assertEquals(120L, s.idleMs)
    }

    @Test
    fun noPlayer() {
        val s = parseStatus("ended\n\n\naudio\n0")
        assertTrue(s.ended)
        assertNull(s.rendition)
        assertFalse(s.relayed)
        assertNull(s.pingMs)
        assertFalse(s.muted)
        assertEquals(0L, s.idleMs)
    }

    @Test
    fun lostIsAlsoEnded() {
        val s = parseStatus("lost\n720p\ndirect 9\naudio\n4000")
        assertTrue(s.ended)
        assertTrue(s.lost)
        assertFalse(parseStatus("ended\n\n\naudio\n0").lost)
    }

    @Test
    fun relayedAndMuted() {
        val s = parseStatus("live\n1080p\nrelayed\nmute\n3500")
        assertFalse(s.ended)
        assertEquals("1080p", s.rendition)
        assertTrue(s.relayed)
        assertNull(s.pingMs)
        assertTrue(s.muted)
        assertEquals(3500L, s.idleMs)
    }

    @Test
    fun failures() {
        val s = parseStatus("live\n\n\nfailed\n10\nfailed")
        assertTrue(s.soundFailed)
        assertTrue(s.videoFailed)
        assertFalse(s.muted)
        val ok = parseStatus("live\n720p\n\naudio\n10\nok")
        assertFalse(ok.soundFailed)
        assertFalse(ok.videoFailed)
    }
}
