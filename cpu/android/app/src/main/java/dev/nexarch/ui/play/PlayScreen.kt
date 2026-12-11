package dev.nexarch.ui.play

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import dev.nexarch.AppContainer
import dev.nexarch.NexView
import dev.nexarch.R
import dev.nexarch.domain.session.ProfilePreset
import dev.nexarch.ui.theme.Dimens

/**
 * Play destination (plan §7.5): the retained `NexView` surface plus
 * the M0 stub control sheet. Session loading parameters
 * (`SessionParams`, plan §11) arrive in M2; until then Launch
 * starts the bridge session with the interim profile preset,
 * exactly as the prototype did.
 */
@Composable
fun PlayScreen(container: AppContainer, gameId: String?) {
    val context = LocalContext.current
    val nexView = remember(context) { NexView(context) }
    var launched by remember { mutableStateOf(false) }
    var preset by remember { mutableStateOf(ProfilePreset.Medium) }

    val title by produceState(initialValue = null, gameId) {
        value = gameId?.let { container.libraryRepository.game(it)?.title }
    }

    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(nexView, lifecycleOwner, launched) {
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_RESUME -> if (launched) nexView.onResumed()
                Lifecycle.Event.ON_PAUSE -> nexView.onPaused()
                else -> Unit
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            nexView.onPaused()
        }
    }

    Box(modifier = Modifier.fillMaxSize()) {
        AndroidView(factory = { nexView }, modifier = Modifier.fillMaxSize())
        Surface(
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .fillMaxWidth(),
            color = MaterialTheme.colorScheme.surface,
        ) {
            Column(
                modifier = Modifier.padding(Dimens.screenPadding),
                verticalArrangement = Arrangement.spacedBy(Dimens.spacingSm),
            ) {
                title?.let {
                    Text(it, style = MaterialTheme.typography.titleMedium)
                }
                Text(
                    text = stringResource(R.string.play_stub_note),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Row(horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm)) {
                    ProfilePreset.entries.forEach { option ->
                        Button(
                            onClick = { preset = option },
                            enabled = preset != option,
                        ) {
                            Text(option.label)
                        }
                    }
                }
                Button(
                    onClick = {
                        nexView.setProfile(preset.code)
                        launched = true
                        nexView.onResumed()
                    },
                ) {
                    Text(stringResource(R.string.launch))
                }
            }
        }
    }
}
