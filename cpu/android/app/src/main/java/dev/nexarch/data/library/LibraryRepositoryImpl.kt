package dev.nexarch.data.library

import dev.nexarch.data.db.GameDao
import dev.nexarch.data.db.PlaySessionDao
import dev.nexarch.data.db.toDomain
import dev.nexarch.data.db.toEntity
import dev.nexarch.domain.model.FAILURE_PROCESS_DIED
import dev.nexarch.data.files.CoverStore
import dev.nexarch.data.files.GameProfileStore
import dev.nexarch.domain.library.GameSort
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.GameState
import dev.nexarch.domain.model.PlaySession
import dev.nexarch.data.settings.Settings
import dev.nexarch.data.settings.SettingsRepository
import dev.nexarch.domain.model.EngineKind
import dev.nexarch.domain.session.GameProfile
import dev.nexarch.domain.session.ProfilePreset
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.io.File
import java.security.MessageDigest
import java.util.UUID

/**
 * Room-backed library (plan §10). Registration here is the thin M1
 * path: root-level exe scan + hash + sidecar. The full planner,
 * engine detection, and dedupe UX arrive with the import wizard (M2).
 */
class LibraryRepositoryImpl(
    private val dao: GameDao,
    private val sessionsDao: PlaySessionDao,
    private val profileStore: GameProfileStore = GameProfileStore(),
    private val coverStore: CoverStore = CoverStore(),
    private val settingsRepo: SettingsRepository? = null,
) : LibraryRepository {

    override fun observeGames(sort: GameSort): Flow<List<Game>> =
        dao.observeAll().map { entities ->
            val games = entities.map { it.toDomain() }
            when (sort) {
                GameSort.LAST_PLAYED -> games.sortedByDescending { it.lastPlayedAt ?: 0L }
                GameSort.TITLE -> games.sortedBy { it.title.lowercase() }
                GameSort.SIZE -> games.sortedByDescending { it.sizeBytes }
                GameSort.RECENTLY_ADDED -> games.sortedByDescending { it.createdAt }
            }
        }

    override suspend fun game(id: String): Game? = dao.byId(id)?.toDomain()

    override suspend fun registerFolder(folder: File, treeUri: String?): Game =
        withContext(Dispatchers.IO) {
            val exe = pickExecutable(folder)
            val now = System.currentTimeMillis()
            val game = Game(
                id = UUID.randomUUID().toString(),
                title = folder.name.ifBlank { "Game" },
                exeRelPath = exe?.name ?: "",
                folderPath = folder.absolutePath,
                treeUri = treeUri,
                exeSha256 = exe?.let(::sha256) ?: "",
                sizeBytes = folderSize(folder),
                presetName = "Medium",
                state = if (exe != null) GameState.READY else GameState.BROKEN,
                createdAt = now,
            )
            dao.upsert(game.toEntity())
            writeSidecarProfile(folder)
            runCatching { coverStore.ensureCoverFromIcon(folder, game.exeRelPath) }
            game
        }

    override suspend fun registerPlanned(
        folder: File,
        exeRelPath: String,
        title: String,
        presetName: String,
        engineKind: dev.nexarch.domain.model.EngineKind,
        confidence: Float,
        sizeBytes: Long,
        sha256: String,
        treeUri: String?,
        titleCustomised: Boolean,
    ): Game = withContext(Dispatchers.IO) {
        val exeFile = if (exeRelPath.isNotEmpty()) File(folder, exeRelPath) else null
        val game = Game(
            id = UUID.randomUUID().toString(),
            title = title.ifBlank { folder.name.ifBlank { "Game" } },
            titleCustomised = titleCustomised,
            engineKind = engineKind,
            engineConfidence = confidence,
            exeRelPath = exeRelPath,
            folderPath = folder.absolutePath,
            treeUri = treeUri,
            exeSha256 = sha256.ifEmpty { exeFile?.takeIf { it.isFile }?.let(::sha256) ?: "" },
            sizeBytes = sizeBytes,
            presetName = presetName,
            state = if (exeFile != null && exeFile.isFile) GameState.READY else GameState.BROKEN,
            createdAt = System.currentTimeMillis(),
        )
        dao.upsert(game.toEntity())
        writeSidecarProfile(folder, presetName, engineKind)
        runCatching { coverStore.ensureCoverFromIcon(folder, exeRelPath) }
        game
    }

    override suspend fun remove(gameId: String) = dao.delete(gameId)

    override suspend fun recordSessionStart(session: PlaySession) {
        sessionsDao.upsert(session.toEntity())
    }

    override suspend fun recordSessionEnd(session: PlaySession) {
        sessionsDao.upsert(session.toEntity())
        session.gameId?.let { gameId ->
            sessionsDao.pruneForGame(gameId)
            dao.byId(gameId)?.let { entity ->
                dao.upsert(
                    entity.copy(
                        lastPlayedAt = session.endedAt ?: session.startedAt,
                        playCount = entity.playCount + 1,
                    ),
                )
            }
        }
    }

    override suspend fun sessionsForGame(gameId: String): List<PlaySession> =
        sessionsDao.forGame(gameId).map { it.toDomain() }

    override suspend fun recentSessions(limit: Int): List<PlaySession> =
        sessionsDao.recent(limit).map { it.toDomain() }

    override suspend fun closeDanglingSessions() {
        sessionsDao.dangling().forEach { entity ->
            sessionsDao.upsert(
                entity.copy(
                    endedAt = entity.startedAt,
                    failureCode = FAILURE_PROCESS_DIED,
                ),
            )
        }
    }

    override suspend fun gameFolders(): List<File> =
        dao.observeAll().first().map { File(it.folderPath) }

    override suspend fun relinkGame(gameId: String, folder: File): Game? =
        withContext(Dispatchers.IO) {
            val entity = dao.byId(gameId) ?: return@withContext null
            val exe = File(folder, entity.exeRelPath).takeIf { it.isFile }
                ?: pickExecutable(folder)
                ?: return@withContext null
            val rel = exe.relativeTo(folder).path.replace(File.separatorChar, '/')
            val updated = entity.copy(
                folderPath = folder.absolutePath,
                treeUri = null,
                exeRelPath = rel,
                exeSha256 = sha256(exe),
                state = GameState.READY.name,
            )
            dao.upsert(updated)
            updated.toDomain()
        }

    override suspend fun relocateGame(gameId: String, newFolder: File): Game? =
        withContext(Dispatchers.IO) {
            val entity = dao.byId(gameId) ?: return@withContext null
            val exe = File(newFolder, entity.exeRelPath)
            if (!exe.isFile) return@withContext null
            if (entity.exeSha256.isNotEmpty() && sha256(exe) != entity.exeSha256) {
                return@withContext null
            }
            val updated = entity.copy(
                folderPath = newFolder.absolutePath,
                treeUri = null,
                state = GameState.READY.name,
            )
            dao.upsert(updated)
            updated.toDomain()
        }

    override suspend fun findByExeHash(sha256: String): Game? {
        if (sha256.isEmpty()) return null
        val id = dao.idByExeHash(sha256) ?: return null
        return dao.byId(id)?.toDomain()
    }

    override suspend fun profileFor(game: Game): GameProfile =
        withContext(Dispatchers.IO) {
            profileStore.read(File(game.folderPath), game.engineKind)
        }

    override suspend fun saveProfile(game: Game, profile: GameProfile) {
        withContext(Dispatchers.IO) {
            profileStore.write(File(game.folderPath), profile)
            // Keep the row's preset label in sync for library display.
            dao.byId(game.id)?.let { entity ->
                dao.upsert(entity.copy(presetName = profile.preset.label))
            }
        }
    }

    override suspend fun refreshStates() {
        withContext(Dispatchers.IO) {
            dao.observeAll().first().forEach { entity ->
                val folder = File(entity.folderPath)
                val newState = when {
                    !folder.isDirectory -> GameState.MISSING
                    entity.exeRelPath.isEmpty() ||
                        !File(folder, entity.exeRelPath).isFile -> GameState.BROKEN
                    else -> GameState.READY
                }
                if (newState.name != entity.state) {
                    dao.upsert(entity.copy(state = newState.name))
                }
            }
        }
    }

    /** Root-level `.exe`, helper/installer names ranked last (full
     *  ranking arrives with the M2 planner). */
    private fun pickExecutable(folder: File): File? {
        val exes = folder.listFiles()
            ?.filter { it.isFile && it.name.endsWith(".exe", ignoreCase = true) }
            ?: return null
        if (exes.isEmpty()) return null
        val helpers = setOf("unins", "setup", "install", "vcredist", "dxsetup")
        return exes.sortedWith(
            compareBy<File> { file ->
                val stem = file.nameWithoutExtension.lowercase()
                if (helpers.any { stem.startsWith(it) }) 1 else 0
            }.thenBy { it.name.lowercase() },
        ).first()
    }

    private fun sha256(file: File): String {
        val digest = MessageDigest.getInstance("SHA-256")
        file.inputStream().use { input ->
            val buffer = ByteArray(64 * 1024)
            while (true) {
                val read = input.read(buffer)
                if (read <= 0) break
                digest.update(buffer, 0, read)
            }
        }
        return digest.digest().joinToString("") { "%02x".format(it) }
    }

    private fun folderSize(folder: File): Long {
        var total = 0L
        var entries = 0
        folder.walkTopDown().forEach { file ->
            if (file.isFile) {
                total += file.length()
                if (++entries >= 50_000) return@forEach
            }
        }
        return total
    }

    private suspend fun writeSidecarProfile(
        folder: File,
        presetName: String = "Medium",
        engine: EngineKind = EngineKind.UNKNOWN,
    ) {
        runCatching {
            val globals = settingsRepo?.current() ?: Settings.DEFAULT
            val preset = ProfilePreset.entries.firstOrNull {
                it.label.equals(presetName, ignoreCase = true)
            } ?: globals.defaultPreset
            val profile = GameProfile.defaultsFor(engine).copy(
                preset = preset,
                stepBudget = preset.stepsPerFrame,
                resolutionScale = globals.resolutionScale,
                inputMode = globals.inputModeDefault,
                audioEnabled = globals.audioEnabled,
            )
            profileStore.write(folder, profile)
        }
    }
}
