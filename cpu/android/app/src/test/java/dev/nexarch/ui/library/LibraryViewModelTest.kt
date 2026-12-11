package dev.nexarch.ui.library

import android.os.Looper
import dev.nexarch.domain.library.GameSort
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.model.EngineKind
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.PlaySession
import dev.nexarch.domain.session.GameProfile
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows
import org.robolectric.annotation.Config
import java.io.File
import java.util.concurrent.atomic.AtomicInteger

/**
 * LibraryViewModel state (plan §19.1): empty/populated emissions,
 * sort switching, query holding, refresh + register delegation.
 *
 * No kotlinx-coroutines-test on the test classpath, so the
 * ViewModel's main-dispatcher work is driven by idling
 * Robolectric's paused main looper; IO-dispatcher work
 * (register/refresh) is awaited by polling with a timeout.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class LibraryViewModelTest {

    private class FakeLibraryRepository(
        private val bySort: Map<GameSort, List<Game>>,
    ) : LibraryRepository {

        val refreshCalls = AtomicInteger(0)
        @Volatile
        var registeredFolder: File? = null

        override fun observeGames(sort: GameSort): Flow<List<Game>> =
            MutableStateFlow(bySort[sort] ?: emptyList())

        override suspend fun game(id: String): Game? =
            bySort.values.flatten().firstOrNull { it.id == id }

        override suspend fun registerFolder(folder: File, treeUri: String?): Game {
            registeredFolder = folder
            return Game(
                id = "registered-1",
                title = folder.name,
                exeRelPath = "Game.exe",
                folderPath = folder.absolutePath,
            )
        }

        override suspend fun registerPlanned(
            folder: File,
            exeRelPath: String,
            title: String,
            presetName: String,
            engineKind: EngineKind,
            confidence: Float,
            sizeBytes: Long,
            sha256: String,
            treeUri: String?,
            titleCustomised: Boolean,
        ): Game = error("not used by LibraryViewModel")

        override suspend fun remove(gameId: String) = error("not used by LibraryViewModel")

        override suspend fun refreshStates() {
            refreshCalls.incrementAndGet()
        }

        override suspend fun profileFor(game: Game): GameProfile =
            error("not used by LibraryViewModel")

        override suspend fun saveProfile(game: Game, profile: GameProfile) =
            error("not used by LibraryViewModel")

        override suspend fun recordSessionStart(session: PlaySession) =
            error("not used by LibraryViewModel")

        override suspend fun recordSessionEnd(session: PlaySession) =
            error("not used by LibraryViewModel")

        override suspend fun sessionsForGame(gameId: String): List<PlaySession> =
            error("not used by LibraryViewModel")

        override suspend fun recentSessions(limit: Int): List<PlaySession> =
            error("not used by LibraryViewModel")

        override suspend fun closeDanglingSessions() =
            error("not used by LibraryViewModel")

        override suspend fun gameFolders(): List<File> =
            error("not used by LibraryViewModel")

        override suspend fun relinkCheck(
            gameId: String,
            folder: File,
        ): dev.nexarch.domain.library.RelinkAssessment =
            error("not used by LibraryViewModel")

        override suspend fun relinkGame(
            gameId: String,
            folder: File,
            exeRelPath: String?,
        ): Game? = error("not used by LibraryViewModel")

        override suspend fun relocateGame(gameId: String, newFolder: File): Game? =
            error("not used by LibraryViewModel")

        override suspend fun findByExeHash(sha256: String): Game? =
            error("not used by LibraryViewModel")

        override suspend fun findByFolderPath(folderPath: String): List<Game> =
            error("not used by LibraryViewModel")

        override suspend fun ensureSidecars() =
            error("not used by LibraryViewModel")
    }

    private fun idleMain() {
        Shadows.shadowOf(Looper.getMainLooper()).idle()
    }

    private fun awaitUntil(description: String, condition: () -> Boolean) {
        val deadline = System.nanoTime() + TIMEOUT_MS * 1_000_000L
        while (System.nanoTime() < deadline) {
            idleMain()
            if (condition()) return
            Thread.sleep(10)
        }
        idleMain()
        assertTrue("timed out waiting for: $description", condition())
    }

    private fun game(id: String, title: String) = Game(
        id = id,
        title = title,
        exeRelPath = "$title.exe",
        folderPath = "/games/$title",
    )

    @Test
    fun emptyLibraryEmitsEmptyList() {
        val repo = FakeLibraryRepository(emptyMap())
        val viewModel = LibraryViewModel(repo)
        idleMain()
        assertEquals(emptyList<Game>(), viewModel.games.value)
    }

    @Test
    fun populatedLibraryEmitsRepositoryGames() {
        val games = listOf(game("g1", "Alpha"), game("g2", "Beta"))
        val repo = FakeLibraryRepository(mapOf(GameSort.LAST_PLAYED to games))
        val viewModel = LibraryViewModel(repo)
        idleMain()
        assertEquals(games, viewModel.games.value)
    }

    @Test
    fun setSortSwitchesEmission() {
        val byPlayed = listOf(game("g2", "Beta"), game("g1", "Alpha"))
        val byTitle = listOf(game("g1", "Alpha"), game("g2", "Beta"))
        val repo = FakeLibraryRepository(
            mapOf(
                GameSort.LAST_PLAYED to byPlayed,
                GameSort.TITLE to byTitle,
            ),
        )
        val viewModel = LibraryViewModel(repo)
        idleMain()
        assertEquals(byPlayed, viewModel.games.value)

        viewModel.updateSort(GameSort.TITLE)
        idleMain()
        assertEquals(GameSort.TITLE, viewModel.sort)
        assertEquals(byTitle, viewModel.games.value)
    }

    @Test
    fun setQueryHoldsSearchTextWithoutClearingGames() {
        val games = listOf(game("g1", "Alpha"))
        val repo = FakeLibraryRepository(mapOf(GameSort.LAST_PLAYED to games))
        val viewModel = LibraryViewModel(repo)
        idleMain()

        viewModel.updateQuery("alp")
        idleMain()
        assertEquals("alp", viewModel.query)
        // Filtering is a UI concern; the ViewModel only holds the text.
        assertEquals(games, viewModel.games.value)
    }

    @Test
    fun refreshDelegatesToRepository() {
        val repo = FakeLibraryRepository(emptyMap())
        val viewModel = LibraryViewModel(repo)
        idleMain()

        viewModel.refresh()
        awaitUntil("refreshStates called") { repo.refreshCalls.get() > 0 }
    }

    @Test
    fun registerFolderReportsRegisteredGame() {
        val repo = FakeLibraryRepository(emptyMap())
        val viewModel = LibraryViewModel(repo)
        var registered: Game? = null
        viewModel.onRegistered = { registered = it }
        idleMain()

        viewModel.registerFolder("/games/NewGame")
        awaitUntil("onRegistered fired") { registered != null }

        assertEquals("/games/NewGame", repo.registeredFolder?.absolutePath)
        assertEquals("registered-1", registered?.id)
        assertEquals("/games/NewGame", registered?.folderPath)
    }

    private companion object {
        const val TIMEOUT_MS = 5_000L
    }
}
