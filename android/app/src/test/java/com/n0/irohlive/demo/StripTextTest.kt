package com.n0.irohlive.demo

import com.n0.irohlive.demo.ui.connectionText
import com.n0.irohlive.demo.ui.renditionText
import org.junit.Assert.assertEquals
import org.junit.Test

/** The words of the strip under the video. */
class StripTextTest {
    private val offered = listOf("1080p", "720p")

    @Test
    fun rendition() {
        assertEquals("Aguardando vídeo", renditionText(null, null, offered))
        assertEquals("Exibindo 1080p", renditionText(null, "1080p", offered))
        assertEquals("Exibindo 720p", renditionText("720p", "720p", offered))
        assertEquals("Exibindo 1080p, trocando para 720p", renditionText("720p", "1080p", offered))
        assertEquals("Exibindo 1080p: 480p não está disponível", renditionText("480p", "1080p", offered))
        assertEquals("Exibindo 1080p (sem áudio)", renditionText(null, "1080p", offered, muted = true))
        assertEquals("Exibindo 1080p (o som falhou)", renditionText(null, "1080p", offered, soundFailed = true))
        assertEquals("O vídeo falhou neste aparelho.", renditionText("720p", null, offered, videoFailed = true))
        assertEquals("O vídeo falhou neste aparelho. (o som falhou)", renditionText(null, null, offered, soundFailed = true, videoFailed = true))
    }

    @Test
    fun connection() {
        assertEquals("Direto", connectionText(null))
        assertEquals("Direto, ping 14 ms", connectionText(14))
    }
}
