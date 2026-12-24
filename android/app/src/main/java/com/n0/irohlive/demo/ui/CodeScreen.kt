package com.n0.irohlive.demo.ui

import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawWithCache
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ColorFilter
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.translate
import androidx.compose.ui.graphics.painter.Painter
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import com.n0.irohlive.demo.BuildConfig
import com.n0.irohlive.demo.R
import com.n0.irohlive.demo.SessionController
import com.n0.irohlive.demo.updateIdle
import kotlin.math.roundToInt

/** The code screen: the sky panel, the code field, Colar and Assistir. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun CodeScreen(controller: SessionController) {
    // Larger fonts leave less room in the same width, as in the watching strip.
    val room = LocalConfiguration.current.screenWidthDp / LocalDensity.current.fontScale
    val wide = room >= 600
    Scaffold(
        containerColor = Night,
        // Cutouts and the keyboard too, not only the system bars.
        contentWindowInsets = WindowInsets.safeDrawing,
        topBar = {
            Column {
                TopAppBar(
                    title = { Text("MKV LIVE", style = MaterialTheme.typography.titleLarge) },
                    // Same place and words as the desktop. The bar already ends 4 dp in: 16 dp, like the content.
                    actions = {
                        Text(
                            "v${BuildConfig.VERSION_NAME}",
                            style = MaterialTheme.typography.bodySmall,
                            color = CreamSoft,
                            modifier = Modifier.padding(end = 12.dp),
                        )
                    },
                    windowInsets = WindowInsets.safeDrawing.only(WindowInsetsSides.Horizontal + WindowInsetsSides.Top),
                    colors = TopAppBarDefaults.topAppBarColors(
                        containerColor = Night,
                        titleContentColor = Cream,
                    ),
                )
                HorizontalDivider(color = Line)
            }
        },
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
                .consumeWindowInsets(padding)
                .imePadding()
                .verticalScroll(rememberScrollState())
                .padding(Module * 2),
            verticalArrangement = Arrangement.spacedBy(Module * 2),
        ) {
            val connecting = controller.connecting
            DecoSky(
                state = if (connecting) SkyState.Connecting else SkyState.Ready,
                word = when {
                    controller.reconnecting -> "RECONECTANDO"
                    connecting -> "CONECTANDO"
                    else -> "PRONTO"
                },
            )
            controller.dropCause?.let {
                Announce(it)
                Text(it, style = MaterialTheme.typography.bodyMedium, color = Cream)
            }
            // Above the field: with the phone on its side, anything lower opens off screen.
            controller.notice?.let { Notice(it, beside = room >= 400, onSeen = { controller.notice = null }) }
            // A wide screen shows the code on a line or two: no room held for three.
            CodeField(controller, minLines = if (wide) 1 else 3)

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(Module),
            ) {
                if (connecting) {
                    // Narrow, on the left: a second tap on Assistir must not land here.
                    SecondaryButton("Cancelar", onClick = { controller.stop() })
                } else {
                    SecondaryButton("Colar", onClick = { controller.paste() })
                    // Its own width on a wide screen, as on the desktop: stretched, its label ends up far from everything.
                    PrimaryButton(
                        "Assistir",
                        onClick = { controller.watch() },
                        modifier = if (wide) Modifier else Modifier.weight(1f),
                    )
                }
            }
            // Last: it asks nothing of the person who came to watch.
            if (updateIdle(controller.screen, connecting, BuildConfig.OFFICIAL)) UpdateNotice(beside = room >= 400)
        }
    }
}

/** What the sky panel is saying; one value per state of the desktop `Ceu`. */
enum class SkyState { Ready, Connecting }

/** (sky, bat) for a state, the same colours as `cores_ceu` in `src/ui.rs`. */
internal fun skyColors(state: SkyState): Pair<Color, Color> = when (state) {
    SkyState.Ready -> Color(0xFF1C0D0E) to Line
    SkyState.Connecting -> Color(0xFF3D1214) to Silhouette
}

/** Top of a skyline building, as in the desktop `Topo`; the value is a fraction of the sky height. */
private sealed interface Top {
    data object Flat : Top
    data class Roof(val rise: Float) : Top
    data class Spire(val rise: Float) : Top
    data class Step(val rise: Float) : Top
}

