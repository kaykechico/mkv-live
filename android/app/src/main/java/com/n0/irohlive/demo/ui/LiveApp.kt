package com.n0.irohlive.demo.ui

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import androidx.activity.compose.BackHandler
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.platform.LocalContext
import androidx.core.content.ContextCompat
import com.n0.irohlive.demo.BuildConfig
import com.n0.irohlive.demo.Screen
import com.n0.irohlive.demo.SessionController
import com.n0.irohlive.demo.Updater
import com.n0.irohlive.demo.updateIdle
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.flow.collectLatest

/** The app: the code screen, or the video while watching. */
@Composable
fun LiveApp(controller: SessionController) {
    DecoTheme {
        // System Back while watching (or connecting) disconnects and returns to the code screen.
        val active = controller.screen is Screen.Watch || controller.connecting
        BackHandler(enabled = active) {
            controller.stop()
        }
        // Already while connecting: the session must not open on the speaker at full volume.
        if (active) MuteWhenUnplugged(controller)
        if (active) FollowNetwork(controller)
        if (active) HoldAudioFocus(controller)
        val context = LocalContext.current
        val idle = updateIdle(controller.screen, controller.connecting, BuildConfig.OFFICIAL)
        LaunchedEffect(context, idle) {
            if (idle) Updater.idle(context.applicationContext) else Updater.busy()
        }
        when (controller.screen) {
            Screen.Code -> CodeScreen(controller)
            Screen.Watch -> WatchScreen(controller)
        }
    }
}

/** Tells the session when the phone changes network, so it does not wait to notice by itself. */
@Composable
private fun FollowNetwork(controller: SessionController) {
    val context = LocalContext.current
    DisposableEffect(context, controller) {
        val manager = context.getSystemService(ConnectivityManager::class.java)
        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) = controller.networkChanged()
            override fun onLost(network: Network) = controller.networkChanged()
            override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) =
                controller.networkChanged()
        }
        manager.registerDefaultNetworkCallback(callback)
        onDispose { manager.unregisterNetworkCallback(callback) }
    }
}

/** Headphones pulled out: the volume goes to 0 before the speaker takes over. */
@Composable
private fun MuteWhenUnplugged(controller: SessionController) {
    val context = LocalContext.current
    DisposableEffect(context, controller) {
        val receiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context, intent: Intent) {
                if (intent.action == AudioManager.ACTION_AUDIO_BECOMING_NOISY) controller.muteForUnplug()
            }
        }
        ContextCompat.registerReceiver(
            context,
            receiver,
            IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY),
            ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        onDispose { context.unregisterReceiver(receiver) }
    }
}

/**
 * Other apps' music stops while this stream is heard, never for a stream without sound.
 * Losing the focus is ignored: the person may be in a call on this phone.
 */
@Composable
private fun HoldAudioFocus(controller: SessionController) {
    val context = LocalContext.current
    // An effect that watches the state, not one tied to composition: that one stops running
    // in the background, and the focus has to be given back when the app is left.
    LaunchedEffect(context, controller) {
        val manager = context.getSystemService(AudioManager::class.java)
        val request = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                    .build(),
            )
            .build()
        // `current` stays null until the first status, so `silent` is a real reading by then.
        // At volume 0 the person may be listening to something else.
        snapshotFlow {
            controller.current != null && !controller.silent && !controller.soundFailed && controller.volume > 0
        }
            .collectLatest { heard ->
                if (!heard) return@collectLatest
                manager.requestAudioFocus(request)
                try {
                    awaitCancellation()
                } finally {
                    manager.abandonAudioFocusRequest(request)
                }
            }
    }
}
