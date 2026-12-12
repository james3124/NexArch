package dev.nexarch.ui.library

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.nexarch.domain.library.GameSort
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.model.Game
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

/**
 * Library screen state (plan §3.5), lifecycle-scoped.
 */
class LibraryViewModel(
    private val repo: LibraryRepository,
    private val savedStateHandle: SavedStateHandle? = null,
) : ViewModel() {

    // Search query + sort survive process death (§3.5) via the
    // destination's SavedStateHandle when the NavHost provides one.
    var sort by mutableStateOf(
        savedStateHandle?.get<String>(KEY_SORT)?.let { name ->
            runCatching { GameSort.valueOf(name) }.getOrDefault(GameSort.LAST_PLAYED)
        } ?: GameSort.LAST_PLAYED,
    )
        private set
    var query by mutableStateOf(savedStateHandle?.get<String>(KEY_QUERY) ?: "")
        private set

    private val _games = MutableStateFlow<List<Game>>(emptyList())
    val games: StateFlow<List<Game>> = _games

    /** True until the first database emission arrives (skeleton state). */
    var loading by mutableStateOf(true)
        private set

    /** Invoked (main thread) after a folder registration completes. */
    var onRegistered: ((Game) -> Unit)? = null

    private var collectJob: Job? = null

    /** True while a pull-to-refresh stat sweep is running. */
    var refreshing by mutableStateOf(false)
        private set

    init {
        restart()
    }

    fun updateSort(next: GameSort) {
        sort = next
        savedStateHandle?.set(KEY_SORT, next.name)
        restart()
    }

    fun updateQuery(value: String) {
        query = value
        savedStateHandle?.set(KEY_QUERY, value)
    }

    /** Unregister only; files untouched (§7.1 long-press menu). */
    fun removeGame(gameId: String) {
        viewModelScope.launch {
            runCatching {
                withContext(Dispatchers.IO) { repo.remove(gameId) }
            }.onFailure { error ->
                dev.nexarch.util.ShellLog.log("library", "remove failed: ${error.message}")
            }
        }
    }

    fun registerFolder(path: String) {
        viewModelScope.launch {
            val game = runCatching {
                withContext(Dispatchers.IO) { repo.registerFolder(File(path)) }
            }.getOrNull() ?: run {
                dev.nexarch.util.ShellLog.log("library", "registerFolder failed for $path")
                return@launch
            }
            onRegistered?.invoke(game)
        }
    }

    private var refreshJob: Job? = null

    fun refresh() {
        // Single-flight (guard-audit): overlapping sweeps raced the
        // refreshing flag and each other's upserts.
        refreshJob?.cancel()
        refreshJob = viewModelScope.launch {
            refreshing = true
            try {
                withContext(Dispatchers.IO) { repo.refreshStates() }
            } catch (e: Exception) {
                dev.nexarch.util.ShellLog.log("library", "refresh failed: ${e.message}")
            } finally {
                refreshing = false
            }
        }
    }

    private fun restart() {
        collectJob?.cancel()
        collectJob = viewModelScope.launch {
            repo.observeGames(sort).collect {
                _games.value = it
                loading = false
            }
        }
    }

    private companion object {
        const val KEY_SORT = "library_sort"
        const val KEY_QUERY = "library_query"
    }
}
