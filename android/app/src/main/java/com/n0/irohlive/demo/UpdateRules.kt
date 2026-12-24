package com.n0.irohlive.demo

/** What tells whether one APK replaces another: its package, version and signing certificates. */
data class ApkIdentity(val packageName: String, val versionCode: Long, val signers: Set<String>)

/** [downloaded] may go to the installer: the same app as [installed], newer and signed by the same certificates. */
fun acceptsUpdate(installed: ApkIdentity, downloaded: ApkIdentity?): Boolean =
    downloaded != null &&
        downloaded.packageName == installed.packageName &&
        downloaded.versionCode > installed.versionCode &&
        downloaded.signers.isNotEmpty() &&
        downloaded.signers == installed.signers

/**
 * An update is only looked for, downloaded and shown by the released APK ([official]), on the idle code screen:
 * never over video, never while dialing.
 */
fun updateIdle(screen: Screen, connecting: Boolean, official: Boolean): Boolean =
    official && screen == Screen.Code && !connecting
