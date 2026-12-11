package dev.nexarch.ui.library

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import dev.nexarch.domain.library.GameSort
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.model.Game
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

/**
 * Library screen state (plan §3.5). Plain remembered class in M1;
 * converts to a lifecycle ViewModel with a factory in M3.
 */
class LibraryViewModel(private val repo: LibraryRepository) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)

    var sort by mutableStateOf(GameSort.LAST_PLAYED)
        private set
    var query by mutableStateOf("")
        private set

    private val _games = MutableStateFlow<List<Game>>(emptyList())
    val games: StateFlow<List<Game>> = _games

    /** Invoked (main thread) after a folder registration completes. */
    var onRegistered: ((Game) -> Unit)? = null

    private var collectJob: Job? = null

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
        scope.launch {
            val game = withContext(Dispatchers.IO) {
                repo.registerFolder(File(path))
            }
            onRegistered?.invoke(game)
        }
    }

    fun refresh() {
        scope.launch(Dispatchers.IO) { repo.refreshStates() }
    }

    fun clear() {
        scope.cancel()
    }

    private fun restart() {
        collectJob?.cancel()
        collectJob = scope.launch {
            repo.observeGames(sort).collect { _games.value = it }
        }
    }
}
