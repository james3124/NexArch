package dev.nexarch.ui.details

import dev.nexarch.R
import androidx.compose.ui.res.stringResource

import dev.nexarch.ui.components.BackButton

import androidx.lifecycle.viewmodel.compose.viewModel
import dev.nexarch.ui.viewModelFactory

import androidx.compose.foundation.Image
import androidx.compose.foundation.verticalScroll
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
import kotlinx.coroutines.launch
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
    val scope = androidx.compose.runtime.rememberCoroutineScope()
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
            val loadFailed by viewModel.loadFailed.collectAsState()
            Column(
                modifier = Modifier
                    .padding(padding)
                    .padding(Dimens.screenPadding),
            ) {
                if (loadFailed) {
                    Text(
                        stringResource(R.string.profile_game_not_found),
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.error,
                    )
                    TextButton(onClick = { navController.popBackStack() }) {
                        Text(stringResource(R.string.common_back))
                    }
                } else {
                    Text(stringResource(R.string.details_loading),
                        style = MaterialTheme.typography.bodyMedium,
                    )
                }
            }
            return@Scaffold
        }
        Box(
            modifier = Modifier.fillMaxSize().padding(padding),
            contentAlignment = Alignment.TopCenter,
        ) {
        Column(
            modifier = Modifier
                .widthIn(max = Dimens.maxContentWidth)
                .fillMaxWidth()
                .verticalScroll(androidx.compose.foundation.rememberScrollState())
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
                Text(stringResource(R.string.details_the_game_folder_can_t_be_found),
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
                    Text(stringResource(R.string.details_re_link_folder))
                }
            } else if (current.state == GameState.BROKEN) {
                Text(stringResource(R.string.details_executable_missing_inside_the_game_folder),
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.error,
                )
                Button(onClick = { viewModel.chooseExecutable() }) {
                    Text(stringResource(R.string.details_choose_executable))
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
                    Text(stringResource(R.string.play_title))
                }
                TextButton(onClick = { navController.navigate("profile/${current.id}") }) {
                    Text(stringResource(R.string.details_edit_profile))
                }
                TextButton(onClick = { navController.navigate("diagnostics?gameId=${current.id}") }) {
                    Text(stringResource(R.string.details_diagnostics))
                }
                TextButton(
                    onClick = {
                        if (!openFolder(context, java.io.File(current.folderPath))) {
                            scope.launch {
                                snackbarHostState.showSnackbar(
                                    "No file manager could open this folder.",
                                )
                            }
                        }
                    },
                ) { Text(stringResource(R.string.details_open_folder)) }
                TextButton(
                    onClick = {
                        navController.navigate(
                            "browse?pick=true&action=relocate&target=${current.id}",
                        )
                    },
                ) { Text(stringResource(R.string.details_move_game)) }
                TextButton(onClick = { confirmRemove = true }) {
                    Text(stringResource(R.string.details_remove_from_library))
                }
            }
        }
        }
    }

    if (confirmRemove) {
        AlertDialog(
            onDismissRequest = { confirmRemove = false },
            title = { Text(stringResource(R.string.details_remove_this_game)) },
            text = {
                Text(stringResource(R.string.details_remove_only_the_library_entry_files_stay_on_disk_or_remo))
            },
            confirmButton = {
                Row {
                    TextButton(
                        onClick = {
                            confirmRemove = false
                            viewModel.remove(gameId) { navController.popBackStack() }
                        },
                    ) { Text(stringResource(R.string.details_remove_entry_only)) }
                    TextButton(
                        onClick = {
                            confirmRemove = false
                            confirmDeleteFiles = true
                        },
                    ) { Text(stringResource(R.string.details_remove_entry_and_delete_files)) }
                }
            },
            dismissButton = {
                TextButton(onClick = { confirmRemove = false }) { Text(stringResource(R.string.browse_cancel)) }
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
            title = { Text(stringResource(R.string.details_delete_game_files_permanently)) },
            text = {
                Text(stringResource(R.string.details_this_permanently_deletes_the_game_folder_from_this_devic))
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmDeleteFiles = false
                        viewModel.deleteGameFiles { navController.popBackStack() }
                    },
                ) { Text(stringResource(R.string.details_delete_permanently)) }
            },
            dismissButton = {
                TextButton(onClick = { confirmDeleteFiles = false }) { Text(stringResource(R.string.browse_cancel)) }
            },
        )
    }

    val relocateState by viewModel.relocateState.collectAsState()
    when (val reloc = relocateState) {
        is RelocateUiState.Running -> AlertDialog(
            onDismissRequest = { viewModel.cancelRelocate() },
            title = { Text(stringResource(R.string.details_moving_game)) },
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
                    Text(stringResource(R.string.details_relink_progress, formatBytes(reloc.bytesDone), formatBytes(reloc.bytesTotal)))
                }
            },
            confirmButton = {},
            dismissButton = {
                TextButton(onClick = { viewModel.cancelRelocate() }) { Text(stringResource(R.string.browse_cancel)) }
            },
        )
        is RelocateUiState.Failed -> AlertDialog(
            onDismissRequest = { viewModel.keepBothFolders() },
            title = { Text(stringResource(R.string.details_move_failed)) },
            text = { Text(reloc.message) },
            confirmButton = {
                TextButton(onClick = { viewModel.keepBothFolders() }) { Text(stringResource(R.string.details_ok)) }
            },
        )
        is RelocateUiState.AwaitingDeleteConfirm -> AlertDialog(
            onDismissRequest = { viewModel.keepBothFolders() },
            title = { Text(stringResource(R.string.details_move_complete)) },
            text = {
                Text(stringResource(R.string.details_the_game_now_lives_in_the_new_folder_delete_the_original))
            },
            confirmButton = {
                TextButton(onClick = { viewModel.deleteOriginalFolder() }) {
                    Text(stringResource(R.string.details_delete_original))
                }
            },
            dismissButton = {
                TextButton(onClick = { viewModel.keepBothFolders() }) { Text(stringResource(R.string.details_keep_both)) }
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
            title = { Text(stringResource(R.string.details_found_your_game)) },
            text = {
                Text(stringResource(R.string.details_relink_match_body, relink.folder.name))
            },
            confirmButton = {
                TextButton(onClick = { viewModel.confirmRelink() }) { Text(stringResource(R.string.details_re_link)) }
            },
            dismissButton = {
                TextButton(onClick = { viewModel.cancelRelink() }) { Text(stringResource(R.string.browse_cancel)) }
            },
        )
        is RelinkUiState.AwaitingMismatch -> AlertDialog(
            onDismissRequest = { viewModel.cancelRelink() },
            title = { Text(stringResource(R.string.details_different_executable)) },
            text = {
                Text(
                    stringResource(
                        R.string.details_relink_mismatch_body,
                        relink.exeRelPath,
                        relink.storedExeRelPath,
                    ),
                )
            },
            confirmButton = {
                TextButton(onClick = { viewModel.confirmRelink() }) { Text(stringResource(R.string.details_link_anyway)) }
            },
            dismissButton = {
                TextButton(onClick = { viewModel.cancelRelink() }) { Text(stringResource(R.string.browse_cancel)) }
            },
        )
        is RelinkUiState.NoExecutable -> AlertDialog(
            onDismissRequest = { viewModel.cancelRelink() },
            title = { Text(stringResource(R.string.details_no_executable_found)) },
            text = {
                Text(stringResource(R.string.details_no_executable_body, relink.folder.path))
            },
            confirmButton = {
                TextButton(onClick = { viewModel.cancelRelink() }) { Text(stringResource(R.string.details_ok)) }
            },
        )
        is RelinkUiState.ChooseExe -> AlertDialog(
            onDismissRequest = { viewModel.cancelRelink() },
            title = { Text(stringResource(R.string.details_choose_executable_2)) },
            text = {
                if (relink.candidates.isEmpty()) {
                    Text(stringResource(R.string.details_no_executables_found_in_this_folder))
                } else {
                    Column(
                        modifier = Modifier.verticalScroll(
                            androidx.compose.foundation.rememberScrollState(),
                        ),
                    ) {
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
                TextButton(onClick = { viewModel.cancelRelink() }) { Text(stringResource(R.string.browse_cancel)) }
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

private fun openFolder(context: Context, folder: java.io.File): Boolean {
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
    return runCatching { context.startActivity(intent) }.isSuccess
}
