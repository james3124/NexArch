package dev.nexarch.domain.import

import dev.nexarch.domain.model.EngineKind
import java.io.File

/** Engine classification result (plan §8.3). */
data class Detection(val kind: EngineKind, val confidence: Float)

/**
 * Heuristic engine classifier over a folder scan. Signals are
 * filename/dirname based and bounded-depth, so detection is fast
 * and never blocks registration — worst case is GENERIC_WIN32.
 */
object EngineDetector {

    fun detect(root: File): Detection {
        val names = mutableSetOf<String>()
        var rpycCount = 0
        root.walkTopDown().maxDepth(MAX_DEPTH).forEach { file ->
            val name = file.name.lowercase()
            names += name
            if (name.endsWith(".rpyc")) rpycCount++
        }

        val renPyDll = names.any { it.startsWith("librenpython") }
        val hasGameDir = "game" in names
        if (renPyDll || (hasGameDir && rpycCount >= 3)) {
            return Detection(EngineKind.RENPY, if (renPyDll) 0.95f else 0.7f)
        }
        if ("libcocos2d.dll" in names) {
            return Detection(EngineKind.COCOS, 0.95f)
        }
        val hasUnityPlayer = "unityplayer.dll" in names
        val hasDataDir = names.any { it.endsWith("_data") }
        if (hasUnityPlayer && hasDataDir) {
            return Detection(EngineKind.UNITY, 0.95f)
        }
        if (names.any { it.startsWith("python") && it.endsWith(".dll") } &&
            names.any { it.endsWith(".py") }
        ) {
            return Detection(EngineKind.RENPY, 0.6f)
        }
        return Detection(EngineKind.GENERIC_WIN32, 0.3f)
    }

    private const val MAX_DEPTH = 4
}
