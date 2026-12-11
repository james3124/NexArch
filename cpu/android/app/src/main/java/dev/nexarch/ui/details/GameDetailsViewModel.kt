package dev.nexarch.ui.details

import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.model.Game
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch

/** Details screen state (plan §7.2). */
class GameDetailsViewModel(private val repo: LibraryRepository) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)

    private val _game = MutableStateFlow<Game?>(null)
    val game: StateFlow<Game?> = _game

    fun load(id: String) {
        scope.launch {
            _game.value = repo.game(id)
        }
    }

    fun remove(id: String, onDone: () -> Unit) {
        scope.launch {
            repo.remove(id)
            onDone()
        }
    }

    fun clear() = scope.cancel()
}
