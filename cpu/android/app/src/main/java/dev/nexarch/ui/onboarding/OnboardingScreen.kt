package dev.nexarch.ui.onboarding

import android.Manifest
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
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
import kotlinx.coroutines.launch

/**
 * First-run flow (plan §7.9): welcome → storage rationale/grant →
 * first game. Skipping the grant lands in the designed degraded
 * mode (§14.4); the grant can be given later from Settings.
 */
@Composable
fun OnboardingScreen(settings: SettingsRepository, onDone: (pickFolder: Boolean) -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var page by remember { mutableIntStateOf(0) }
    var granted by remember { mutableStateOf(Paths.hasAllFilesAccess(context)) }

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

    fun finish(pickFolder: Boolean) {
        scope.launch {
            settings.setStorageAccessGranted(granted)
            settings.setOnboardingDone(true)
        }
        onDone(pickFolder)
    }

    fun requestAccess() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            context.startActivity(
                Intent(
                    Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                    Uri.parse("package:${context.packageName}"),
                ),
            )
        } else {
            permissionLauncher.launch(Manifest.permission.WRITE_EXTERNAL_STORAGE)
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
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
                    onClick = { page = 1 },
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
                    Text(
                        "Access granted",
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
                    onClick = { page = 2 },
                    modifier = Modifier.padding(top = Dimens.spacingSm),
                ) {
                    Text(stringResource(R.string.onboarding_continue))
                }
                TextButton(
                    onClick = { finish(pickFolder = false) },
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
                Button(
                    onClick = { finish(pickFolder = true) },
                    modifier = Modifier.padding(top = Dimens.spacingLg),
                ) {
                    Text(stringResource(R.string.onboarding_choose_folder))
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