/** (width, height, top) as fractions of the sky; the same table as `PREDIOS` in `src/ui.rs`. Widths sum to 1. */
private val Skyline: List<Triple<Float, Float, Top>> = listOf(
    Triple(0.06f, 0.16f, Top.Flat), Triple(0.05f, 0.26f, Top.Spire(0.09f)), Triple(0.06f, 0.20f, Top.Flat),
    Triple(0.05f, 0.30f, Top.Roof(0.08f)), Triple(0.07f, 0.18f, Top.Flat), Triple(0.05f, 0.27f, Top.Step(0.07f)),
    Triple(0.05f, 0.20f, Top.Flat), Triple(0.05f, 0.15f, Top.Flat), Triple(0.06f, 0.38f, Top.Step(0.08f)),
    Triple(0.05f, 0.44f, Top.Spire(0.11f)), Triple(0.06f, 0.34f, Top.Flat), Triple(0.04f, 0.45f, Top.Spire(0.10f)),
    Triple(0.03f, 0.28f, Top.Flat), Triple(0.06f, 0.22f, Top.Flat), Triple(0.05f, 0.27f, Top.Roof(0.03f)),
    Triple(0.07f, 0.17f, Top.Flat), Triple(0.05f, 0.26f, Top.Step(0.04f)), Triple(0.05f, 0.19f, Top.Flat),
    Triple(0.04f, 0.15f, Top.Flat),
)

/**
 * The sky panel: a sky, a silhouette skyline along the bottom with a 1 dp
 * outline on its top edges (LINHA, lighter in Pronto), the tinted bat, then the state word in cream display
 * type. Same geometry as the desktop `ceu`. The word shrinks to stay on one line
 * at large font scales.
 */
@Composable
fun DecoSky(state: SkyState, word: String, modifier: Modifier = Modifier) {
    val (sky, batColor) = skyColors(state)
    val bat = painterResource(R.drawable.morcego)
    // In Pronto the skyline is ~1.1:1 against the sky, so its edge is drawn lighter there, as `perfil_pronto` on the desktop.
    val edge = if (state == SkyState.Ready) CreamSoft.copy(alpha = 0.6f) else Line
    val style = MaterialTheme.typography.displaySmall
    // A wider screen starts over at full size.
    var scale by remember(word, LocalConfiguration.current.screenWidthDp) { mutableFloatStateOf(1f) }
    Box(modifier.fillMaxWidth().height(128.dp).clip(Radius)) {
        // The skyline paths depend on the size only: built here, they are rebuilt on a resize, not on every draw.
        Box(
            Modifier.fillMaxSize().drawWithCache {
                val buildings = skyline(size.width, size.height)
                onDrawBehind { drawSky(sky, batColor, bat, buildings, edge) }
            },
        )
        Text(
            text = word.uppercase(),
            style = style.copy(fontSize = style.fontSize * scale, lineHeight = style.lineHeight * scale),
            color = Cream,
            maxLines = 1,
            softWrap = false,
            onTextLayout = { if (it.didOverflowWidth && scale > 0.4f) scale *= 0.9f },
            modifier = Modifier
                .padding(Module * 2)
                .semantics { liveRegion = LiveRegionMode.Polite },
        )
    }
}

/** One skyline building ready to draw: its box and the open profile of its top. */
private class Building(val left: Float, val y: Float, val width: Float, val profile: Path)

/** The skyline for a sky of [w] x [h] px. */
private fun skyline(w: Float, h: Float): List<Building> {
    var edge = 0f
    return Skyline.map { (fw, fh, top) ->
        // Whole pixels, so neighbouring buildings leave no seam.
        val left = edge.roundToInt().toFloat()
        edge += fw * w
        val right = edge.roundToInt().toFloat()
        val y = h - fh * h
        val c = (left + right) / 2
        val width = right - left
        val points = when (top) {
            Top.Flat -> listOf(Offset(left, y), Offset(right, y))
            is Top.Roof -> listOf(Offset(left, y), Offset(c, y - top.rise * h), Offset(right, y))
            is Top.Spire -> listOf(
                Offset(left, y), Offset(c - 0.15f * width, y), Offset(c, y - top.rise * h),
                Offset(c + 0.15f * width, y), Offset(right, y),
            )
            is Top.Step -> {
                val (l, d, y2) = Triple(c - 0.3f * width, c + 0.3f * width, y - top.rise * h)
                listOf(Offset(left, y), Offset(l, y), Offset(l, y2), Offset(d, y2), Offset(d, y), Offset(right, y))
            }
        }
        // One open profile: filled it closes into the roof, spire or step; stroked it is the 1 dp top outline.
        val profile = Path().apply {
            moveTo(points[0].x, points[0].y)
            points.drop(1).forEach { lineTo(it.x, it.y) }
        }
        Building(left, y, width, profile)
    }
}

