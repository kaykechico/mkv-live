package com.n0.irohlive.demo.ui

import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import com.n0.irohlive.demo.Updater

/**
 * A newer release, said quietly on the code screen: Atualizar downloads it and opens the system installer.
 * Refused, cancelled or blocked there, the person comes back to the same button.
 */
@Composable
fun UpdateNotice(beside: Boolean) {
    val version = Updater.version ?: return
    val context = LocalContext.current
    val notOpened = "Este aparelho não abriu o instalador. Baixe a versão nova no GitHub."
    // Android's "install unknown apps" screen for this app: back from it, the install goes on.
    val allow = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) {
        if (context.packageManager.canRequestPackageInstalls()) {
            // Not ready: the process died on that screen. The button stays for the person to ask again.
            Updater.install = Updater.ready
        } else {
            Updater.message = "Para instalar, permita que o MKV Live instale apps e toque em Atualizar."
        }
    }
    fun install() {
        // The system may have emptied the cache meanwhile.
        if (!Updater.apk(context).exists()) return Updater.download(context)
        Updater.message = null
        try {
            if (context.packageManager.canRequestPackageInstalls()) {
                context.startActivity(Updater.installer(context))
            } else {
                val own = Uri.parse("package:${context.packageName}")
                allow.launch(Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, own))
            }
        } catch (e: ActivityNotFoundException) {
            Updater.message = notOpened
        } catch (e: SecurityException) {
            Updater.message = notOpened
        }
    }
    LaunchedEffect(Updater.install) {
        if (Updater.install) {
            Updater.install = false
            install()
        }
    }

    val status = Updater.message ?: "Baixando a versão $version...".takeIf { Updater.downloading }
    status?.let { Announce(it) }
    val words = @Composable { modifier: Modifier ->
        Column(modifier, verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text("Versão $version disponível", style = MaterialTheme.typography.bodyMedium, color = Cream)
            status?.let { Text(it, style = MaterialTheme.typography.bodyMedium, color = CreamSoft) }
            if (Updater.downloading) {
                LinearProgressIndicator(modifier = Modifier.fillMaxWidth(), color = RedBright, trackColor = Line)
            }
        }
    }
    val button = @Composable { modifier: Modifier ->
        // Disabled while downloading, not gone: TalkBack's focus stays on it.
        SecondaryButton(
            "Atualizar",
            onClick = { if (Updater.ready) install() else Updater.download(context) },
            modifier = modifier,
            enabled = !Updater.downloading,
        )
    }
    val box = Modifier
        .fillMaxWidth()
        .border(1.dp, CreamSoft, Radius)
        .padding(horizontal = Module * 2, vertical = 12.dp)
    if (beside) {
        Row(box, Arrangement.spacedBy(Module * 2), Alignment.CenterVertically) {
            words(Modifier.weight(1f))
            button(Modifier)
        }
    } else {
        Column(box, Arrangement.spacedBy(Module)) {
            words(Modifier)
            button(Modifier.align(Alignment.End))
        }
    }
}
