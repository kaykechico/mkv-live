package com.n0.irohlive.demo.ui

import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.Font
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.em
import androidx.compose.ui.unit.sp
import com.n0.irohlive.demo.R

/*
 * Noite deco: the same tokens as the desktop app (`src/ui.rs`). Flat: no
 * grey, gradient, glow or blur. CREME reaches 4.5:1 on NOITE, VERMELHO,
 * SANGUE and both other skies; VERMELHO_VIVO is for lines and indicators only.
 */

/** Panel ground (NOITE). */
val Night = Color(0xFF0E0A0A)

/** Raised panel (PAINEL). */
val Panel = Color(0xFF150D0D)

/** Hairlines and the dim bat (LINHA). */
val Line = Color(0xFF3D1517)

/** Body text and outlines (CREME). */
val Cream = Color(0xFFEFE3C6)

/** Secondary text, tinted from the cream, never grey (CREME_SUAVE). */
val CreamSoft = Color(0xFFB59A8A)

/** Primary button fill (VERMELHO). */
val Red = Color(0xFFB3191D)

/** Strip top line, focus, indicators (VERMELHO_VIVO). */
val RedBright = Color(0xFFE0262D)

/** Buildings and bat (SILHUETA). */
val Silhouette = Color(0xFF0B0909)

/** 8 dp module. */
val Module = 8.dp

/** 6 dp radius. */
val Radius = RoundedCornerShape(6.dp)

private val DecoColors = darkColorScheme(
    primary = Red,
    onPrimary = Cream,
    primaryContainer = Red,
    onPrimaryContainer = Cream,
    secondary = CreamSoft,
    onSecondary = Night,
    background = Night,
    onBackground = Cream,
    surface = Night,
    onSurface = Cream,
    surfaceVariant = Panel,
    onSurfaceVariant = CreamSoft,
    surfaceTint = Night,
    surfaceContainerLowest = Night,
    surfaceContainerLow = Night,
    surfaceContainer = Night,
    surfaceContainerHigh = Night,
    surfaceContainerHighest = Night,
    outline = Line,
    outlineVariant = Line,
    error = RedBright,
    onError = Night,
)

private val Inter = FontFamily(
    Font(R.font.inter_regular, FontWeight.Normal),
    Font(R.font.inter_semibold, FontWeight.SemiBold),
)

private val Display = FontFamily(Font(R.font.big_shoulders_display_black, FontWeight.Black))

private fun inter(size: Int, weight: FontWeight, line: Int) = TextStyle(
    fontFamily = Inter,
    fontWeight = weight,
    fontSize = size.sp,
    lineHeight = line.sp,
)

/** Big Shoulders Display Black with slightly open tracking; callers uppercase the text. */
private fun display(size: Int, line: Int) = TextStyle(
    fontFamily = Display,
    fontWeight = FontWeight.Black,
    fontSize = size.sp,
    lineHeight = line.sp,
    letterSpacing = 0.04.em,
)

/**
 * Inter for body text. Big Shoulders for the panel word (`displaySmall`), the
 * title (`titleLarge`) and the button and alert words (`labelLarge`). The code
 * is monospace (`headlineSmall`).
 */
private val DecoType = Typography(
    displaySmall = display(40, 48),
    headlineSmall = TextStyle(fontFamily = FontFamily.Monospace, fontSize = 18.sp, lineHeight = 26.sp),
    titleLarge = display(28, 32),
    titleMedium = inter(16, FontWeight.SemiBold, 24),
    bodyLarge = inter(16, FontWeight.Normal, 24),
    bodyMedium = inter(14, FontWeight.Normal, 20),
    bodySmall = inter(12, FontWeight.Normal, 16),
    labelLarge = display(18, 24),
    labelMedium = inter(12, FontWeight.SemiBold, 16),
    labelSmall = inter(11, FontWeight.SemiBold, 16),
)

private val DecoShapes = Shapes(
    extraSmall = Radius,
    small = Radius,
    medium = Radius,
    large = Radius,
    extraLarge = Radius,
)

/** Wraps [content] in the app's Material 3 theme. */
@Composable
fun DecoTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = DecoColors,
        typography = DecoType,
        shapes = DecoShapes,
        content = content,
    )
}
