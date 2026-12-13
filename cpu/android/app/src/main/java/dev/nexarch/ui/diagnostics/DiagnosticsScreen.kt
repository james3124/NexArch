package dev.nexarch.ui.diagnostics

import dev.nexarch.R
import androidx.compose.ui.res.stringResource

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts

import dev.nexarch.ui.components.BackButton

import android.content.Intent
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.core.content.FileProvider
import dev.nexarch.AppContainer
import dev.nexarch.bridge.SessionHandle
import dev.nexarch.domain.library.GameSort
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.PlaySession
import dev.nexarch.domain.model.FAILURE_PROCESS_DIED
import dev.nexarch.ui.theme.Dimens
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import java.io.RandomAccessFile
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/** Diagnostics (plan §7.8, §16): session history with presented
 *  verdicts, per-session log tails, one-tap export bundles. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun DiagnosticsScreen(container: AppContainer, gameId: String?, onBack: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var selectedGameId by remember(gameId) { mutableStateOf(gameId) }
    var userPicked by remember { mutableStateOf(false) }
    var selectedSession by remember { mutableStateOf<PlaySession?>(null) }
    var reloadTick by remember { mutableIntStateOf(0) }
    var confirmClear by remember { mutableStateOf(false) }

    val games by produceState(initialValue = emptyList<Game>()) {
        withContext(Dispatchers.IO) {
            container.libraryRepository.observeGames(GameSort.TITLE).collect { value = it }
        }
    }
    val sessions by produceState(initialValue = emptyList<PlaySession>(), selectedGameId, reloadTick) {
        value = withContext(Dispatchers.IO) {
            val repo = container.libraryRepository
            val id = selectedGameId
            if (id != null) repo.sessionsForGame(id) else repo.recentSessions(50)
        }
    }
    val selectedGame = games.firstOrNull { it.id == selectedGameId }

    // Default the selector to the last-played game (§7.8) once the
    // library loads, unless the caller passed a game or the user picked.
    LaunchedEffect(games) {
        if (gameId == null && !userPicked && selectedGameId == null && games.isNotEmpty()) {
            selectedGameId = games.maxByOrNull { it.lastPlayedAt ?: 0L }?.id
        }
    }

    val snackbarHostState = remember { androidx.compose.material3.SnackbarHostState() }
    // Export snapshot captured at click time (guard-audit): mixing
    // one game's sessions with another's profile/logs is impossible.
    var pendingExportGame by remember { mutableStateOf<Game?>(null) }
    var pendingExportSessions by remember { mutableStateOf(emptyList<PlaySession>()) }

    fun reportExportFailure(error: Throwable) {
        scope.launch {
            snackbarHostState.showSnackbar(
                "Export failed: ${error.message ?: error.javaClass.simpleName}",
            )
        }
    }

    val saveDocLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.CreateDocument("application/zip"),
    ) { uri ->
        if (uri != null) {
            val exportGame = pendingExportGame
            val exportSessions = pendingExportSessions
            scope.launch(Dispatchers.IO) {
                val result = runCatching {
                    val outDir = File(context.cacheDir, "diagnostics").apply { mkdirs() }
                    // Cache hygiene: drop previous bundles first.
                    outDir.listFiles()?.forEach { it.delete() }
                    val stamp = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.US).format(Date())
                    val name = (exportGame?.title ?: "all-games")
                        .replace(Regex("[^A-Za-z0-9_-]"), "_")
                    val bundle = File(outDir, "$name-diagnostics-$stamp.zip")
                    container.diagnosticsStore.exportBundle(exportGame, exportSessions, bundle)
                    val out =
                        context.contentResolver.openOutputStream(uri)
                            ?: throw IllegalStateException("destination stream unavailable")
                    out.use { stream -> bundle.inputStream().copyTo(stream) }
                }
                result.exceptionOrNull()?.let { reportExportFailure(it) }
            }
        }
    }

    fun exportBundle() {
        val exportGame = selectedGame
        val exportSessions = sessions
        scope.launch(Dispatchers.IO) {
            val result = runCatching {
                val outDir = File(context.cacheDir, "diagnostics").apply { mkdirs() }
                outDir.listFiles()?.forEach { it.delete() }
                val stamp = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.US).format(Date())
                val name = (exportGame?.title ?: "all-games").replace(Regex("[^A-Za-z0-9_-]"), "_")
                val out = File(outDir, "$name-diagnostics-$stamp.zip")
                container.diagnosticsStore.exportBundle(exportGame, exportSessions, out)
                val uri = FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", out)
                val intent = Intent(Intent.ACTION_SEND).apply {
                    type = "application/zip"
                    putExtra(Intent.EXTRA_STREAM, uri)
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                }
                context.startActivity(Intent.createChooser(intent, "Share diagnostics"))
            }
            result.exceptionOrNull()?.let { reportExportFailure(it) }
        }
    }

    Scaffold(
        snackbarHost = {
            androidx.compose.material3.SnackbarHost(snackbarHostState)
        },
        topBar = {
            TopAppBar(
                title = { Text(stringResource(R.string.details_diagnostics)) },
                navigationIcon = {
                    BackButton(onClick = onBack)
                },
                actions = {
                    TextButton(
                        onClick = {
                            pendingExportGame = selectedGame
                            pendingExportSessions = sessions
                            val stamp = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.US)
                                .format(Date())
                            val base = (selectedGame?.title ?: "all-games")
                                .replace(Regex("[^A-Za-z0-9_-]"), "_")
                            saveDocLauncher.launch("$base-diagnostics-$stamp.zip")
                        },
                    ) { Text(stringResource(R.string.diagnostics_save)) }
                    TextButton(onClick = { exportBundle() }) { Text(stringResource(R.string.diagnostics_export)) }
                    TextButton(onClick = { confirmClear = true }) { Text(stringResource(R.string.diagnostics_clear_logs)) }
                },
            )
        },
    ) { padding ->
        Box(
            modifier = Modifier.fillMaxSize().padding(padding),
            contentAlignment = Alignment.TopCenter,
        ) {
        Column(
            modifier = Modifier
                .widthIn(max = Dimens.maxContentWidth)
                .fillMaxWidth()
                .padding(horizontal = Dimens.screenPadding),
        ) {
            if (games.isNotEmpty()) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .horizontalScroll(rememberScrollState())
                        .padding(vertical = Dimens.spacingSm),
                    horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm),
                ) {
                    Button(
                        onClick = { userPicked = true; selectedGameId = null },
                        enabled = selectedGameId != null,
                    ) { Text(stringResource(R.string.diagnostics_all_games)) }
                    games.forEach { game ->
                        Button(
                            onClick = { userPicked = true; selectedGameId = game.id },
                            enabled = selectedGameId != game.id,
                        ) { Text(game.title) }
                    }
                }
            }
            if (sessions.isEmpty()) {
                Text(stringResource(R.string.diagnostics_no_sessions_yet_launch_a_game_and_its_history_will_appea),
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(top = Dimens.spacingLg),
                )
            } else {
                LazyColumn(modifier = Modifier.fillMaxSize()) {
                    items(sessions, key = { it.id }) { session ->
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clickable { selectedSession = session }
                                .padding(vertical = Dimens.spacingSm),
                        ) {
                            Text(
                                formatDate(session.startedAt),
                                style = MaterialTheme.typography.titleMedium,
                            )
                            Text(
                                sessionSummary(session),
                                style = MaterialTheme.typography.bodySmall,
                                color = if (session.presented) {
                                    MaterialTheme.colorScheme.onSurfaceVariant
                                } else {
                                    MaterialTheme.colorScheme.error
                                },
                            )
                        }
                    }
                }
            }
        }
        }
    }

    selectedSession?.let { session ->
        SessionDetailDialog(
            container = container,
            session = session,
            folder = games.firstOrNull { it.id == session.gameId }?.folderPath,
            onDismiss = { selectedSession = null },
        )
    }

    if (confirmClear) {
        // Scope follows user INTENT (guard-audit): "all" only when the
        // user actually picked All Games; a stale/deleted gameId is a
        // no-op, never an all-games wipe.
        val staleSelection = selectedGameId != null && selectedGame == null && games.isNotEmpty()
        val clearAll = selectedGameId == null && userPicked
        AlertDialog(
            onDismissRequest = { confirmClear = false },
            title = {
                Text(
                    stringResource(
                        if (staleSelection) {
                            R.string.diagnostics_game_not_found
                        } else if (clearAll) {
                            R.string.diagnostics_clear_all_title
                        } else {
                            R.string.diagnostics_clear_game_title
                        },
                    ),
                )
            },
            text = {
                Text(
                    stringResource(
                        if (staleSelection) {
                            R.string.diagnostics_game_not_found
                        } else if (clearAll) {
                            R.string.diagnostics_clear_all_body
                        } else {
                            R.string.diagnostics_clear_game_body
                        },
                    ),
                )
            },
            confirmButton = {
                TextButton(
                    enabled = !staleSelection,
                    onClick = {
                        confirmClear = false
                        val folders = if (clearAll) {
                            games.map { it.folderPath }
                        } else {
                            listOfNotNull(selectedGame?.folderPath)
                        }
                        scope.launch(Dispatchers.IO) {
                            folders.forEach { folder ->
                                File(File(folder, ".nexarch"), "logs")
                                    .listFiles()?.forEach { it.delete() }
                            }
                            reloadTick++
                        }
                    },
                ) { Text(stringResource(R.string.diagnostics_clear_logs)) }
            },
            dismissButton = {
                TextButton(onClick = { confirmClear = false }) { Text(stringResource(R.string.browse_cancel)) }
            },
        )
    }
}

@Composable
private fun SessionDetailDialog(
    container: AppContainer,
    session: PlaySession,
    folder: String?,
    onDismiss: () -> Unit,
) {
    val logFile = container.diagnosticsStore.sessionLogFile(
        folder?.let(::File),
        session.startedAt,
    )
    var logText by remember(session.id) { mutableStateOf("") }
    var nextChunkStart by remember(session.id) { mutableStateOf<Long?>(null) }
    var hasEarlier by remember(session.id) { mutableStateOf(false) }
    var loadingMore by remember(session.id) { mutableStateOf(false) }
    val dialogScope = androidx.compose.runtime.rememberCoroutineScope()
    LaunchedEffect(session.id, folder) {
        val loaded = withContext(Dispatchers.IO) { readChunkEndingAt(logFile, null) }
        logText = loaded.first
        nextChunkStart = loaded.second
        hasEarlier = loaded.second > 0
    }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(formatDate(session.startedAt)) },
        text = {
            Column(modifier = Modifier.verticalScroll(rememberScrollState())) {
                Text(sessionSummary(session), style = MaterialTheme.typography.bodyMedium)
                Text(stringResource(R.string.diagnostics_frames_line, session.framesPresented, session.stepsExecuted, session.apiCalls))
                Text(stringResource(R.string.diagnostics_exit_code, session.exitCode?.toString() ?: "—"))
                Text(stringResource(R.string.diagnostics_profile_line, session.profileSnapshot))
                session.failureCode?.let { code ->
                    Text(
                        stringResource(R.string.diagnostics_failure_line, failureText(code)),
                        color = MaterialTheme.colorScheme.error,
                    )
                }
                Text(stringResource(R.string.diagnostics_log_latest),
                    style = MaterialTheme.typography.titleMedium,
                    modifier = Modifier.padding(top = Dimens.spacingMd),
                )
                if (hasEarlier) {
                    TextButton(
                        enabled = !loadingMore,
                        onClick = {
                            if (loadingMore) return@TextButton
                            loadingMore = true
                            val end = nextChunkStart
                            dialogScope.launch(Dispatchers.IO) {
                                val (older, start) = readChunkEndingAt(logFile, end)
                                // Cap accumulated text so paging a huge
                                // log never holds the whole file (§16.2).
                                logText = (older + logText).takeLast(512 * 1024)
                                nextChunkStart = start
                                hasEarlier = start > 0
                                loadingMore = false
                            }
                        },
                    ) { Text(stringResource(R.string.diagnostics_load_earlier_log)) }
                }
                Text(
                    logText.ifEmpty { "(no log captured for this session)" },
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        },
        confirmButton = {
            TextButton(onClick = onDismiss) { Text(stringResource(R.string.diagnostics_close)) }
        },
    )
}

private fun readChunkEndingAt(
    file: File,
    endOffset: Long?,
    chunk: Long = 64 * 1024,
): Pair<String, Long> {
    if (!file.isFile) return "" to 0L
    return RandomAccessFile(file, "r").use { random ->
        val end = (endOffset ?: random.length()).coerceIn(0, random.length())
        val start = (end - chunk).coerceAtLeast(0L)
        random.seek(start)
        val bytes = ByteArray((end - start).toInt())
        random.readFully(bytes)
        bytes.toString(Charsets.UTF_8) to start
    }
}

private fun failureText(code: Int): String = when (code) {
    FAILURE_PROCESS_DIED -> "App closed unexpectedly during this session"
    -3 -> "Storage went away mid-game"
    else -> SessionHandle.errorMessage(code)
}

private fun sessionSummary(session: PlaySession): String {
    val duration = session.durationMs?.let { ms ->
        val seconds = (ms / 1000).toInt()
        if (seconds < 60) "${seconds}s" else "${seconds / 60}m ${seconds % 60}s"
    } ?: "?"
    val verdict = if (session.presented) "Presented" else "Did not display"
    val exit = session.exitCode?.let { " · exit $it" } ?: ""
    val preset = session.profileSnapshot.substringAfter("preset=", "")
        .substringBefore(' ').takeIf { it.isNotBlank() }
    val profileText = preset?.let { " · $it" } ?: ""
    return "$verdict · $duration$exit · ${session.stepsExecuted} steps$profileText"
}

private fun formatDate(epochMs: Long): String =
    SimpleDateFormat("MMM d, yyyy HH:mm", Locale.US).format(Date(epochMs))
