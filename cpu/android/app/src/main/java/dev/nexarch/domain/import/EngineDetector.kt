package dev.nexarch.domain.import

import dev.nexarch.domain.model.EngineKind
import java.io.File

/** Engine classification result (plan §8.3). */
data class Detection(val kind: EngineKind, val confidence: Float)

/**
 * Heuristic engine classifier over a folder scan (plan §8.3).
 * Signals are matched at the locations the table specifies
 * (Ren'Py's `lib/<platform>/librenpython*`, Cocos at root or
 * `lib/`, Unity's `<name>_Data/` + `UnityPlayer.dll`); detection
 * never blocks registration — worst case is GENERIC_WIN32.
 */
object EngineDetector {

    fun detect(root: File): Detection {
        // Relative '/'-separated paths, bounded so huge trees stay fast.
        val relPaths = mutableSetOf<String>()
        val stack = ArrayDeque<Pair<File, Int>>()
        stack.addLast(root to 0)
        var visited = 0
        while (stack.isNotEmpty() && visited < MAX_VISITED) {
            val (dir, depth) = stack.removeFirst()
            val children = runCatching { dir.listFiles() }.getOrNull() ?: continue
            for (child in children) {
                // Cap enforced INSIDE the loop (guard-audit domain #6):
                // one huge directory must not materialize unbounded.
                if (visited >= MAX_VISITED) break
                visited++
                val rel = runCatching {
                    child.relativeTo(root).path.replace(File.separatorChar, '/')
                }.getOrNull() ?: continue
                relPaths += rel
                if (child.isDirectory && depth < MAX_DEPTH) {
                    stack.addLast(child to depth + 1)
                }
            }
        }

        fun nameOf(rel: String) = rel.substringAfterLast('/').lowercase()
        fun isAtRoot(rel: String) = '/' !in rel
        // Windows media is case-insensitive: Lib/, GAME/ must match too.
        fun isUnderLib(rel: String) = rel.lowercase().startsWith("lib/")

        // Ren'Py (high): librenpython DLL under lib/<platform>/,
        // or a root game/ folder with compiled scripts.
        val renPyDll = relPaths.any {
            isUnderLib(it) && nameOf(it).startsWith("librenpython")
        }
        val hasGameDir = relPaths.any { it.equals("game", ignoreCase = true) }
        val hasRpyc = relPaths.any { nameOf(it).endsWith(".rpyc") }
        if (renPyDll || (hasGameDir && hasRpyc)) {
            return Detection(EngineKind.RENPY, 0.95f)
        }

        // Cocos2d-x (high): libcocos2d.dll at root or under lib/.
        val cocos = relPaths.any {
            nameOf(it) == "libcocos2d.dll" && (isAtRoot(it) || isUnderLib(it))
        }
        if (cocos) {
            return Detection(EngineKind.COCOS, 0.95f)
        }

        // Unity (high): <name>_Data/ next to UnityPlayer.dll.
        val hasUnityPlayer = relPaths.any { nameOf(it) == "unityplayer.dll" }
        val hasDataDir = relPaths.any {
            nameOf(it).endsWith("_data")
        }
        if (hasUnityPlayer && hasDataDir) {
            return Detection(EngineKind.UNITY, 0.95f)
        }

        // Ren'Py from source (medium): python*.dll + .py at root.
        val rootPythonDll = relPaths.any {
            isAtRoot(it) && nameOf(it).startsWith("python") && nameOf(it).endsWith(".dll")
        }
        val rootPySources = relPaths.any { isAtRoot(it) && nameOf(it).endsWith(".py") }
        if (rootPythonDll && rootPySources) {
            return Detection(EngineKind.RENPY, 0.6f)
        }

        return Detection(EngineKind.GENERIC_WIN32, 0.3f)
    }

    private const val MAX_DEPTH = 4
    private const val MAX_VISITED = 20_000
}
