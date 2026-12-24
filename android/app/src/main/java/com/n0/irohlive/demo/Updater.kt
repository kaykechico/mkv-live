package com.n0.irohlive.demo

import android.content.Context
import android.content.Intent
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.os.Build
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.FileProvider
import androidx.core.content.pm.PackageInfoCompat
import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * Looks for a newer signed release, downloads it and checks it before the system installer sees it.
 *
 * One per process, so a recreated activity keeps the download. Every function is for the main thread.
 */
object Updater {
    private val scope = MainScope()

    /** The one check or download whose answer still counts. */
    private var attempt = 0L
    private var cleaned = false
    private var checked = false

    /** The newer release, null while none is known. */
    var version by mutableStateOf<String?>(null)
        private set

    var downloading by mutableStateOf(false)
        private set

    /** The APK is downloaded and passed the checks. */
    var ready by mutableStateOf(false)
        private set

    /** What went wrong after the person asked for the update. */
    var message by mutableStateOf<String?>(null)

    /** Asks the screen to open the installer, which it only does while on show. */
    var install by mutableStateOf(false)

    /** The downloaded APK, in the folder `res/xml/atualizacao.xml` shares. */
    fun apk(context: Context) = File(context.cacheDir, "atualizacao/mkv-live.apk")

    /** The code screen is idle: ask for a newer release, once. A check cut short is asked again. */
    fun idle(context: Context) {
        if (!cleaned) {
            // What an earlier run downloaded: installed by now, or not wanted.
            cleaned = true
            apk(context).parentFile?.deleteRecursively()
        }
        if (checked) return
        val mine = ++attempt
        scope.launch {
            val found = withContext(Dispatchers.IO) { IrohBridge.checkUpdate(BuildConfig.VERSION_NAME, mine) }
            if (mine != attempt || found == null) return@launch
            checked = true
            version = found.ifEmpty { null }
        }
    }

    /** Dialing or watching: the stream gets the network to itself. */
    fun busy() {
        // Nothing was ever asked, as in a build from someone's own source: the bridge stays out of it.
        if (attempt == 0L) return
        IrohBridge.cancelUpdate(attempt)
        attempt++
        downloading = false
        install = false
    }

    fun download(context: Context) {
        if (downloading) return
        val app = context.applicationContext
        val apk = apk(app)
        val mine = ++attempt
        downloading = true
        ready = false
        message = null
        scope.launch {
            val answer = withContext(Dispatchers.IO) {
                apk.parentFile?.mkdirs()
                IrohBridge.downloadUpdate(apk.path, mine)
            }
            val done = answer == IrohBridge.DOWNLOAD_DONE
            val accepted = done && withContext(Dispatchers.IO) { accepts(app, apk) }
            if (mine != attempt) return@launch
            downloading = false
            when {
                answer == IrohBridge.DOWNLOAD_NO_SPACE ->
                    message = "Falta espaço no aparelho para a atualização. Libere espaço e tente de novo."
                !done -> message = "Não deu para baixar a atualização. Tente de novo."
                !accepted -> {
                    apk.delete()
                    message = "A atualização não passou na conferência e foi apagada."
                }
                else -> {
                    ready = true
                    install = true
                }
            }
        }
    }

    /** Opens the system installer on the downloaded APK. */
    fun installer(context: Context): Intent {
        val uri = FileProvider.getUriForFile(context, "${context.packageName}.atualizacao", apk(context))
        return Intent(Intent.ACTION_VIEW)
            .setDataAndType(uri, "application/vnd.android.package-archive")
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    }

    @Suppress("DEPRECATION")
    private fun accepts(context: Context, apk: File): Boolean {
        val manager = context.packageManager
        // The older field too: some releases of Android leave `signingInfo` empty for a file not installed.
        val flags = PackageManager.GET_SIGNATURES or
            if (Build.VERSION.SDK_INT >= 28) PackageManager.GET_SIGNING_CERTIFICATES else 0
        val installed = identity(manager.getPackageInfo(context.packageName, flags)) ?: return false
        return acceptsUpdate(installed, identity(manager.getPackageArchiveInfo(apk.path, flags)))
    }

    @Suppress("DEPRECATION")
    private fun identity(info: PackageInfo?): ApkIdentity? = info?.let {
        val signers = (if (Build.VERSION.SDK_INT >= 28) it.signingInfo?.apkContentsSigners else null) ?: it.signatures
        ApkIdentity(
            it.packageName,
            PackageInfoCompat.getLongVersionCode(it),
            signers.orEmpty().map { signer -> signer.toCharsString() }.toSet(),
        )
    }
}
