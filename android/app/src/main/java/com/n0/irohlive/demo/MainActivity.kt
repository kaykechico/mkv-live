package com.n0.irohlive.demo

import android.graphics.Color
import android.media.AudioManager
import android.os.Bundle
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.LaunchedEffect
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.lifecycleScope
import com.n0.irohlive.demo.ui.LiveApp

/**
 * The app's only activity.
 *
 * It owns the [SessionController] and keeps the window in step with the screen
 * the controller is showing.
 */
class MainActivity : ComponentActivity() {
    private lateinit var controller: SessionController

    private companion object {
        const val STATE_CODE = "code"
        const val STATE_NOTICE = "notice"
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // The app is dark whatever the system theme is, so the bar icons are light.
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.dark(Color.TRANSPARENT),
            navigationBarStyle = SystemBarStyle.dark(Color.TRANSPARENT),
        )
        // The volume keys move the stream's volume even while nothing plays yet.
        volumeControlStream = AudioManager.STREAM_MUSIC
        controller = SessionController(this, lifecycleScope)
        // The pasted code and the alert survive a recreation the manifest does not cover.
        controller.codeDraft = savedInstanceState?.getString(STATE_CODE).orEmpty()
        controller.notice = savedInstanceState?.getString(STATE_NOTICE)

        setContent {
            val screen = controller.screen
            val connecting = controller.connecting
            LaunchedEffect(screen, connecting) { applyWindowMode(screen, connecting) }
            LiveApp(controller)
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putString(STATE_CODE, controller.codeDraft)
        outState.putString(STATE_NOTICE, controller.notice)
    }

    override fun onStop() {
        // Backgrounded, the stream would keep decoding at full rate. The code stays in the field.
        if (controller.screen is Screen.Watch || controller.connecting) {
            // A first connect had nothing on screen yet: only the connection stopped.
            val watching = controller.screen is Screen.Watch || controller.reconnecting
            controller.stop(
                if (watching) {
                    "A transmissão parou porque você saiu do app."
                } else {
                    "A conexão parou porque você saiu do app."
                },
            )
        }
        super.onStop()
    }

    override fun onDestroy() {
        controller.dispose()
        super.onDestroy()
    }

    /**
     * Hides the system bars while video is on screen and keeps the display
     * awake while connecting and for as long as it plays.
     */
    private fun applyWindowMode(screen: Screen, connecting: Boolean) {
        val playing = screen is Screen.Watch
        val insets = WindowInsetsControllerCompat(window, window.decorView)
        if (playing) {
            insets.systemBarsBehavior =
                WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            insets.hide(WindowInsetsCompat.Type.systemBars())
        } else {
            insets.show(WindowInsetsCompat.Type.systemBars())
        }
        if (playing || connecting) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
    }
}
