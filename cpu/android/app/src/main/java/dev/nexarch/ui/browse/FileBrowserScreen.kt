package dev.nexarch.ui.browse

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
import androidx.compose.runtime.getValue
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
    var refreshing by remember { mutableStateOf(false) }

    val hasAccess by produceState(initialValue = true) {
        value = withContext(Dispatchers.IO) { Paths.hasAllFilesAccess(context) }
    }
    val volumes by produceState(initialValue = emptyList<File>()) {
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
                            Text("New folder")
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
                        Text("Use this folder")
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
                    Text(
                        "Limited storage access — some folders may be unavailable.",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                        modifier = Modifier.weight(1f),
                    )
                    TextButton(onClick = { onOpenSettings?.invoke() }) { Text("Settings") }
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
                    Text("Internal")
                }
                TextButton(onClick = { viewModel.open(Paths.defaultBrowseRoot()) }) {
                    Text("Downloads")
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
                Text(
                    "Recent executables",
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
                    if (index > 0) Text("›", color = MaterialTheme.colorScheme.onSurfaceVariant)
                    TextButton(onClick = { viewModel.open(segment) }) {
                        Text(segment.name.ifBlank { segment.path })
                    }
                }
            }
            OutlinedTextField(
                value = query,
                onValueChange = { query = it },
                placeholder = { Text("Search this folder") },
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
                Text(
                    "Folder too large to list fully — showing the first entries. Use search.",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(horizontal = Dimens.screenPadding),
                )
            }
            PullToRefreshBox(
                isRefreshing = refreshing,
                onRefresh = {
                    refreshing = true
                    viewModel.open(viewModel.currentDir)
                    refreshing = false
                },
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
            title = { Text("New folder") },
            text = {
                OutlinedTextField(
                    value = newFolderName,
                    onValueChange = { newFolderName = it },
                    label = { Text("Folder name") },
                    singleLine = true,
                )
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        viewModel.createFolder(newFolderName)
                        showNewFolder = false
                    },
                ) { Text("Create") }
            },
            dismissButton = {
                TextButton(onClick = { showNewFolder = false }) { Text("Cancel") }
            },
        )
    }

    selectedExe?.let { exe ->
        val peInfo by produceState<PeInfo?>(initialValue = null, exe.absolutePath) {
            value = withContext(Dispatchers.IO) { PeInspector.inspect(exe) }
        }
        AlertDialog(
            onDismissRequest = { selectedExe = null },
            title = { Text(exe.name) },
            text = {
                Column {
                    val info = peInfo
                    if (info == null) {
                        Text("Not a readable Windows executable, or details are still loading.")
                    } else {
                        Text("Architecture: ${info.machine.name}")
                        Text("Type: ${if (info.isDll) "DLL" else "Executable"}")
                        Text("Subsystem: ${info.subsystem}")
                        Text("Exports: ${if (info.hasExports) "yes" else "no"}")
                        info.productName?.let { Text("Product: $it") }
                        info.fileDescription?.let { Text("Description: $it") }
                    }
                }
            },
            confirmButton = {
                Row {
                    TextButton(
                        onClick = {
                            val file = exe
                            selectedExe = null
                            onRunExe?.invoke(file)
                        },
                    ) { Text("Run now") }
                    TextButton(
                        onClick = {
                            val parent = exe.parentFile
                            selectedExe = null
                            if (parent != null) onAddToLibrary?.invoke(parent)
                        },
                    ) { Text("Add to library") }
                }
            },
            dismissButton = {
                TextButton(onClick = { selectedExe = null }) { Text("Cancel") }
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
