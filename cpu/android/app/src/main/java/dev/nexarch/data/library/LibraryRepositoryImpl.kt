package dev.nexarch.data.library

import dev.nexarch.data.db.GameDao
import dev.nexarch.data.db.toDomain
import dev.nexarch.data.db.toEntity
import dev.nexarch.domain.library.GameSort
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.GameState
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
            game
        }

    override suspend fun remove(gameId: String) = dao.delete(gameId)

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

    private fun writeSidecarProfile(folder: File) {
        runCatching {
            val sidecar = File(folder, ".nexarch")
            sidecar.mkdirs()
            val profile = File(sidecar, "profile.json")
            if (!profile.exists()) {
                val json = JSONObject()
                    .put("schema", 1)
                    .put("preset", "Medium")
                    .put("step_budget", 60_000)
                    .put("resolution_scale", 1.0)
                    .put("input_mode", "Direct")
                    .put("audio_enabled", true)
                val tmp = File(sidecar, "profile.json.tmp")
                tmp.writeText(json.toString(2))
                tmp.renameTo(profile)
            }
        }
    }
}
