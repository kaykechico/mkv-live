package com.n0.irohlive.demo.ui

import android.content.res.Configuration
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ArrowDropDown
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.RadioButton
import androidx.compose.material3.RadioButtonDefaults
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.ColorFilter
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.n0.irohlive.demo.R
import com.n0.irohlive.demo.SessionController
import kotlin.math.roundToInt

/**
 * Watching: the video leads, a thin strip with a red top line stays below it.
 *
 * In landscape the video takes the whole height: a tap on it hides or shows the
 * strip, and a warning (frozen picture, no audio, quality not honoured) shows it again.
 */
@Composable
fun WatchScreen(controller: SessionController) {
    val landscape = LocalConfiguration.current.orientation == Configuration.ORIENTATION_LANDSCAPE
    var stripShown by remember { mutableStateOf(true) }
    // One effect per cause: a new one brings the strip back even while another is still on.
    val frozen = controller.stalledSecs != null
    val silent = controller.silent || controller.soundFailed
    val broken = controller.videoFailed
    val unplugged = controller.unplugged
    val unmet = controller.chosen != null && controller.chosen != controller.current
    LaunchedEffect(frozen) { if (frozen) stripShown = true }
    LaunchedEffect(silent) { if (silent) stripShown = true }
    LaunchedEffect(unmet) { if (unmet) stripShown = true }
    LaunchedEffect(broken) { if (broken) stripShown = true }
    LaunchedEffect(unplugged) { if (unplugged) stripShown = true }
    // Here, not in the strip: hiding and showing it must not say them again. No seconds: they are said once.
    if (frozen) Announce("Sem imagem")
    if (unplugged && !controller.silent) Announce(UNPLUGGED)
    Column(Modifier.fillMaxSize().background(Night)) {
        VideoSurface(
            controller.renderTarget,
            Modifier.weight(1f).fillMaxWidth().then(
                if (landscape) {
                    Modifier.clickable(
                        onClickLabel = "Mostrar ou ocultar os controles",
                        interactionSource = null,
                        indication = null,
                    ) { stripShown = !stripShown }
                } else {
                    Modifier
                },
            ),
        )
        if (!landscape || stripShown) Strip(controller)
    }
}

/**
 * What the strip says is on screen and, when a pinned quality was not honoured, why.
 * [muted] and [soundFailed] append why nothing is heard; [videoFailed] replaces the text.
 */
internal fun renditionText(
    chosen: String?,
    current: String?,
    renditions: List<String>,
    muted: Boolean = false,
    soundFailed: Boolean = false,
    videoFailed: Boolean = false,
): String {
    val text = when {
        videoFailed -> "O vídeo falhou neste aparelho."
        current == null -> "Aguardando vídeo"
        // The new decoder takes over after the old one stops, so a pinned rendition that exists is on its way.
        chosen != null && chosen != current && chosen in renditions -> "Exibindo $current, trocando para $chosen"
        chosen != null && chosen != current -> "Exibindo $current: $chosen não está disponível"
        else -> "Exibindo $current"
    }
    return when {
        muted -> "$text (sem áudio)"
        soundFailed -> "$text (o som falhou)"
        else -> text
    }
}

private const val UNPLUGGED = "Som em 0 % porque o fone saiu."

/** Strip text for a direct path, the same words as the desktop. */
internal fun connectionText(rttMs: Long?): String = if (rttMs == null) "Direto" else "Direto, ping $rttMs ms"

