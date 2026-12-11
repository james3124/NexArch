package dev.nexarch.ui.library

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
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
class LibraryViewModel(private val repo: LibraryRepository) : ViewModel() {

    var sort by mutableStateOf(GameSort.LAST_PLAYED)
        private set
    var query by mutableStateOf("")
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

    fun setSort(next: GameSort) {
        sort = next
        restart()
    }

    fun setQuery(value: String) {
        query = value
    }

    fun registerFolder(path: String) {
        viewModelScope.launch {
            val game = withContext(Dispatchers.IO) {
                repo.registerFolder(File(path))
            }
            onRegistered?.invoke(game)
        }
    }

    fun refresh() {
        viewModelScope.launch {
            refreshing = true
            withContext(Dispatchers.IO) { repo.refreshStates() }
            refreshing = false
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
}
