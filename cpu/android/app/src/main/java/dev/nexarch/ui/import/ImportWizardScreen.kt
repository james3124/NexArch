package dev.nexarch.ui.import

import dev.nexarch.ui.components.BackButton

import androidx.lifecycle.viewmodel.compose.viewModel
import dev.nexarch.ui.viewModelFactory

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.core.content.ContextCompat
import androidx.navigation.NavController
import dev.nexarch.AppContainer
import dev.nexarch.domain.import.ImportProblem
import dev.nexarch.domain.import.ImportState
import dev.nexarch.domain.session.ProfilePreset
import dev.nexarch.ui.library.formatBytes
import dev.nexarch.ui.theme.Dimens
import kotlinx.coroutines.flow.collectLatest

/**
 * Import wizard (plan §7.3): choose source → scan/confirm →
 * work → done. Folder sources register in place; archives extract
 * in place through the foreground service.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ImportWizardScreen(navController: NavController, container: AppContainer) {
    val context = LocalContext.current
    val viewModel: ImportViewModel = viewModel(
        factory = viewModelFactory {
            ImportViewModel(context.applicationContext, container.libraryRepository)
        },
    )

    // Folder picked in the browser (pick mode) returns here.
    val wizardEntry = navController.currentBackStackEntry
    LaunchedEffect(wizardEntry, viewModel) {
        wizardEntry?.savedStateHandle
            ?.getStateFlow<String?>("picked_folder", null)
            ?.collectLatest { path ->
                if (path != null) {
                    wizardEntry.savedStateHandle["picked_folder"] = null
                    viewModel.onFolderPicked(path)
                }
            }
    }

    LaunchedEffect(wizardEntry, viewModel) {
        wizardEntry?.savedStateHandle
            ?.getStateFlow<String?>("dest_folder", null)
            ?.collectLatest { path ->
                if (path != null) {
                    wizardEntry.savedStateHandle["dest_folder"] = null
                    viewModel.setDestParent(path)
                }
            }
    }

    LaunchedEffect(container.pendingImportFolder, viewModel) {
        container.pendingImportFolder.collect { path ->
            if (path != null) {
                container.pendingImportFolder.value = null
                viewModel.onFolderPicked(path)
            }
        }
    }

    LaunchedEffect(container.pendingImportUri, viewModel) {
        container.pendingImportUri.collect { uri ->
            if (uri != null) {
                container.pendingImportUri.value = null
                val name = uri.lastPathSegment?.lowercase().orEmpty()
                if (name.endsWith(".zip")) {
                    viewModel.onZipPicked(uri)
                } else {
                    viewModel.onExePicked(uri)
                }
            }
        }
    }

    val treeLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenDocumentTree(),
    ) { uri ->
        if (uri != null) {
            dev.nexarch.util.Paths.persistTreeUri(context, uri)
            val folder = dev.nexarch.util.Paths.resolveTreeUri(uri)
            if (folder != null) {
                viewModel.onFolderPicked(folder.absolutePath)
            } else {
                viewModel.failSourceUnreachable()
            }
        }
    }
    val zipLauncher = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        uri?.let(viewModel::onZipPicked)
    }
    val exeLauncher = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        uri?.let(viewModel::onExePicked)
    }
    // POST_NOTIFICATIONS is asked once, at first import (§14.5/§17.3),
    // never at onboarding. Denial downgrades to in-app progress only.
    val notifPrefs = remember {
        context.getSharedPreferences("shell_notif", android.content.Context.MODE_PRIVATE)
    }
    var notifDenied by remember { mutableStateOf(false) }
    val notifLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        notifDenied = !granted
        zipLauncher.launch(arrayOf("application/zip"))
    }
    fun launchZipPicker() {
        val needsPermission = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(
                context,
                Manifest.permission.POST_NOTIFICATIONS,
            ) != PackageManager.PERMISSION_GRANTED
        if (needsPermission && !notifPrefs.getBoolean("asked", false)) {
            notifPrefs.edit().putBoolean("asked", true).apply()
            notifLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        } else {
            notifDenied = needsPermission
            zipLauncher.launch(arrayOf("application/zip"))
        }
    }

    val state = viewModel.state
    var showDiscardImport by remember { mutableStateOf(false) }
    fun onWizardBack() {
        // §5.4: ask only while work is in flight; before any file
        // operation back pops immediately.
        val busy = state is ImportState.Scanning ||
            state is ImportState.Extracting ||
            state is ImportState.Registering
        if (busy) {
            showDiscardImport = true
        } else {
            navController.popBackStack()
        }
    }
    BackHandler { onWizardBack() }
    if (showDiscardImport) {
        AlertDialog(
            onDismissRequest = { showDiscardImport = false },
            title = { Text("Discard import?") },
            text = { Text("The import in progress will be cancelled. Nothing is added to your library.") },
            confirmButton = {
                TextButton(
                    onClick = {
                        showDiscardImport = false
                        viewModel.cancel()
                        navController.popBackStack()
                    },
                ) { Text("Discard") }
            },
            dismissButton = {
                TextButton(onClick = { showDiscardImport = false }) { Text("Keep importing") }
            },
        )
    }
    LaunchedEffect(state) {
        val done = state as? ImportState.Done
        if (done != null && viewModel.playAfter) {
            navController.navigate("play?gameId=${done.gameId}") {
                popUpTo("library")
            }
        }
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text("Add game") },
                navigationIcon = {
                    BackButton(onClick = ::onWizardBack)
                },
            )
        },
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
                .padding(Dimens.screenPadding)
                .verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(Dimens.spacingMd),
        ) {
            when (val current = state) {
                ImportState.Idle -> {
                    Text(
                        "Choose where the game lives. It stays there — NexArch registers the folder and plays from it in place.",
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    Button(onClick = { navController.navigate("browse?pick=true") }) {
                        Text("Game folder on this device")
                    }
                    Button(onClick = { treeLauncher.launch(null) }) {
                        Text("Choose via system picker")
                    }
                    Button(onClick = { launchZipPicker() }) {
                        Text("ZIP archive (extracted in place)")
                    }
                    if (notifDenied) {
                        Text(
                            "Notifications are off, so import progress will show only inside the app. Extraction still runs.",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Button(
                        onClick = {
                            exeLauncher.launch(arrayOf("application/x-msdownload", "application/octet-stream"))
                        },
                    ) {
                        Text("Single executable file")
                    }
                }

                is ImportState.Scanning -> {
                    Text("Scanning…", style = MaterialTheme.typography.titleMedium)
                    LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                }

                is ImportState.AwaitingConfirm -> {
                    val plan = current.plan
                    Text("Found your game", style = MaterialTheme.typography.headlineMedium)
                    Text(
                        "Engine: ${plan.engineKind.label} · Size: ${formatBytes(plan.totalBytes)} · Files: ${plan.fileCount}",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    if (plan.archiveFile == null) {
                        Text(
                            plan.sourceFolder.absolutePath,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    plan.warnings.forEach { warning ->
                        Text(
                            warning,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.error,
                        )
                    }
                    if (plan.archiveFile != null) {
                        Text("Archive will be extracted in place to:", style = MaterialTheme.typography.bodyMedium)
                        Text(
                            viewModel.destParentPath?.let { "$it/${plan.sourceFolder.name}" }
                                ?: plan.sourceFolder.absolutePath,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        TextButton(
                            onClick = {
                                navController.navigate("browse?pick=true&action=dest")
                            },
                        ) { Text("Choose extraction folder…") }
                        Text(
                            "Executable is auto-detected after extraction.",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        if (ImportProblem.DestinationExists in plan.problems) {
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Checkbox(
                                    checked = viewModel.overwriteConfirmed,
                                    onCheckedChange = viewModel::updateOverwriteConfirmed,
                                )
                                Text(
                                    "Folder already exists — overwrite its contents",
                                    style = MaterialTheme.typography.bodyMedium,
                                    color = MaterialTheme.colorScheme.error,
                                )
                            }
                        }
                    } else {
                        Text("Executable:", style = MaterialTheme.typography.titleMedium)
                        plan.candidates.forEach { candidate ->
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clickable { viewModel.selectExe(candidate.relPath) }
                                    .padding(vertical = Dimens.spacingXs),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                RadioButton(
                                    selected = viewModel.selectedExeRel == candidate.relPath,
                                    onClick = { viewModel.selectExe(candidate.relPath) },
                                )
                                Column {
                                    Text(candidate.relPath, style = MaterialTheme.typography.bodyMedium)
                                    candidate.pe?.let { pe ->
                                        Text(
                                            "${pe.machine.name} · ${pe.productName ?: pe.fileDescription ?: ""}",
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                    }
                                }
                            }
                        }
                    }
                    plan.problems.filterIsInstance<ImportProblem.MultipleExecutables>().firstOrNull()?.let {
                        Text(
                            "Several executables found — pick the game's main file above.",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    OutlinedTextField(
                        value = viewModel.title,
                        onValueChange = viewModel::updateTitle,
                        label = { Text("Title") },
                        singleLine = true,
                        modifier = Modifier.fillMaxWidth(),
                    )
                    Text("Profile:", style = MaterialTheme.typography.titleMedium)
                    Row(horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm)) {
                        ProfilePreset.entries.forEach { option ->
                            Button(
                                onClick = { viewModel.updatePreset(option) },
                                enabled = viewModel.preset != option,
                            ) {
                                Text("${option.label} · ${option.stepsPerFrame / 1000}k")
                            }
                        }
                    }
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(
                            checked = viewModel.playAfter,
                            onCheckedChange = viewModel::updatePlayAfter,
                        )
                        Text("Play after import", style = MaterialTheme.typography.bodyMedium)
                    }
                    Button(
                        onClick = viewModel::confirm,
                        enabled = plan.archiveFile == null ||
                            ImportProblem.DestinationExists !in plan.problems ||
                            viewModel.overwriteConfirmed,
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text(if (plan.archiveFile != null) "Extract and add" else "Add to library")
                    }
                }

                is ImportState.Extracting -> {
                    Text("Extracting…", style = MaterialTheme.typography.titleMedium)
                    if (current.totalEntries > 0) {
                        LinearProgressIndicator(
                            progress = { current.doneEntries.toFloat() / current.totalEntries },
                            modifier = Modifier.fillMaxWidth(),
                        )
                        Text(
                            "${current.doneEntries} / ${current.totalEntries} files · ${formatBytes(current.bytesDone)} / ${formatBytes(current.bytesTotal)}",
                            style = MaterialTheme.typography.bodySmall,
                        )
                    } else {
                        LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                    }
                    Button(onClick = viewModel::cancel) { Text("Cancel import") }
                }

                ImportState.Registering -> {
                    Text("Adding to library…", style = MaterialTheme.typography.titleMedium)
                    LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                }

                is ImportState.Done -> {
                    Text("Added to your library.", style = MaterialTheme.typography.headlineMedium)
                    Button(onClick = { navController.navigate("details/${current.gameId}") }) {
                        Text("Open game page")
                    }
                    TextButton(onClick = { navController.popBackStack() }) {
                        Text("Back to library")
                    }
                }

                is ImportState.Failed -> {
                    Text(
                        problemText(current.problem),
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.error,
                    )
                    if (current.problem is ImportProblem.DuplicateHash) {
                        Button(
                            onClick = {
                                viewModel.duplicateGameId?.let { id ->
                                    navController.navigate("details/$id")
                                }
                            },
                        ) { Text("Open existing game") }
                        TextButton(onClick = viewModel::registerAnyway) {
                            Text("Register another entry anyway")
                        }
                        if (current.problem.extractedFolder != null) {
                            TextButton(onClick = viewModel::discardExtracted) {
                                Text("Discard the extracted copy")
                            }
                        }
                    }
                    Button(onClick = viewModel::reset) { Text("Choose a different source") }
                }

                ImportState.Cancelled -> {
                    Text(
                        "Import cancelled. Nothing was added to your library.",
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    Button(onClick = viewModel::reset) { Text("Try again") }
                }
            }
        }
    }
}

private fun problemText(problem: ImportProblem): String = when (problem) {
    ImportProblem.SourceUnreachable -> "That location can't be reached. The storage card may be unmounted, or access was revoked."
    ImportProblem.NoExecutable -> "No Windows executable (.exe) was found in this folder. Pick the folder that contains the game's .exe."
    is ImportProblem.MultipleExecutables -> "Several executables were found. Go back and pick the game's main file."
    ImportProblem.UnsupportedArchive -> "That file isn't a readable ZIP archive."
    ImportProblem.NotEnoughSpace -> "Not enough free space to extract this archive here."
    is ImportProblem.DuplicateHash -> "This exact executable is already in your library."
    ImportProblem.ExtractionUnsafe -> "The archive contains unsafe paths and was rejected."
    ImportProblem.DestinationExists -> "The destination folder already has files in it."
}
