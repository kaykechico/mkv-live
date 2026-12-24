package com.n0.irohlive.demo.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.RowScope
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp

/** The 48 dp touch target Material asks for. */
private val Target = 48.dp

/** TalkBack says [text] as it shows up: a live region only speaks when a node that was already there changes. */
@Composable
fun Announce(text: String) {
    val view = LocalView.current
    LaunchedEffect(text) { view.announceForAccessibility(text) }
}

/** Solid red action, cream display label. */
@Composable
fun PrimaryButton(text: String, onClick: () -> Unit, modifier: Modifier = Modifier) {
    Button(
        onClick = onClick,
        modifier = modifier.heightIn(min = Target),
        shape = Radius,
        colors = ButtonDefaults.buttonColors(containerColor = Red, contentColor = Cream),
    ) {
        Text(text.uppercase(), style = MaterialTheme.typography.labelLarge)
    }
}

/** 1 dp cream outline action. */
@Composable
fun SecondaryButton(
    text: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    trailing: @Composable (RowScope.() -> Unit)? = null,
) {
    OutlinedButton(
        onClick = onClick,
        enabled = enabled,
        modifier = modifier.heightIn(min = Target),
        shape = Radius,
        border = BorderStroke(1.dp, Cream),
        colors = ButtonDefaults.outlinedButtonColors(contentColor = Cream),
    ) {
        // Empty text: the caller shows only a trailing value.
        if (text.isNotEmpty()) {
            Text(text.uppercase(), style = MaterialTheme.typography.labelLarge, maxLines = 1, overflow = TextOverflow.Ellipsis)
        }
        trailing?.invoke(this)
    }
}
