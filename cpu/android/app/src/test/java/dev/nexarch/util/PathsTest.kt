package dev.nexarch.util

import android.net.Uri
import android.os.Environment
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.io.File

/**
 * SAF URI -> real path mapping (plan §14.3/§19.1).
 *
 * Runs under Robolectric: `Uri`/`DocumentsContract` are stubs that
 * throw on a plain JVM. URIs are built the way SAF hands them out
 * (`Uri.parse` of a `content://…/tree/<volume>%3A<path>` string).
 *
 * Primary-volume note: production resolves `primary` against
 * `Environment.getExternalStorageDirectory()` (Paths.kt), whose
 * value under Robolectric's shadow is sandbox-dependent — so the
 * primary case pins the mapping against that same base plus the
 * relative suffix, rather than a literal `/storage/emulated/0`.
 * The UUID-volume case is hardcoded `/storage/<uuid>` in
 * production and is asserted literally.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class PathsTest {

    @Test
    fun primaryTreeUriResolvesUnderExternalStorage() {
        val uri = Uri.parse(
            "content://com.android.externalstorage.documents/tree/primary%3ADownload%2FGames",
        )
        val resolved = Paths.resolveTreeUri(uri)
        val external = Environment.getExternalStorageDirectory()

        assertEquals(File(external, "Download/Games"), resolved)
        assertTrue(resolved!!.path.startsWith(external.path))
        assertTrue(resolved.path.endsWith("Download/Games"))
    }

    @Test
    fun uuidTreeUriResolvesUnderStorageVolume() {
        val uri = Uri.parse(
            "content://com.android.externalstorage.documents/tree/1234-ABCD%3AGames%2FMyGame",
        )
        val resolved = Paths.resolveTreeUri(uri)

        assertEquals(File("/storage/1234-ABCD/Games/MyGame"), resolved)
        assertTrue(resolved!!.path.startsWith("/storage/1234-ABCD/"))
    }

    @Test
    fun primaryRootTreeUriResolvesToBaseItself() {
        val uri = Uri.parse(
            "content://com.android.externalstorage.documents/tree/primary%3A",
        )
        assertEquals(
            Environment.getExternalStorageDirectory(),
            Paths.resolveTreeUri(uri),
        )
    }

    @Test
    fun documentUriResolvesLikeTreeUri() {
        val uri = Uri.parse(
            "content://com.android.externalstorage.documents/document/primary%3ADownload%2Ftiny_game.zip",
        )
        assertEquals(
            File(Environment.getExternalStorageDirectory(), "Download/tiny_game.zip"),
            Paths.resolveDocumentUri(uri),
        )
    }

    @Test
    fun documentIdWithoutVolumeSeparatorReturnsNull() {
        val uri = Uri.parse(
            "content://com.android.externalstorage.documents/tree/primary",
        )
        assertNull(Paths.resolveTreeUri(uri))
    }

    @Test
    fun unrelatedUriReturnsNull() {
        assertNull(Paths.resolveTreeUri(Uri.parse("content://example.com/foo")))
        assertNull(Paths.resolveDocumentUri(Uri.parse("content://example.com/foo/bar")))
    }
}
