package dev.nexarch.util

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.DocumentsContract
import androidx.core.content.ContextCompat
import java.io.File

/**
 * Storage path resolution (plan §14.3). The in-place playback model
 * needs real filesystem paths; SAF tree/document URIs are converted
 * here, in exactly one place, so the rest of the app is
 * version- and scheme-blind.
 */
object Paths {

    fun hasAllFilesAccess(context: Context): Boolean =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            Environment.isExternalStorageManager()
        } else {
            ContextCompat.checkSelfPermission(
                context,
                Manifest.permission.WRITE_EXTERNAL_STORAGE,
            ) == PackageManager.PERMISSION_GRANTED
        }

    /** Convert a SAF tree URI to a real [File] (may not exist yet;
     *  callers verify). Returns null for unparseable URIs. */
    fun resolveTreeUri(uri: Uri): File? =
        runCatching { DocumentsContract.getTreeDocumentId(uri) }
            .getOrNull()
            ?.let(::fileForDocumentId)

    /** Convert a SAF document URI to a real [File]. */
    fun resolveDocumentUri(uri: Uri): File? =
        runCatching { DocumentsContract.getDocumentId(uri) }
            .getOrNull()
            ?.let(::fileForDocumentId)

    /** Persist a SAF tree grant so the folder stays reachable
     *  across media changes (plan §14.3). */
    fun persistTreeUri(context: Context, uri: Uri) {
        runCatching {
            context.contentResolver.takePersistableUriPermission(
                uri,
                Intent.FLAG_GRANT_READ_URI_PERMISSION or
                    Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
            )
        }
    }

    /** Document ids look like `primary:Download/games` or
     *  `<sd-uuid>:games`. */
    private fun fileForDocumentId(documentId: String): File? {
        val separator = documentId.indexOf(':')
        if (separator < 0) return null
        val volumeId = documentId.substring(0, separator)
        val relative = documentId.substring(separator + 1)
        val base = if (volumeId == "primary") {
            Environment.getExternalStorageDirectory()
        } else {
            File("/storage/$volumeId")
        }
        val raw = if (relative.isEmpty()) base else File(base, relative)
        return runCatching { raw.canonicalFile }.getOrDefault(raw)
    }

    /** Where the browser starts: Downloads when present, else the
     *  primary external root. */
    fun defaultBrowseRoot(): File {
        val downloads = Environment.getExternalStoragePublicDirectory(
            Environment.DIRECTORY_DOWNLOADS,
        )
        return if (downloads.isDirectory) downloads else Environment.getExternalStorageDirectory()
    }
}