private fun DrawScope.drawSky(sky: Color, batColor: Color, bat: Painter, buildings: List<Building>, edge: Color) {
    val (w, h) = size
    drawRect(sky)

    val batW = (w * 0.25f).coerceIn(80.dp.toPx(), 150.dp.toPx())
    translate(w - batW - 3 * Module.toPx(), Module.toPx()) {
        with(bat) { draw(Size(batW, batW / 2), colorFilter = ColorFilter.tint(batColor)) }
    }

    val outline = Stroke(1.dp.toPx())
    for (b in buildings) {
        drawRect(Silhouette, Offset(b.left, b.y), Size(b.width, h - b.y))
        drawPath(b.profile, Silhouette)
        drawPath(b.profile, edge, style = outline)
    }
}

@Composable
private fun CodeField(controller: SessionController, minLines: Int) {
    OutlinedTextField(
        value = controller.codeDraft,
        onValueChange = controller::typeCode,
        modifier = Modifier.fillMaxWidth(),
        enabled = !controller.connecting,
        textStyle = MaterialTheme.typography.headlineSmall,
        // A label, not a contentDescription: TalkBack reads the label and the typed text.
        label = { Text("Código") },
        placeholder = {
            Text("Cole o código aqui", style = MaterialTheme.typography.bodyLarge)
        },
        minLines = minLines,
        shape = Radius,
        keyboardOptions = KeyboardOptions(
            capitalization = KeyboardCapitalization.None,
            autoCorrectEnabled = false,
            keyboardType = KeyboardType.Ascii,
            imeAction = ImeAction.Go,
        ),
        keyboardActions = KeyboardActions(onGo = { controller.watch() }),
        colors = OutlinedTextFieldDefaults.colors(
            focusedTextColor = Cream,
            unfocusedTextColor = Cream,
            disabledTextColor = CreamSoft,
            cursorColor = Cream,
            focusedBorderColor = RedBright,
            unfocusedBorderColor = CreamSoft,
            disabledBorderColor = CreamSoft,
            focusedContainerColor = Night,
            unfocusedContainerColor = Night,
            disabledContainerColor = Night,
            focusedLabelColor = CreamSoft,
            unfocusedLabelColor = CreamSoft,
            disabledLabelColor = CreamSoft,
            focusedPlaceholderColor = CreamSoft,
            unfocusedPlaceholderColor = CreamSoft,
            disabledPlaceholderColor = CreamSoft,
        ),
    )
}

/**
 * A held alert, laid out as on the desktop: "Alerta" in display type over the message, both on the left edge,
 * and Entendi to dismiss it [beside] them, or below when the screen is narrow.
 */
@Composable
private fun Notice(message: String, beside: Boolean, onSeen: () -> Unit) {
    Announce("Alerta: $message")
    val words = @Composable { modifier: Modifier ->
        Column(modifier, verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text("ALERTA", style = MaterialTheme.typography.labelLarge, color = Cream)
            Text(message, style = MaterialTheme.typography.bodyMedium, color = Cream)
        }
    }
    val box = Modifier
        .fillMaxWidth()
        .border(2.dp, Cream, Radius)
        .padding(horizontal = Module * 2, vertical = 12.dp)
    if (beside) {
        Row(box, Arrangement.spacedBy(Module * 2), Alignment.CenterVertically) {
            words(Modifier.weight(1f))
            SecondaryButton("Entendi", onClick = onSeen)
        }
    } else {
        Column(box, Arrangement.spacedBy(Module)) {
            words(Modifier)
            SecondaryButton("Entendi", onClick = onSeen, modifier = Modifier.align(Alignment.End))
        }
    }
}
