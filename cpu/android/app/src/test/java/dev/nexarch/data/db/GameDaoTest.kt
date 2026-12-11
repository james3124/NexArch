package dev.nexarch.data.db

import androidx.room.Room
import androidx.test.core.app.ApplicationProvider
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Room-backed repository storage (plan §19.1): in-memory DB,
 *  real generated DAO code, no device needed. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class GameDaoTest {

    private lateinit var db: NexDatabase

    @Before
    fun setup() {
        db = Room.inMemoryDatabaseBuilder(
            ApplicationProvider.getApplicationContext(),
            NexDatabase::class.java,
        ).allowMainThreadQueries().build()
    }

    @After
    fun teardown() {
        db.close()
    }

    private fun gameEntity(id: String = "g1") = GameEntity(
        id = id,
        title = "Test Game",
        titleCustomised = false,
        engineKind = "GENERIC_WIN32",
        engineConfidence = 0.3f,
        exeRelPath = "Test.exe",
        folderPath = "/games/Test",
        folderLabel = "Test",
        treeUri = null,
        exeSha256 = "abc123",
        sizeBytes = 1024,
        sizeMeasuredAt = 1,
        presetName = "Medium",
        state = "READY",
        createdAt = 1000,
        lastPlayedAt = null,
        playCount = 0,
    )

    @Test
    fun insertObserveUpdateById() = runBlocking {
        val dao = db.gameDao()
        dao.upsert(gameEntity())
        assertEquals(1, dao.observeAll().first().size)
        assertEquals("abc123", dao.idByExeHash("abc123").let { dao.byId(it!!)?.exeSha256 })

        dao.upsert(gameEntity().copy(state = "MISSING"))
        assertEquals("MISSING", dao.byId("g1")?.state)
    }

    @Test
    fun searchByTitleAndByFolderPath() = runBlocking {
        val dao = db.gameDao()
        dao.upsert(gameEntity())
        dao.upsert(
            gameEntity(id = "g2").copy(
                title = "Other Quest",
                folderPath = "/games/Other",
                folderLabel = "Other",
                exeSha256 = "def456",
            ),
        )
        dao.upsert(
            gameEntity(id = "g3").copy(
                title = "Test Quest II",
                exeSha256 = "ghi789",
            ),
        )
        val hits = dao.searchByTitle("%test%").first()
        assertEquals(2, hits.size)
        assertEquals(2, dao.byFolderPath("/games/Test").size)
        assertEquals(1, dao.byFolderPath("/games/Other").size)
    }

    @Test
    fun sessionRowsDanglingAndPrune() = runBlocking {
        // FK: sessions reference games(id); the parent row must exist.
        db.gameDao().upsert(gameEntity())
        val dao = db.playSessionDao()
        val base = PlaySessionEntity(
            id = "s1",
            gameId = "g1",
            startedAt = 1000,
            endedAt = null,
            exitCode = null,
            presented = false,
            framesPresented = 0,
            stepsExecuted = 0,
            apiCalls = 0,
            profileSnapshot = "preset=Medium",
            failureCode = null,
            ephemeral = false,
        )
        dao.upsert(base)
        assertEquals(1, dao.dangling().size)

        dao.upsert(base.copy(endedAt = 2000, presented = true))
        assertTrue(dao.dangling().isEmpty())
        assertEquals(1, dao.forGame("g1").size)
        assertEquals(1, dao.recent(10).size)
    }
}
