package com.n0.irohlive.demo

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** What the session does when a stream stops, and what it takes as a code. */
class SessionRulesTest {
    private val invalid = "Código inválido. Confira se copiou o código inteiro."

    @Test
    fun onlyADroppedLinkReconnects() {
        val live = parseStatus("live\n720p\ndirect 9\naudio\n40\nok")
        assertNull(streamEnd(live, relayLost = false))
        assertEquals(StreamEnd.PathLost, streamEnd(live, relayLost = true))
        assertEquals(StreamEnd.LinkLost, streamEnd(parseStatus("lost\n\n\naudio\n20000\nok"), relayLost = false))
        val ended = parseStatus("ended\n\n\naudio\n0\nok")
        assertEquals(StreamEnd.Ended, streamEnd(ended, relayLost = false))
        // The transmitter stopped: the relay path it left behind changes nothing.
        assertEquals(StreamEnd.Ended, streamEnd(ended, relayLost = true))
    }

    @Test
    fun retriesForSixtySecondsAndGivesUpOnASecondRefusal() {
        assertTrue(shouldRetry(null, null, 0))
        assertTrue(shouldRetry("Sem resposta", null, 57_999))
        assertFalse(shouldRetry("Sem resposta", null, 58_000))
        // A session that dies before the announce also reads as a refusal: one is not enough.
        assertTrue(shouldRetry(invalid, null, 0))
        assertTrue(shouldRetry(invalid, "Sem resposta", 0))
        assertTrue(shouldRetry("Sem resposta", invalid, 0))
        assertFalse(shouldRetry(invalid, invalid, 0))
        assertFalse(shouldRetry(invalid, null, 58_000))
    }

    /** A stream already over keeps the volume: the next one must not start silent. */
    @Test
    fun unpluggingMutesOnlyAStreamPlayingOrBeingDialled() {
        assertTrue(mutesOnUnplug(volume = 70, handle = 1, connecting = false))
        // Connecting or reconnecting: there is no session yet, and its sound must not come out of the speaker.
        assertTrue(mutesOnUnplug(volume = 70, handle = 0, connecting = true))
        assertFalse(mutesOnUnplug(volume = 70, handle = 0, connecting = false))
        assertFalse(mutesOnUnplug(volume = 0, handle = 1, connecting = false))
    }

    @Test
    fun oversizedPasteIsNoCode() {
        assertEquals("ilv1:abc", cleanCode(" ilv1:a\nbc "))
        assertEquals(4096, cleanCode("a".repeat(4096))?.length)
        assertNull(cleanCode("a".repeat(4097)))
    }

    /** The pastes of the `parse_codigo` tests in `src/escolha.rs`; opening the ticket is the native side's job. */
    @Test
    fun takesAPastedCodeAsTheDesktopDoes() {
        val code = "ilv1:abc/mkv-live-0123"
        val old = "ilv1:old/mkv-live-4567"
        fun dialled(pasted: String) = dialText(cleanCode(pasted)!!)
        val pastes = mapOf(
            // Spaces, breaks and the invisible characters of a chat.
            "  $code\n" to code,
            "ilv1:abc/mkv\n-live-0123" to code,
            "ilv1:abc/ mkv-live-0123" to code,
            "ilv1:abc/\u200bmkv-live-0123" to code,
            "\uFEFF$code\u200E" to code,
            "ILV1:abc" to "ILV1:abc",
            // Talk goes along: the native side takes the last `ilv1:` that opens.
            "entra aí: $code" to "entraa:$code",
            "\"$code\"" to "\"$code\"",
            "$code." to "$code.",
            "ó o código → $code ← é esse, vem çá" to "ocdigo${code}esse,vem",
            "Código: ilv1:abc/mkv\n-live-0123, entra!" to "Cdigo:$code,entra!",
            "o de ontem era $old, o de hoje é $code" to "odeontemera$old,odehoje$code",
            "o código ilv1: é esse: $code" to "ocdigoilv1:esse:$code",
            "$code (começa com ilv1:)" to "$code(comeacomilv1:)",
        )
        for ((pasted, expected) in pastes) assertEquals(pasted, expected, dialled(pasted))
        assertNull(dialled("abc"))
        assertNull(dialled("mkv-live-0123456789abcdef0123456789abcdef"))
        // Nothing visible: the field stays empty and Assistir asks for the code.
        assertEquals("", cleanCode("  \n"))
    }

    @Test
    fun aCodeThatWorkedIsNotCalledInvalid() {
        val lost = "A transmissão parou: ela terminou ou a conexão caiu."
        assertEquals(lost, failureText(invalid, reconnecting = true))
        assertEquals(lost, failureText(null, reconnecting = true))
        assertEquals("Sem resposta", failureText("Sem resposta", reconnecting = true))
        assertEquals(invalid, failureText(invalid, reconnecting = false))
        assertEquals("Não foi possível conectar. Tente de novo.", failureText(null, reconnecting = false))
    }
}