@Composable
private fun Strip(controller: SessionController) {
    // A short screen with large fonts: the strip scrolls rather than cut its last button, and the video keeps the rest.
    val tallest = (LocalConfiguration.current.screenHeightDp * 0.7f).dp
    Column(
        Modifier
            .fillMaxWidth()
            .heightIn(max = tallest)
            .background(Night)
            .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Horizontal + WindowInsetsSides.Bottom)),
    ) {
        HorizontalDivider(thickness = 2.dp, color = RedBright)
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = Module * 2, vertical = 4.dp),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            // Text, not colour: the state is the word, the bat only decorates it.
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(Module)) {
                val stalled = controller.stalledSecs
                // Only once video is on screen and moving: the line below says "Aguardando vídeo" until then.
                if (controller.current != null && stalled == null) {
                    Image(
                        painterResource(R.drawable.morcego),
                        contentDescription = null,
                        modifier = Modifier.size(width = 28.dp, height = 14.dp),
                        colorFilter = ColorFilter.tint(RedBright),
                    )
                    Text("AO VIVO", style = MaterialTheme.typography.labelLarge, color = Cream)
                }
                Spacer(Modifier.weight(1f))
                // A frozen picture replaces the ping: a dead broadcaster must not read "Direto, ping 14 ms".
                // The ping only exists once the path is direct and measured. Never truncated: it wraps.
                if (stalled != null) {
                    Text(
                        "Sem imagem há $stalled s",
                        style = MaterialTheme.typography.bodyMedium,
                        color = Cream,
                        // Constant description: N changes every second, and TalkBack would read it again each time.
                        modifier = Modifier.semantics { contentDescription = "Sem imagem" },
                    )
                } else {
                    controller.pingMs?.let {
                        Text(connectionText(it), style = MaterialTheme.typography.bodyMedium, color = CreamSoft)
                    }
                }
            }
            // Its own full-width line, up to 3 lines, so "trocando para" and "não está disponível" are never lost.
            Text(
                text = renditionText(
                    controller.chosen,
                    controller.current,
                    controller.renditions,
                    controller.silent,
                    controller.soundFailed,
                    controller.videoFailed,
                ),
                style = MaterialTheme.typography.bodyMedium,
                color = Cream,
                maxLines = 3,
                overflow = TextOverflow.Ellipsis,
                // Rarely changes ("(sem áudio)", "não está disponível", recovery): announce politely.
                modifier = Modifier.fillMaxWidth().semantics { liveRegion = LiveRegionMode.Polite },
            )
            if (controller.unplugged && !controller.silent) {
                Text(UNPLUGGED, style = MaterialTheme.typography.bodyMedium, color = Cream)
            }
            // Larger fonts leave less room in the same width, so the strip wraps sooner.
            val width = LocalConfiguration.current.screenWidthDp / LocalDensity.current.fontScale
            // In landscape the bar shares the buttons' row, so the strip covers no more of the video.
            val wide = width >= 600
            if (!wide && !controller.silent) VolumeBar(controller, Modifier.fillMaxWidth())
            // Under 400 dp side by side, "PARAR DE ASSISTIR" leaves the quality button too little at larger font scales.
            if (width < 400) {
                Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(Module)) {
                    QualityMenu(controller, Modifier.fillMaxWidth())
                    SecondaryButton("Parar de assistir", onClick = { controller.stop() }, modifier = Modifier.fillMaxWidth())
                }
            } else {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(Module, Alignment.End),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (wide && !controller.silent) VolumeBar(controller, Modifier.weight(1f))
                    QualityMenu(controller, Modifier.weight(1f))
                    // Natural width: an equal share cuts its label; the bar and the quality take the rest.
                    SecondaryButton("Parar de assistir", onClick = { controller.stop() })
                }
            }
        }
    }
}

/** Volume of this stream only; the phone's own volume still applies on top. */
@Composable
private fun VolumeBar(controller: SessionController, modifier: Modifier = Modifier) {
    Row(modifier, verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(Module)) {
        Text("Volume", style = MaterialTheme.typography.bodyMedium, color = Cream)
        Slider(
            value = controller.volume.toFloat(),
            onValueChange = { controller.changeVolume(it.roundToInt()) },
            valueRange = 0f..100f,
            modifier = Modifier.weight(1f).semantics { contentDescription = "Volume" },
            colors = SliderDefaults.colors(thumbColor = Cream, activeTrackColor = RedBright, inactiveTrackColor = CreamSoft),
        )
        Text("${controller.volume}%", style = MaterialTheme.typography.bodyMedium, color = Cream)
    }
}

/** Auto, then the renditions the broadcast offers. */
@Composable
private fun QualityMenu(controller: SessionController, modifier: Modifier = Modifier) {
    var open by remember { mutableStateOf(false) }
    val chosen = controller.chosen
    Box(modifier) {
        SecondaryButton(
            "",
            onClick = { open = true },
            modifier = Modifier.fillMaxWidth().semantics { contentDescription = "Qualidade: ${chosen ?: "Auto"}. Alterar" },
            // Only the value, in its own case ("AUTO", "720p"); the description carries the label.
            trailing = {
                Text(chosen ?: "AUTO", style = MaterialTheme.typography.labelLarge, maxLines = 1, overflow = TextOverflow.Ellipsis)
                Icon(Icons.Default.ArrowDropDown, contentDescription = null)
            },
        )
        DropdownMenu(
            expanded = open,
            onDismissRequest = { open = false },
            containerColor = Night,
            shadowElevation = 0.dp,
            tonalElevation = 0.dp,
            border = androidx.compose.foundation.BorderStroke(1.dp, CreamSoft),
        ) {
            val choices = listOf<String?>(null) + controller.renditions
            choices.forEach { name ->
                DropdownMenuItem(
                    // The radio dot has no semantics of its own: the item says it to TalkBack.
                    modifier = Modifier.semantics {
                        selected = name == chosen
                        role = Role.RadioButton
                    },
                    text = { Text(name ?: "Auto", style = MaterialTheme.typography.bodyLarge) },
                    leadingIcon = {
                        RadioButton(
                            selected = name == chosen,
                            onClick = null,
                            colors = RadioButtonDefaults.colors(selectedColor = RedBright, unselectedColor = Cream),
                        )
                    },
                    onClick = {
                        controller.selectRendition(name)
                        open = false
                    },
                )
            }
        }
    }
}
