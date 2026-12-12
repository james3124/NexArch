package dev.nexarch.ui.onboarding

import android.Manifest
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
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
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextAlign
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import dev.nexarch.R
import dev.nexarch.data.settings.SettingsRepository
import dev.nexarch.ui.theme.Dimens
import dev.nexarch.util.Paths
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

/**
 * First-run flow (plan §7.9): swipeable pager — welcome → storage
 * rationale/grant → first game (folder pick, browse, or scan offer
 * for exe folders under Downloads). Skipping the grant lands in
 * the designed degraded mode (§14.4); page survives process death
 * via the saveable pager state.
 */
@Composable
fun OnboardingScreen(
    settings: SettingsRepository,
    onDone: (pickFolder: Boolean, browse: Boolean, folderPath: String?) -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    // Saveable pager: process death on page 2 resumes on page 2
    // (§7.9/H.1), and onboarding_done is still false.
    var savedPage by rememberSaveable { mutableIntStateOf(0) }
    val pagerState = rememberPagerState(initialPage = savedPage) { 3 }
    LaunchedEffect(pagerState.currentPage) { savedPage = pagerState.currentPage }
    var granted by rememberSaveable { mutableStateOf(Paths.hasAllFilesAccess(context)) }

    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                granted = Paths.hasAllFilesAccess(context)
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    val permissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted = Paths.hasAllFilesAccess(context) }

    val downloadOffers by produceState(initialValue = emptyList<File>(), granted) {
        value = withContext(Dispatchers.IO) {
            if (!Paths.hasAllFilesAccess(context)) {
                emptyList()
            } else {
                val downloads = Paths.defaultBrowseRoot()
                downloads.listFiles()
                    ?.filter { dir ->
                        dir.isDirectory && dir.listFiles()?.any {
                            it.name.endsWith(".exe", ignoreCase = true)
                        } == true
                    }
                    ?.take(5)
                    ?: emptyList()
            }
        }
    }

    fun finish(pickFolder: Boolean, browse: Boolean = false, folderPath: String? = null) {
        // Writes complete BEFORE the callback (import-audit #14):
        // process death in the gap must not lose the chosen action
        // after onboarding_done flipped.
        scope.launch {
            runCatching {
                settings.setStorageAccessGranted(granted)
                settings.setOnboardingDone(true)
            }
            onDone(pickFolder, browse, folderPath)
        }
    }

    fun requestAccess() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            // Guarded (import-audit #15): OEM builds may lack the action.
            val opened = runCatching {
                context.startActivity(
                    Intent(
                        Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                        Uri.parse("package:${context.packageName}"),
                    ),
                )
                true
            }.getOrDefault(false)
            if (!opened) {
                runCatching {
                    context.startActivity(
                        Intent(
                            Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                            Uri.parse("package:${context.packageName}"),
                        ),
                    )
                }
            }
        } else {
            permissionLauncher.launch(Manifest.permission.WRITE_EXTERNAL_STORAGE)
        }
    }

    HorizontalPager(
        state = pagerState,
        modifier = Modifier.fillMaxSize(),
    ) { page ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(androidx.compose.foundation.rememberScrollState())
                .padding(Dimens.screenPadding),
            verticalArrangement = Arrangement.Center,
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            when (page) {
                0 -> {
                    Text(
                        stringResource(R.string.onboarding_welcome_title),
                        style = MaterialTheme.typography.headlineMedium,
                        textAlign = TextAlign.Center,
                    )
                    Text(
                        stringResource(R.string.onboarding_welcome_body),
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        textAlign = TextAlign.Center,
                        modifier = Modifier.padding(top = Dimens.spacingSm),
                    )
                    Button(
                        onClick = { scope.launch { pagerState.animateScrollToPage(1) } },
                        modifier = Modifier.padding(top = Dimens.spacingLg),
                    ) {
                        Text(stringResource(R.string.onboarding_continue))
                    }
                }
                1 -> {
                    Text(
                        stringResource(R.string.onboarding_storage_title),
                        style = MaterialTheme.typography.headlineMedium,
                        textAlign = TextAlign.Center,
                    )
                    Text(
                        stringResource(R.string.onboarding_storage_body),
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        textAlign = TextAlign.Center,
                        modifier = Modifier.padding(top = Dimens.spacingSm),
                    )
                    if (granted) {
                        Text(stringResource(R.string.onboarding_access_granted),
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.primary,
                            modifier = Modifier.padding(top = Dimens.spacingLg),
                        )
                    } else {
                        Button(
                            onClick = { requestAccess() },
                            modifier = Modifier.padding(top = Dimens.spacingLg),
                        ) {
                            Text(stringResource(R.string.onboarding_grant))
                        }
                    }
                    Button(
                        onClick = { scope.launch { pagerState.animateScrollToPage(2) } },
                        modifier = Modifier.padding(top = Dimens.spacingSm),
                    ) {
                        Text(stringResource(R.string.onboarding_continue))
                    }
                    TextButton(
                        onClick = { scope.launch { pagerState.animateScrollToPage(2) } },
                        modifier = Modifier.padding(top = Dimens.spacingSm),
                    ) {
                        Text(stringResource(R.string.onboarding_not_now))
                    }
                }
                else -> {
                    Text(
                        stringResource(R.string.onboarding_first_title),
                        style = MaterialTheme.typography.headlineMedium,
                        textAlign = TextAlign.Center,
                    )
                    if (downloadOffers.isNotEmpty()) {
                        Text(stringResource(R.string.onboarding_found_on_this_device),
                            style = MaterialTheme.typography.titleMedium,
                            modifier = Modifier.padding(top = Dimens.spacingLg),
                        )
                        downloadOffers.forEach { folder ->
                            Button(
                                onClick = { finish(pickFolder = false, folderPath = folder.absolutePath) },
                                modifier = Modifier.padding(top = Dimens.spacingSm),
                            ) {
                                Text(stringResource(R.string.onboarding_add_folder, folder.name))
                            }
                        }
                    }
                    Button(
                        onClick = { finish(pickFolder = true) },
                        modifier = Modifier.padding(top = Dimens.spacingLg),
                    ) {
                        Text(stringResource(R.string.onboarding_choose_folder))
                    }
                    TextButton(
                        onClick = { finish(pickFolder = false, browse = true) },
                        modifier = Modifier.padding(top = Dimens.spacingSm),
                    ) {
                        Text(stringResource(R.string.onboarding_browse_files))
                    }
                    TextButton(
                        onClick = { finish(pickFolder = false) },
                        modifier = Modifier.padding(top = Dimens.spacingSm),
                    ) {
                        Text(stringResource(R.string.onboarding_later))
                    }
                }
            }
        }
    }
}
