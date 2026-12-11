package dev.nexarch.ui.browse

import dev.nexarch.ui.components.BackButton

import androidx.lifecycle.viewmodel.compose.viewModel
import dev.nexarch.ui.viewModelFactory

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
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import dev.nexarch.domain.import.PeInfo
import dev.nexarch.domain.import.PeInspector
import dev.nexarch.domain.model.Game
import dev.nexarch.ui.library.formatBytes
import dev.nexarch.ui.theme.Dimens
import dev.nexarch.util.Paths
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File

/**
 * File explorer (plan §7.4, §9): root shortcuts, recent games,
 * exe action sheet (Run now / Add to library / PE details), and
 * folder-pick mode for import, re-link, and relocate targets.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun FileBrowserScreen(
    pick: Boolean,
    onPicked: (File) -> Unit,
    onBack: () -> Unit,
    recentGames: List<Game> = emptyList(),
    onOpenGame: ((String) -> Unit)? = null,
    onRunExe: ((File) -> Unit)? = null,
    onAddToLibrary: ((File) -> Unit)? = null,
) {
    val viewModel: BrowseViewModel = viewModel(
        factory = viewModelFactory { BrowseViewModel() },
    )
    var selectedExe by remember { mutableStateOf<File?>(null) }

    val volumes by produceState(initialValue = emptyList<File>()) {
        value = withContext(Dispatchers.IO) {
            File("/storage").listFiles()
                ?.filter { it.isDirectory && it.name != "emulated" && it.name != "self" }
                ?: emptyList()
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
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState())
                    .padding(horizontal = Dimens.screenPadding, vertical = Dimens.spacingSm),
                horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm),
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
                recentGames.forEach { game ->
                    TextButton(onClick = { onOpenGame?.invoke(game.id) }) {
                        Text(game.title)
                    }
                }
            }
            viewModel.error?.let { message ->
                Text(
                    text = message,
                    color = MaterialTheme.colorScheme.error,
                    style = MaterialTheme.typography.bodyMedium,
                    modifier = Modifier.padding(Dimens.screenPadding),
                )
            }
            LazyColumn(modifier = Modifier.fillMaxSize()) {
                items(viewModel.entries, key = { it.path }) { file ->
                    val isExe = file.isFile && file.name.endsWith(".exe", ignoreCase = true)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable(enabled = file.isDirectory || (!pick && isExe)) {
                                if (file.isDirectory) {
                                    viewModel.open(file)
                                } else {
                                    selectedExe = file
                                }
                            }
                            .padding(horizontal = Dimens.screenPadding, vertical = Dimens.spacingSm),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = file.name,
                            style = MaterialTheme.typography.bodyMedium,
                            modifier = Modifier.weight(1f),
                        )
                        Text(
                            text = when {
                                file.isDirectory -> "Folder"
                                isExe -> "EXE · ${formatBytes(file.length())}"
                                else -> formatBytes(file.length())
                            },
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
        }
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
                        Text("Not a readable Windows executable added here yet — file details are still loading, or this isn't a PE file.")
                    } else {
                        Text("Architecture: ${info.machine.name}")
                        Text("Type: ${if (info.isDll) "DLL" else "Executable"}")
                        Text("Subsystem: ${info.subsystem}")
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
