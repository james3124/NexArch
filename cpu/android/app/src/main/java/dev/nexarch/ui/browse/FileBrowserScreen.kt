package dev.nexarch.ui.browse

import dev.nexarch.R
import androidx.compose.ui.res.stringResource

import android.os.Environment
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.activity.compose.BackHandler
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.compose.ui.platform.LocalContext
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.nexarch.data.settings.RecentExe
import dev.nexarch.domain.import.PeInfo
import dev.nexarch.domain.import.PeInspector
import dev.nexarch.ui.components.BackButton
import dev.nexarch.ui.library.formatBytes
import dev.nexarch.ui.theme.Dimens
import dev.nexarch.ui.viewModelFactory
import dev.nexarch.util.Paths
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File

/**
 * File explorer (plan §7.4, §9): root shortcuts, breadcrumbs,
 * search-in-folder, sort modes, list/grid views, new folder,
 * exe action sheet (Run now / Add to library / PE details), and
 * folder-pick mode for import, re-link, and relocate targets.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun FileBrowserScreen(
    pick: Boolean,
    onPicked: (File) -> Unit,
    onBack: () -> Unit,
    savedStateHandle: SavedStateHandle,
    recents: List<RecentExe> = emptyList(),
    libraryRoots: List<File> = emptyList(),
    onRunExe: ((File) -> Unit)? = null,
    onAddToLibrary: ((File) -> Unit)? = null,
    onOpenSettings: (() -> Unit)? = null,
) {
    val viewModel: BrowseViewModel = viewModel(
        factory = viewModelFactory { BrowseViewModel(savedStateHandle) },
    )
    val context = LocalContext.current
    var selectedExe by remember { mutableStateOf<File?>(null) }
    var query by remember { mutableStateOf("") }
    var gridMode by remember { mutableStateOf(false) }
    var showNewFolder by remember { mutableStateOf(false) }
    var newFolderName by remember { mutableStateOf("") }

    // Resume-keyed refresh (import-audit #9): access/volumes are
    // re-probed on every ON_RESUME so returning from system Settings
    // or a volume change is reflected without leaving composition.
    var resumeTick by remember { mutableIntStateOf(0) }
    val lifecycleOwner = androidx.lifecycle.compose.LocalLifecycleOwner.current
    DisposableEffect(lifecycleOwner) {
        val observer = androidx.lifecycle.LifecycleEventObserver { _, event ->
            if (event == androidx.lifecycle.Lifecycle.Event.ON_RESUME) resumeTick++
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    val hasAccess by produceState(initialValue = true, resumeTick) {
        value = withContext(Dispatchers.IO) { Paths.hasAllFilesAccess(context) }
    }
    val volumes by produceState(initialValue = emptyList<File>(), resumeTick) {
        value = withContext(Dispatchers.IO) {
            File("/storage").listFiles()
                ?.filter { it.isDirectory && it.name != "emulated" && it.name != "self" }
                ?: emptyList()
        }
    }

    // System back walks up folders before popping (§5.4).
    BackHandler {
        if (!viewModel.up()) onBack()
    }

    val visibleEntries = if (query.isBlank()) {
        viewModel.entries
    } else {
        viewModel.entries.filter { it.name.contains(query, ignoreCase = true) }
    }

    // Recents prune vanished files lazily on display (§9.3).
    val liveRecents by produceState(initialValue = emptyList<RecentExe>(), recents) {
        value = withContext(Dispatchers.IO) {
            recents.filter { runCatching { File(it.path).isFile }.getOrDefault(false) }
        }
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text(viewModel.currentDir.name.ifBlank { viewModel.currentDir.path }) },
                navigationIcon = {
                    BackButton(
                        onClick = { if (!viewModel.up()) onBack() },
                    )
                },
                actions = {
                    TextButton(onClick = {
                        val next = BrowseSort.entries[
                            (viewModel.sortMode.ordinal + 1) % BrowseSort.entries.size
                        ]
                        viewModel.setSort(next)
                    }) { Text(viewModel.sortMode.name.lowercase().replaceFirstChar { it.uppercase() }) }
                    TextButton(onClick = { gridMode = !gridMode }) {
                        Text(if (gridMode) "List" else "Grid")
                    }
                    if (!pick && hasAccess) {
                        TextButton(onClick = { showNewFolder = true; newFolderName = "" }) {
                            Text(stringResource(R.string.browse_new_folder))
                        }
                    }
                },
            )
        },
        bottomBar = {
            if (pick) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(Dimens.screenPadding),
                ) {
                    Text(
                        text = viewModel.currentDir.path,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Button(
                        onClick = { onPicked(viewModel.currentDir) },
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text(stringResource(R.string.browse_use_this_folder))
                    }
                }
            }
        },
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding),
        ) {
            if (!hasAccess) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = Dimens.screenPadding, vertical = Dimens.spacingSm),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(stringResource(R.string.browse_limited_storage_access_some_folders_may_be_unavailable),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                        modifier = Modifier.weight(1f),
                    )
                    TextButton(onClick = { onOpenSettings?.invoke() }) { Text(stringResource(R.string.settings_title)) }
                }
            }
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState())
                    .padding(horizontal = Dimens.screenPadding, vertical = Dimens.spacingXs),
                horizontalArrangement = Arrangement.spacedBy(Dimens.spacingXs),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                TextButton(onClick = { viewModel.open(Environment.getExternalStorageDirectory()) }) {
                    Text(stringResource(R.string.browse_internal))
                }
                TextButton(onClick = { viewModel.open(Paths.defaultBrowseRoot()) }) {
                    Text(stringResource(R.string.browse_downloads))
                }
                volumes.forEach { volume ->
                    TextButton(onClick = { viewModel.open(volume) }) {
                        Text(volume.name)
                    }
                }
                libraryRoots.forEach { root ->
                    TextButton(onClick = { viewModel.open(root) }) {
                        Text(root.name.ifBlank { root.path })
                    }
                }
            }
            if (liveRecents.isNotEmpty() && !pick) {
                Text(stringResource(R.string.browse_recent_executables),
                    style = MaterialTheme.typography.titleSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(
                        start = Dimens.screenPadding,
                        top = Dimens.spacingSm,
                    ),
                )
                liveRecents.take(5).forEach { recent ->
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable { selectedExe = File(recent.path) }
                            .padding(
                                horizontal = Dimens.screenPadding,
                                vertical = Dimens.spacingXs,
                            ),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = File(recent.path).name,
                            style = MaterialTheme.typography.bodyMedium,
                            modifier = Modifier.weight(1f),
                        )
                        Text(
                            text = recent.path,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
            // Breadcrumbs (plan §7.4): every ancestor segment navigates.
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState())
                    .padding(horizontal = Dimens.screenPadding),
                horizontalArrangement = Arrangement.spacedBy(Dimens.spacingXs),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                val segments = mutableListOf<File>()
                var cursor: File? = viewModel.currentDir
                while (cursor != null) {
                    segments += cursor
                    cursor = cursor.parentFile
                }
                segments.asReversed().forEachIndexed { index, segment ->
                    if (index > 0) Text(stringResource(R.string.browse_empty_text), color = MaterialTheme.colorScheme.onSurfaceVariant)
                    TextButton(onClick = { viewModel.open(segment) }) {
                        Text(segment.name.ifBlank { segment.path })
                    }
                }
            }
            OutlinedTextField(
                value = query,
                onValueChange = { query = it },
                placeholder = { Text(stringResource(R.string.browse_search_this_folder)) },
                singleLine = true,
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = Dimens.screenPadding, vertical = Dimens.spacingSm),
            )
            viewModel.error?.let { message ->
                Text(
                    text = message,
                    color = MaterialTheme.colorScheme.error,
                    style = MaterialTheme.typography.bodyMedium,
                    modifier = Modifier.padding(Dimens.screenPadding),
                )
            }
            if (viewModel.truncated) {
                Text(stringResource(R.string.browse_folder_too_large_to_list_fully_showing_the_first_entries),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(horizontal = Dimens.screenPadding),
                )
            }
            PullToRefreshBox(
                isRefreshing = viewModel.loading,
                onRefresh = { viewModel.open(viewModel.currentDir) },
                modifier = Modifier.fillMaxSize(),
            ) {
                if (gridMode) {
                    LazyVerticalGrid(
                        columns = GridCells.Adaptive(minSize = 120.dp),
                        modifier = Modifier.fillMaxSize(),
                    ) {
                        items(visibleEntries, key = { it.path }) { file ->
                            BrowserEntryRow(
                                file = file,
                                pick = pick,
                                onOpenDir = { viewModel.open(file) },
                                onSelectExe = { selectedExe = file },
                            )
                        }
                    }
                } else {
                    LazyColumn(modifier = Modifier.fillMaxSize()) {
                        items(visibleEntries, key = { it.path }) { file ->
                            BrowserEntryRow(
                                file = file,
                                pick = pick,
                                onOpenDir = { viewModel.open(file) },
                                onSelectExe = { selectedExe = file },
                            )
                        }
                    }
                }
            }
        }
    }

    if (showNewFolder) {
        AlertDialog(
            onDismissRequest = { showNewFolder = false },
            title = { Text(stringResource(R.string.browse_new_folder)) },
            text = {
                OutlinedTextField(
                    value = newFolderName,
                    onValueChange = { newFolderName = it },
                    label = { Text(stringResource(R.string.browse_folder_name)) },
                    singleLine = true,
                )
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        viewModel.createFolder(newFolderName)
                        showNewFolder = false
                    },
                ) { Text(stringResource(R.string.browse_create)) }
            },
            dismissButton = {
                TextButton(onClick = { showNewFolder = false }) { Text(stringResource(R.string.browse_cancel)) }
            },
        )
    }

    selectedExe?.let { exe ->
        // Resolved flag distinguishes "still inspecting" from
        // "inspected, not a valid PE" (both have peInfo == null).
        var peResolved by remember(exe.absolutePath) { mutableStateOf(false) }
        var peInfo by remember(exe.absolutePath) { mutableStateOf<PeInfo?>(null) }
        LaunchedEffect(exe.absolutePath) {
            peInfo = withContext(Dispatchers.IO) {
                runCatching { PeInspector.inspect(exe) }.getOrNull()
            }
            peResolved = true
        }
        AlertDialog(
            onDismissRequest = { selectedExe = null },
            title = { Text(exe.name) },
            text = {
                Column {
                    val info = peInfo
                    if (info == null) {
                        Text(stringResource(R.string.browse_not_a_readable_windows_executable_or_details_are_still_l))
                    } else {
                        Text(stringResource(R.string.browse_arch, info.machine.name))
                        Text(stringResource(if (info.isDll) R.string.browse_type_dll else R.string.browse_type_exe))
                        Text(stringResource(R.string.browse_subsystem, info.subsystem))
                        Text(stringResource(R.string.browse_exports, stringResource(if (info.hasExports) R.string.browse_yes else R.string.browse_no)))
                        info.productName?.let { Text(stringResource(R.string.browse_product, it)) }
                        info.fileDescription?.let { Text(stringResource(R.string.browse_description, it)) }
                    }
                }
            },
            confirmButton = {
                Row {
                    TextButton(
                        enabled = peResolved,
                        onClick = {
                            val file = exe
                            selectedExe = null
                            onRunExe?.invoke(file)
                        },
                    ) { Text(stringResource(R.string.browse_run_now)) }
                    TextButton(
                        enabled = peResolved,
                        onClick = {
                            selectedExe = null
                            // Pass the exe itself: the wizard pre-selects
                            // it instead of re-ranking the whole folder.
                            onAddToLibrary?.invoke(exe)
                        },
                    ) { Text(stringResource(R.string.browse_add_to_library)) }
                }
            },
            dismissButton = {
                TextButton(onClick = { selectedExe = null }) { Text(stringResource(R.string.browse_cancel)) }
            },
        )
    }
}

@Composable
private fun BrowserEntryRow(
    file: File,
    pick: Boolean,
    onOpenDir: () -> Unit,
    onSelectExe: () -> Unit,
) {
    val isExe = file.isFile && file.name.endsWith(".exe", ignoreCase = true)
    val isDll = file.isFile && file.name.endsWith(".dll", ignoreCase = true)
    val isShortcut = file.isFile && file.name.endsWith(".lnk", ignoreCase = true)
    val rowAlpha = if (isDll) 0.45f else 1f
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(enabled = file.isDirectory || (!pick && isExe)) {
                if (file.isDirectory) onOpenDir() else onSelectExe()
            }
            .padding(horizontal = Dimens.screenPadding, vertical = Dimens.spacingSm),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = file.name,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurface.copy(alpha = rowAlpha),
            modifier = Modifier.weight(1f),
        )
        Text(
            text = when {
                file.isDirectory -> "Folder"
                isShortcut -> "Shortcut (unsupported)"
                isDll -> "DLL · ${formatBytes(file.length())}"
                isExe -> "EXE · ${formatBytes(file.length())}"
                else -> formatBytes(file.length())
            },
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = rowAlpha),
        )
    }
}
