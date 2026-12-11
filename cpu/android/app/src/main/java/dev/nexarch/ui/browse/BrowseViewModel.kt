package dev.nexarch.ui.browse

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import dev.nexarch.util.Paths
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

/**
 * File explorer state (plan §7.4): current directory + sorted
 * listing, loaded off the main thread. Folders first, then name.
 */
class BrowseViewModel {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)

    var currentDir by mutableStateOf(Paths.defaultBrowseRoot())
        private set
    var entries by mutableStateOf<List<File>>(emptyList())
        private set
    var error by mutableStateOf<String?>(null)
        private set

    init {
        load()
    }

    fun open(dir: File) {
        currentDir = dir
        load()
    }

    /** Returns false at the filesystem root (caller should pop). */
    fun up(): Boolean {
        val parent = currentDir.parentFile
        return if (parent != null && parent != currentDir) {
            open(parent)
            true
        } else {
            false
        }
    }

    fun clear() = scope.cancel()

    private fun load() {
        val dir = currentDir
        scope.launch {
            val result = withContext(Dispatchers.IO) {
                runCatching {
                    dir.listFiles()
                        ?.sortedWith(compareBy<File> { !it.isDirectory }.thenBy { it.name.lowercase() })
                        ?.take(MAX_ENTRIES)
                        ?: emptyList()
                }
            }
            result.fold(
                onSuccess = { entries = it; error = null },
                onFailure = { entries = emptyList(); error = it.message ?: "Cannot open this folder" },
            )
        }
    }

    private companion object {
        const val MAX_ENTRIES = 10_000
    }
}
