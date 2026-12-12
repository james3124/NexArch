package dev.nexarch.ui.browse

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.nexarch.util.Paths
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

/** Listing order for the file explorer (plan §7.4). */
enum class BrowseSort { NAME, SIZE, DATE }

/**
 * File explorer state (plan §7.4): current directory persisted in
 * the SavedStateHandle, sorted listings loaded off the main
 * thread, capped with a truncated flag for oversized folders.
 */
class BrowseViewModel(private val savedStateHandle: SavedStateHandle) : ViewModel() {

    var currentDir by mutableStateOf(
        savedStateHandle.get<String>("browse_path")
            ?.let(::File)
            ?.takeIf { it.isDirectory }
            ?: Paths.defaultBrowseRoot(),
    )
        private set

    var entries by mutableStateOf<List<File>>(emptyList())
        private set

    var error by mutableStateOf<String?>(null)
        private set

    var truncated by mutableStateOf(false)
        private set

    var loading by mutableStateOf(false)
        private set

    var sortMode by mutableStateOf(BrowseSort.NAME)
        private set

    private var loadJob: kotlinx.coroutines.Job? = null

    init {
        load()
    }

    fun setSort(mode: BrowseSort) {
        sortMode = mode
        load()
    }

    fun open(dir: File) {
        if (!dir.isDirectory) {
            error = "Cannot open this folder"
            entries = emptyList()
            return
        }
        currentDir = dir
        savedStateHandle["browse_path"] = dir.absolutePath
        entries = emptyList()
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

    fun createFolder(name: String): Boolean {
        val clean = name.trim().trim('/').trim('\\')
        if (clean.isEmpty() || clean.contains('/') || clean.contains('\\')) {
            error = "Invalid folder name"
            return false
        }
        val created = runCatching { File(currentDir, clean).mkdirs() }.getOrDefault(false)
        if (created) {
            load()
        } else {
            error = "Couldn't create that folder"
        }
        return created
    }

    private fun load() {
        val dir = currentDir
        val mode = sortMode
        // Generation guard (import-audit #7): cancel the previous
        // load so a slow older listing can never overwrite a newer one.
        loadJob?.cancel()
        loading = true
        loadJob = viewModelScope.launch {
            try {
            val result = withContext(Dispatchers.IO) {
                runCatching {
                    // null listFiles (denied/unmounted/deleted) is an
                    // ERROR, not a successful empty listing.
                    val all = dir.listFiles()?.toList()
                        ?: throw IllegalStateException("Cannot open this folder")
                    val sorted = when (mode) {
                        BrowseSort.NAME -> all.sortedWith(
                            compareBy<File> { !it.isDirectory }.thenBy { it.name.lowercase() },
                        )
                        BrowseSort.SIZE -> all.sortedWith(
                            compareBy<File> { !it.isDirectory }.thenByDescending { it.length() },
                        )
                        BrowseSort.DATE -> all.sortedWith(
                            compareBy<File> { !it.isDirectory }.thenByDescending { it.lastModified() },
                        )
                    }
                    sorted to (all.size > MAX_ENTRIES)
                }
            }
            result.fold(
                onSuccess = { (list, wasTruncated) ->
                    entries = list.take(MAX_ENTRIES)
                    truncated = wasTruncated || list.size > MAX_ENTRIES
                    error = null
                },
                onFailure = {
                    entries = emptyList()
                    truncated = false
                    error = it.message ?: "Cannot open this folder"
                },
            )
            } finally {
                loading = false
            }
        }
    }

    private companion object {
        const val MAX_ENTRIES = 10_000
    }
}
