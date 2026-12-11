package dev.nexarch.data.db

import androidx.room.Dao
import androidx.room.Insert
import androidx.room.OnConflictStrategy
import androidx.room.Query
import kotlinx.coroutines.flow.Flow

@Dao
interface GameDao {
    @Query("SELECT * FROM games ORDER BY lastPlayedAt DESC, createdAt DESC")
    fun observeAll(): Flow<List<GameEntity>>

    @Query("SELECT * FROM games WHERE id = :id")
    suspend fun byId(id: String): GameEntity?

    @Insert(onConflict = OnConflictStrategy.REPLACE)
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
