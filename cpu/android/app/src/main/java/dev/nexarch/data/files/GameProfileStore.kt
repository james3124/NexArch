package dev.nexarch.data.files

import dev.nexarch.domain.model.EngineKind
import dev.nexarch.domain.session.GameProfile
import org.json.JSONObject
import java.io.File

/**
 * Sidecar access inside a residing game folder (plan §10.3):
 * `.nexarch/profile.json`. Reads degrade to engine-aware defaults
 * on any problem; writes are atomic (temp + rename) so a kill
 * mid-write keeps the last good profile.
 */
class GameProfileStore {

    fun sidecarDir(folder: File): File = File(folder, SIDECAR_DIR)

    fun profileFile(folder: File): File = File(sidecarDir(folder), PROFILE_FILE)

    fun read(folder: File, engine: EngineKind): GameProfile {
        val file = profileFile(folder)
        if (!file.isFile) return GameProfile.defaultsFor(engine)
        return runCatching {
            GameProfile.fromJson(JSONObject(file.readText()))
        }.getOrDefault(GameProfile.defaultsFor(engine))
    }

    fun write(folder: File, profile: GameProfile) {
        val dir = sidecarDir(folder)
        dir.mkdirs()
        val target = profileFile(folder)
        val tmp = File(dir, "$PROFILE_FILE.tmp")
        tmp.writeText(profile.sanitized().toJson().toString(2))
        tmp.renameTo(target)
    }

    companion object {
        const val SIDECAR_DIR = ".nexarch"
        const val PROFILE_FILE = "profile.json"
    }
}
