package dev.nexarch.data.db

import androidx.room.Dao
import androidx.room.Query
import androidx.room.Upsert
import kotlinx.coroutines.flow.Flow

@Dao
interface GameDao {
    @Query("SELECT * FROM games ORDER BY lastPlayedAt DESC, createdAt DESC")
    fun observeAll(): Flow<List<GameEntity>>

    @Query("SELECT * FROM games WHERE id = :id")
    suspend fun byId(id: String): GameEntity?

    // @Upsert (INSERT … ON CONFLICT DO UPDATE), NOT REPLACE: REPLACE
    // deletes the parent row first, firing play_sessions'
    // ON DELETE SET NULL FK action and severing every session row's
    // gameId on the first post-session update (data-review #1,
    // SQLite-verified).
    @Upsert
    suspend fun upsert(entity: GameEntity)

    @Query("DELETE FROM games WHERE id = :id")
    suspend fun delete(id: String)

    @Query("SELECT id FROM games WHERE exeSha256 = :hash LIMIT 1")
    suspend fun idByExeHash(hash: String): String?

    /** Secondary dedupe key (plan §8.4): games residing in one folder. */
    @Query("SELECT * FROM games WHERE folderPath = :folderPath")
    suspend fun byFolderPath(folderPath: String): List<GameEntity>

    /** Title search (§2.2.1); [pattern] is a `%term%` LIKE pattern. */
    @Query("SELECT * FROM games WHERE title LIKE :pattern ORDER BY lastPlayedAt DESC, createdAt DESC")
    fun searchByTitle(pattern: String): Flow<List<GameEntity>>
}
