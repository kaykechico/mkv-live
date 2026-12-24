package com.n0.irohlive.demo

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** When the update is looked for and shown, and which downloaded APK may go to the installer. */
class UpdateRulesTest {
    private val installed = ApkIdentity("com.mkv.live", 3, setOf("ab"))

    @Test
    fun onlyTheSameAppNewerAndSignedByTheSameKeyIsInstalled() {
        assertTrue(acceptsUpdate(installed, installed.copy(versionCode = 4)))
        // Not an APK at all.
        assertFalse(acceptsUpdate(installed, null))
        assertFalse(acceptsUpdate(installed, installed.copy(packageName = "com.outro", versionCode = 4)))
        assertFalse(acceptsUpdate(installed, installed))
        assertFalse(acceptsUpdate(installed, installed.copy(versionCode = 2)))
        assertFalse(acceptsUpdate(installed, installed.copy(versionCode = 4, signers = setOf("cd"))))
        assertFalse(acceptsUpdate(installed, installed.copy(versionCode = 4, signers = setOf("ab", "cd"))))
        // Signatures that could not be read on either side prove nothing.
        val blind = installed.copy(signers = emptySet())
        assertFalse(acceptsUpdate(blind, blind.copy(versionCode = 4)))
    }

    @Test
    fun nothingIsAskedOrShownWhileDialingOrWatching() {
        assertTrue(updateIdle(Screen.Code, connecting = false, official = true))
        assertFalse(updateIdle(Screen.Code, connecting = true, official = true))
        assertFalse(updateIdle(Screen.Watch, connecting = false, official = true))
    }

    @Test
    fun aBuildFromSomeonesOwnSourceIsNeverOfferedTheRelease() {
        assertFalse(updateIdle(Screen.Code, connecting = false, official = false))
    }
}
