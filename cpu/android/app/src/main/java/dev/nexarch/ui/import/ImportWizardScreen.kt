package dev.nexarch.ui.import

import dev.nexarch.R
import androidx.compose.ui.res.stringResource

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
                // Browser Add pre-selects the clicked exe (import-audit
                // #10): apply before the scan so the VM honours it.
                val exeName = container.pendingImportExe.value
                container.pendingImportExe.value = null
                viewModel.selectExeByName(exeName)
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
            title = { Text(stringResource(R.string.import_discard_import)) },
            text = { Text(stringResource(R.string.import_the_import_in_progress_will_be_cancelled_nothing_is_adde)) },
            confirmButton = {
                TextButton(
                    onClick = {
                        showDiscardImport = false
                        viewModel.cancel()
                        navController.popBackStack()
                    },
                ) { Text(stringResource(R.string.import_discard)) }
            },
            dismissButton = {
                TextButton(onClick = { showDiscardImport = false }) { Text(stringResource(R.string.import_keep_importing)) }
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
                title = { Text(stringResource(R.string.add_game)) },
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
                    Text(stringResource(R.string.import_choose_where_the_game_lives_it_stays_there_nexarch_regis),
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    Button(onClick = { navController.navigate("browse?pick=true") }) {
                        Text(stringResource(R.string.import_game_folder_on_this_device))
                    }
                    Button(onClick = { treeLauncher.launch(null) }) {
                        Text(stringResource(R.string.import_choose_via_system_picker))
                    }
                    Button(onClick = { launchZipPicker() }) {
                        Text(stringResource(R.string.import_zip_archive_extracted_in_place))
                    }
                    if (notifDenied) {
                        Text(stringResource(R.string.import_notifications_are_off_so_import_progress_will_show_only),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Button(
                        onClick = {
                            exeLauncher.launch(arrayOf("application/x-msdownload", "application/octet-stream"))
                        },
                    ) {
                        Text(stringResource(R.string.import_single_executable_file))
                    }
                }

                is ImportState.Scanning -> {
                    Text(stringResource(R.string.import_scanning), style = MaterialTheme.typography.titleMedium)
                    LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                }

                is ImportState.AwaitingConfirm -> {
                    val plan = current.plan
                    Text(stringResource(R.string.details_found_your_game), style = MaterialTheme.typography.headlineMedium)
                    Text(
                        stringResource(R.string.import_engine_line, plan.engineKind.label, formatBytes(plan.totalBytes), plan.fileCount),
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
                        Text(stringResource(R.string.import_archive_will_be_extracted_in_place_to), style = MaterialTheme.typography.bodyMedium)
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
                        ) { Text(stringResource(R.string.import_choose_extraction_folder)) }
                        Text(stringResource(R.string.import_executable_is_auto_detected_after_extraction),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        if (ImportProblem.DestinationExists in plan.problems) {
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Checkbox(
                                    checked = viewModel.overwriteConfirmed,
                                    onCheckedChange = viewModel::updateOverwriteConfirmed,
                                )
                                Text(stringResource(R.string.import_folder_already_exists_overwrite_its_contents),
                                    style = MaterialTheme.typography.bodyMedium,
                                    color = MaterialTheme.colorScheme.error,
                                )
                            }
                        }
                    } else {
                        Text(stringResource(R.string.import_executable), style = MaterialTheme.typography.titleMedium)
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
                                            stringResource(R.string.import_pe_line, pe.machine.name, pe.productName ?: pe.fileDescription ?: ""),
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                    }
                                }
                            }
                        }
                    }
                    plan.problems.filterIsInstance<ImportProblem.MultipleExecutables>().firstOrNull()?.let {
                        Text(stringResource(R.string.import_several_executables_found_pick_the_game_s_main_file_abov),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    OutlinedTextField(
                        value = viewModel.title,
                        onValueChange = viewModel::updateTitle,
                        label = { Text(stringResource(R.string.import_title)) },
                        singleLine = true,
                        modifier = Modifier.fillMaxWidth(),
                    )
                    Text(stringResource(R.string.import_profile), style = MaterialTheme.typography.titleMedium)
                    Row(horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm)) {
                        ProfilePreset.entries.forEach { option ->
                            Button(
                                onClick = { viewModel.updatePreset(option) },
                                enabled = viewModel.preset != option,
                            ) {
                                Text(stringResource(R.string.import_preset_button, option.label, option.stepsPerFrame / 1000))
                            }
                        }
                    }
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(
                            checked = viewModel.playAfter,
                            onCheckedChange = viewModel::updatePlayAfter,
                        )
                        Text(stringResource(R.string.import_play_after_import), style = MaterialTheme.typography.bodyMedium)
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
                    Text(stringResource(R.string.import_extracting), style = MaterialTheme.typography.titleMedium)
                    if (current.totalEntries > 0) {
                        LinearProgressIndicator(
                            progress = { current.doneEntries.toFloat() / current.totalEntries },
                            modifier = Modifier.fillMaxWidth(),
                        )
                        Text(
                            stringResource(R.string.import_extracting_progress, current.doneEntries, current.totalEntries, formatBytes(current.bytesDone), formatBytes(current.bytesTotal)),
                            style = MaterialTheme.typography.bodySmall,
                        )
                    } else {
                        LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                    }
                    Button(onClick = viewModel::cancel) { Text(stringResource(R.string.import_cancel_import)) }
                }

                ImportState.Registering -> {
                    Text(stringResource(R.string.import_adding_to_library), style = MaterialTheme.typography.titleMedium)
                    LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                }

                is ImportState.Done -> {
                    Text(stringResource(R.string.import_added_to_your_library), style = MaterialTheme.typography.headlineMedium)
                    Button(onClick = { navController.navigate("details/${current.gameId}") }) {
                        Text(stringResource(R.string.import_open_game_page))
                    }
                    TextButton(onClick = { navController.popBackStack() }) {
                        Text(stringResource(R.string.import_back_to_library))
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
                        ) { Text(stringResource(R.string.import_open_existing_game)) }
                        TextButton(onClick = viewModel::registerAnyway) {
                            Text(stringResource(R.string.import_register_another_entry_anyway))
                        }
                        if (current.problem.extractedFolder != null) {
                            TextButton(onClick = viewModel::discardExtracted) {
                                Text(stringResource(R.string.import_discard_the_extracted_copy))
                            }
                        }
                    }
                    Button(onClick = viewModel::reset) { Text(stringResource(R.string.import_choose_a_different_source)) }
                }

                ImportState.Cancelled -> {
                    Text(stringResource(R.string.import_import_cancelled_nothing_was_added_to_your_library),
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    Button(onClick = viewModel::reset) { Text(stringResource(R.string.import_try_again)) }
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
