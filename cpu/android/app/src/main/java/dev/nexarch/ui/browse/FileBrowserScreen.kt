package dev.nexarch.ui.browse

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import dev.nexarch.ui.library.formatBytes
import dev.nexarch.ui.theme.Dimens
import java.io.File

/**
 * File explorer (plan §7.4). In pick mode the bottom bar confirms
 * the current folder; in browse mode folders descend (run actions
 * on `.exe` rows arrive with M2).
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun FileBrowserScreen(
    pick: Boolean,
    onPicked: (File) -> Unit,
    onBack: () -> Unit,
) {
    val viewModel = remember { BrowseViewModel() }
    DisposableEffect(viewModel) {
        onDispose { viewModel.clear() }
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text(viewModel.currentDir.name.ifBlank { viewModel.currentDir.path }) },
                navigationIcon = {
                    TextButton(
                        onClick = { if (!viewModel.up()) onBack() },
                    ) { Text("←") }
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
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable(enabled = file.isDirectory) { viewModel.open(file) }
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
                                file.name.endsWith(".exe", ignoreCase = true) -> "EXE · ${formatBytes(file.length())}"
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
}
