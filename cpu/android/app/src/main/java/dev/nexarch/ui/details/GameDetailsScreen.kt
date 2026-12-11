package dev.nexarch.ui.details

import dev.nexarch.ui.components.BackButton

import androidx.lifecycle.viewmodel.compose.viewModel
import dev.nexarch.ui.viewModelFactory

import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.navigation.NavController
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import androidx.core.content.FileProvider
import dev.nexarch.data.files.CoverStore
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.model.GameState
import dev.nexarch.ui.library.formatBytes
import dev.nexarch.ui.theme.Dimens
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.withContext
import java.io.File

/** Game details (plan §7.2): metadata, state banners, Play, remove.
 *  File deletion and re-link land with M2 (§8.9, §10.4). */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun GameDetailsScreen(
    navController: NavController,
    repository: LibraryRepository,
    coverStore: CoverStore,
    gameId: String,
) {
    val viewModel: GameDetailsViewModel = viewModel(
        factory = viewModelFactory { GameDetailsViewModel(repository) },
    )
    val context = LocalContext.current
    LaunchedEffect(gameId) { viewModel.load(gameId) }

    // Folder results from the browser (re-link / relocate targets).
    val detailsEntry = navController.currentBackStackEntry
    LaunchedEffect(detailsEntry, viewModel) {
        detailsEntry?.savedStateHandle
            ?.getStateFlow<String?>("relink_folder", null)
            ?.collectLatest { path ->
                if (path != null) {
                    detailsEntry.savedStateHandle["relink_folder"] = null
                    viewModel.relink(path)
                }
            }
    }
    LaunchedEffect(detailsEntry, viewModel) {
        detailsEntry?.savedStateHandle
            ?.getStateFlow<String?>("relocate_dest", null)
            ?.collectLatest { path ->
                if (path != null) {
                    detailsEntry.savedStateHandle["relocate_dest"] = null
                    viewModel.relocate(path)
                }
            }
    }

    val game by viewModel.game.collectAsState()
    var confirmRemove by remember { mutableStateOf(false) }
    var confirmDeleteFiles by remember { mutableStateOf(false) }

    val snackbarHostState = remember { SnackbarHostState() }
    Scaffold(
        snackbarHost = { SnackbarHost(snackbarHostState) },
        topBar = {
            TopAppBar(
                title = { Text(game?.title ?: "Game") },
                navigationIcon = {
                    BackButton(onClick = { navController.popBackStack() })
                },
            )
        },
    ) { padding ->
        val current = game
        if (current == null) {
            Text(
                text = "Loading…",
                modifier = Modifier
                    .padding(padding)
                    .padding(Dimens.screenPadding),
            )
            return@Scaffold
        }
        Box(
            modifier = Modifier.fillMaxSize().padding(padding),
            contentAlignment = Alignment.TopCenter,
        ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .widthIn(max = Dimens.maxContentWidth)
                .padding(Dimens.screenPadding),
            verticalArrangement = Arrangement.spacedBy(Dimens.spacingMd),
        ) {
            val cover by produceState<android.graphics.Bitmap?>(
                initialValue = null,
                current.id,
                current.folderPath,
            ) {
                value = withContext(Dispatchers.IO) {
                    coverStore.loadCover(File(current.folderPath))
                }
            }
            cover?.let { bitmap ->
                Image(
                    bitmap = bitmap.asImageBitmap(),
                    contentDescription = "${current.title} cover art",
                    modifier = Modifier
                        .fillMaxWidth()
                        .aspectRatio(16f / 9f),
                    contentScale = ContentScale.Crop,
                )
            }
            Text(current.title, style = MaterialTheme.typography.headlineMedium)
            if (current.state == GameState.MISSING) {
                Text(
                    text = "The game folder can't be found.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.error,
                )
                Button(
                    onClick = {
                        navController.navigate(
                            "browse?pick=true&action=relink&target=${current.id}",
                        )
                    },
                ) {
                    Text("Re-link folder")
                }
            } else if (current.state == GameState.BROKEN) {
                Text(
                    text = "Executable missing inside the game folder.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.error,
                )
                Button(onClick = { viewModel.chooseExecutable() }) {
                    Text("Choose executable…")
                }
            }
            MetadataRow("Folder", current.folderPath)
            MetadataRow("Executable", current.exeFileName)
            MetadataRow("Engine", current.engineKind.label)
            MetadataRow("Size", formatBytes(current.sizeBytes))
            MetadataRow("Profile", current.presetName)
            MetadataRow(
                "Last played",
                current.lastPlayedAt?.let { millis ->
                    java.text.SimpleDateFormat("MMM d, yyyy", java.util.Locale.US)
                        .format(java.util.Date(millis))
                } ?: "Never",
            )
            val sessionCount by viewModel.sessionCount.collectAsState()
            MetadataRow("Sessions", sessionCount.toString())
            MetadataRow("State", current.state.label)
            Row(horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm)) {
                Button(
                    onClick = { navController.navigate("play?gameId=${current.id}") },
                    enabled = current.state == GameState.READY ||
                        current.state == GameState.LINK_ONLY,
                ) {
                    Text("Play")
                }
                TextButton(onClick = { navController.navigate("profile/${current.id}") }) {
                    Text("Edit profile")
                }
                TextButton(onClick = { navController.navigate("diagnostics?gameId=${current.id}") }) {
                    Text("Diagnostics")
                }
                TextButton(
                    onClick = { openFolder(context, java.io.File(current.folderPath)) },
                ) { Text("Open folder") }
                TextButton(
                    onClick = {
                        navController.navigate(
                            "browse?pick=true&action=relocate&target=${current.id}",
                        )
                    },
                ) { Text("Move game…") }
                TextButton(onClick = { confirmRemove = true }) {
                    Text("Remove from library")
                }
            }
        }
        }
    }

    if (confirmRemove) {
        AlertDialog(
            onDismissRequest = { confirmRemove = false },
            title = { Text("Remove this game?") },
            text = {
                Text("Remove only the library entry (files stay on disk), or remove the entry and delete the game folder from this device?")
            },
            confirmButton = {
                Row {
                    TextButton(
                        onClick = {
                            confirmRemove = false
                            viewModel.remove(gameId) { navController.popBackStack() }
                        },
                    ) { Text("Remove entry only") }
                    TextButton(
                        onClick = {
                            confirmRemove = false
                            confirmDeleteFiles = true
                        },
                    ) { Text("Remove entry and delete files") }
                }
            },
            dismissButton = {
                TextButton(onClick = { confirmRemove = false }) { Text("Cancel") }
            },
        )
    }

    LaunchedEffect(viewModel.deleteBlocked) {
        viewModel.deleteBlocked.collect { message ->
            if (message != null) {
                snackbarHostState.showSnackbar(message)
                viewModel.clearDeleteBlocked()
            }
        }
    }

    if (confirmDeleteFiles) {
        AlertDialog(
            onDismissRequest = { confirmDeleteFiles = false },
            title = { Text("Delete game files permanently?") },
            text = {
                Text("This permanently deletes the game folder from this device. This cannot be undone.")
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmDeleteFiles = false
                        viewModel.deleteGameFiles { navController.popBackStack() }
                    },
                ) { Text("Delete permanently") }
            },
            dismissButton = {
                TextButton(onClick = { confirmDeleteFiles = false }) { Text("Cancel") }
            },
        )
    }

    val relocateState by viewModel.relocateState.collectAsState()
    when (val reloc = relocateState) {
        is RelocateUiState.Running -> AlertDialog(
            onDismissRequest = { viewModel.cancelRelocate() },
            title = { Text("Moving game…") },
            text = {
                Column {
                    androidx.compose.material3.LinearProgressIndicator(
                        progress = {
                            if (reloc.bytesTotal > 0) {
                                reloc.bytesDone.toFloat() / reloc.bytesTotal
                            } else {
                                0f
                            }
                        },
                        modifier = Modifier.fillMaxWidth(),
                    )
                    Text("${formatBytes(reloc.bytesDone)} / ${formatBytes(reloc.bytesTotal)}")
                }
            },
            confirmButton = {},
            dismissButton = {
                TextButton(onClick = { viewModel.cancelRelocate() }) { Text("Cancel") }
            },
        )
        is RelocateUiState.Failed -> AlertDialog(
            onDismissRequest = { viewModel.keepBothFolders() },
            title = { Text("Move failed") },
            text = { Text(reloc.message) },
            confirmButton = {
                TextButton(onClick = { viewModel.keepBothFolders() }) { Text("OK") }
            },
        )
        is RelocateUiState.AwaitingDeleteConfirm -> AlertDialog(
            onDismissRequest = { viewModel.keepBothFolders() },
            title = { Text("Move complete") },
            text = {
                Text("The game now lives in the new folder. Delete the original folder to free the space?")
            },
            confirmButton = {
                TextButton(onClick = { viewModel.deleteOriginalFolder() }) {
                    Text("Delete original")
                }
            },
            dismissButton = {
                TextButton(onClick = { viewModel.keepBothFolders() }) { Text("Keep both") }
            },
        )
        RelocateUiState.Idle -> Unit
    }

    // Re-link dialogs (§8.9): the picked folder is hash-checked in
    // the ViewModel before anything is committed.
    val relinkState by viewModel.relinkState.collectAsState()
    when (val relink = relinkState) {
        is RelinkUiState.AwaitingMatch -> AlertDialog(
            onDismissRequest = { viewModel.cancelRelink() },
            title = { Text("Found your game") },
            text = {
                Text("The executable in ${relink.folder.name} matches this library entry. Re-link it there?")
            },
            confirmButton = {
                TextButton(onClick = { viewModel.confirmRelink() }) { Text("Re-link") }
            },
            dismissButton = {
                TextButton(onClick = { viewModel.cancelRelink() }) { Text("Cancel") }
            },
        )
        is RelinkUiState.AwaitingMismatch -> AlertDialog(
            onDismissRequest = { viewModel.cancelRelink() },
            title = { Text("Different executable") },
            text = {
                Text(
                    "That folder's executable (${relink.exeRelPath}) is not the " +
                        "recorded game (${relink.storedExeRelPath}). Link it anyway? " +
                        "Your profile and cover carry over.",
                )
            },
            confirmButton = {
                TextButton(onClick = { viewModel.confirmRelink() }) { Text("Link anyway") }
            },
            dismissButton = {
                TextButton(onClick = { viewModel.cancelRelink() }) { Text("Cancel") }
            },
        )
        is RelinkUiState.NoExecutable -> AlertDialog(
            onDismissRequest = { viewModel.cancelRelink() },
            title = { Text("No executable found") },
            text = {
                Text("No Windows executable was found in ${relink.folder.path}. Pick the folder that contains the game's .exe.")
            },
            confirmButton = {
                TextButton(onClick = { viewModel.cancelRelink() }) { Text("OK") }
            },
        )
        is RelinkUiState.ChooseExe -> AlertDialog(
            onDismissRequest = { viewModel.cancelRelink() },
            title = { Text("Choose executable") },
            text = {
                if (relink.candidates.isEmpty()) {
                    Text("No executables found in this folder.")
                } else {
                    Column {
                        relink.candidates.forEach { candidate ->
                            TextButton(
                                onClick = {
                                    viewModel.relinkToExe(relink.folder, candidate.relPath)
                                },
                            ) {
                                Text(
                                    candidate.relPath +
                                        (candidate.pe?.productName?.let { " — $it" } ?: ""),
                                )
                            }
                        }
                    }
                }
            },
            confirmButton = {},
            dismissButton = {
                TextButton(onClick = { viewModel.cancelRelink() }) { Text("Cancel") }
            },
        )
        RelinkUiState.Idle -> Unit
    }
}

@Composable
private fun MetadataRow(label: String, value: String) {
    Row(modifier = Modifier.fillMaxWidth()) {
        Text(
            text = label,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.weight(0.35f),
        )
        Text(
            text = value,
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.weight(0.65f),
        )
    }
}

private fun openFolder(context: Context, folder: java.io.File) {
    val intent = Intent(Intent.ACTION_VIEW).apply {
        val uri = runCatching {
            FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", folder)
        }.getOrNull()
        if (uri != null) {
            setDataAndType(uri, DocumentsContract.Document.MIME_TYPE_DIR)
        } else {
            setData(Uri.fromFile(folder))
        }
        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    }
    runCatching { context.startActivity(intent) }
}
