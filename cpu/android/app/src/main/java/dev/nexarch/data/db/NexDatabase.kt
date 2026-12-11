package dev.nexarch.data.db

import android.content.Context
import androidx.room.Database
import androidx.room.Room
import androidx.room.RoomDatabase

@Database(
    entities = [GameEntity::class],
    version = 1,
    exportSchema = true,
)
abstract class NexDatabase : RoomDatabase() {
    abstract fun gameDao(): GameDao

    companion object {
        @Volatile
        private var instance: NexDatabase? = null

        fun get(context: Context): NexDatabase =
            instance ?: synchronized(this) {
                instance ?: Room.databaseBuilder(
                    context.applicationContext,
                    NexDatabase::class.java,
                    "nexarch.db",
                ).build().also { instance = it }
            }
    }
}
