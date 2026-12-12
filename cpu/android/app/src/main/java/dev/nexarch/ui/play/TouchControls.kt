package dev.nexarch.ui.play

import dev.nexarch.R
import androidx.compose.ui.res.stringResource

import androidx.compose.foundation.border
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.unit.dp
import dev.nexarch.domain.session.TouchControl
import dev.nexarch.domain.session.TouchControlKind
import dev.nexarch.domain.session.TouchLayout
import dev.nexarch.ui.theme.Dimens
import java.util.UUID

/**
 * On-screen touch controls over the live surface (plan §7.6):
 * a virtual stick (relative mouse motion), L/R click buttons,
 * and remappable key buttons. Positions are fractions of the
 * surface; the editor below rearranges them per game.
 */
@Composable
fun TouchControlsOverlay(
    layout: TouchLayout,
    onStickActive: (Boolean) -> Unit,
    onStickDelta: (Float, Float) -> Unit,
    onButton: (TouchControlKind, Boolean) -> Unit,
    onKeyButton: (Int, Boolean) -> Unit,
    modifier: Modifier = Modifier,
) {
    BoxWithConstraints(modifier = modifier.fillMaxSize()) {
        val maxWidthPx = constraints.maxWidth
        val maxHeightPx = constraints.maxHeight
        layout.controls.forEach { control ->
            key(control.id) {
                TouchControlView(
                    control = control,
                    maxWidthPx = maxWidthPx,
                    maxHeightPx = maxHeightPx,
                    selected = false,
                    onStickActive = onStickActive,
                    onStickDelta = onStickDelta,
                    onButton = onButton,
                    onKeyButton = onKeyButton,
                    onDragTo = null,
                    onTapSelect = null,
                )
            }
        }
    }
}

/**
 * Layout editor overlay (plan §7.6): drag controls to position,
 * tap one to select, then cycle its kind, scale it, or delete it.
 * Save persists through the caller's profile write.
 */
@Composable
fun TouchControlsEditor(
    initial: TouchLayout,
    onSave: (TouchLayout) -> Unit,
    onClose: () -> Unit,
) {
    // Keyed by initial: a profile reload (or a different game mounted
    // into a still-composed editor) must not keep stale controls.
    var controls by remember(initial) { mutableStateOf(initial.controls) }
    var selectedId by remember { mutableStateOf<String?>(null) }
    val selected = controls.firstOrNull { it.id == selectedId }
    val selectedNow by rememberUpdatedState(selected)

    BoxWithConstraints(
        modifier = Modifier
            .fillMaxSize()
            // Pinch-to-scale (§7.6): two-finger distance ratio drives
            // the selected control's scale. Observed at the root so
            // it composes with per-control drag detectors.
            .pointerInput(selectedId) {
                awaitPointerEventScope {
                    var initialDist = 0f
                    var baseScale = 1f
                    while (true) {
                        val event = awaitPointerEvent()
                        val pressed = event.changes.filter { it.pressed }
                        val current = selectedNow
                        if (pressed.size == 2 && current != null) {
                            val dist = (pressed[0].position - pressed[1].position)
                                .getDistance()
                            if (initialDist == 0f) {
                                initialDist = dist
                                baseScale = current.scale
                            } else if (dist > 0f) {
                                val newScale = (baseScale * dist / initialDist)
                                    .coerceIn(0.6f, 1.6f)
                                controls = controls.map {
                                    if (it.id == current.id) it.copy(scale = newScale).clamped()
                                    else it
                                }
                            }
                        } else {
                            initialDist = 0f
                        }
                    }
                }
            },
    ) {
        val maxWidthPx = constraints.maxWidth
        val maxHeightPx = constraints.maxHeight
        controls.forEach { control ->
            key(control.id) {
                TouchControlView(
                    control = control,
                    maxWidthPx = maxWidthPx,
                    maxHeightPx = maxHeightPx,
                    selected = control.id == selectedId,
                    onStickActive = {},
                    onStickDelta = { _, _ -> },
                    onButton = { _, _ -> },
                    onKeyButton = { _, _ -> },
                    onDragTo = { fx, fy ->
                        controls = controls.map {
                            if (it.id == control.id) it.copy(x = fx, y = fy).clamped() else it
                        }
                    },
                    onTapSelect = { selectedId = control.id },
                )
            }
        }

        Surface(
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .fillMaxWidth(),
        ) {
            // Scrollable panel (touch-audit): on short landscape
            // heights the fixed panel covered the drag area and its
            // selected-control row overflowed off-screen.
            Column(
                modifier = Modifier
                    .padding(Dimens.screenPadding)
                    .heightIn(max = 220.dp)
                    .verticalScroll(androidx.compose.foundation.rememberScrollState()),
            ) {
                Row(horizontalArrangement = androidx.compose.foundation.layout.Arrangement.spacedBy(Dimens.spacingSm)) {
                    Button(onClick = {
                        controls = controls + TouchControl(
                            kind = TouchControlKind.STICK, x = 0.5f, y = 0.8f,
                        )
                    }) { Text(stringResource(R.string.play_stick)) }
                    Button(onClick = {
                        controls = controls + TouchControl(
                            kind = TouchControlKind.LEFT_CLICK, x = 0.8f, y = 0.8f,
                        )
                    }) { Text(stringResource(R.string.play_left)) }
                    Button(onClick = {
                        controls = controls + TouchControl(
                            kind = TouchControlKind.RIGHT_CLICK, x = 0.8f, y = 0.6f,
                        )
                    }) { Text(stringResource(R.string.play_right)) }
                    Button(onClick = {
                        controls = controls + TouchControl(
                            kind = TouchControlKind.KEY, x = 0.65f, y = 0.8f,
                        )
                    }) { Text(stringResource(R.string.play_key)) }
                }
                if (selected != null) {
                    Row(
                        modifier = Modifier.padding(top = Dimens.spacingSm),
                        horizontalArrangement = androidx.compose.foundation.layout.Arrangement.spacedBy(Dimens.spacingSm),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Button(
                            onClick = {
                                val next = TouchControlKind.entries[
                                    (selected.kind.ordinal + 1) % TouchControlKind.entries.size
                                ]
                                controls = controls.map {
                                    if (it.id == selected.id) it.copy(kind = next) else it
                                }
                            },
                        ) { Text(stringResource(R.string.play_kind_line, selected.kind.name)) }
                        if (selected.kind == TouchControlKind.KEY) {
                            // Key picker (§7.6): cycle PC scan codes.
                            val presetKeys = listOf(
                                0x1C to "Enter", 0x01 to "Esc", 0x39 to "Space",
                                0x0E to "Backspace", 0x0F to "Tab",
                                0x48 to "Up", 0x50 to "Down",
                                0x4B to "Left", 0x4D to "Right",
                            )
                            val currentKey = presetKeys.firstOrNull {
                                it.first == selected.scanCode
                            } ?: (selected.scanCode to "0x%02X".format(selected.scanCode))
                            Button(onClick = {
                                val index = presetKeys.indexOfFirst {
                                    it.first == selected.scanCode
                                }
                                val next = presetKeys[(index + 1).mod(presetKeys.size)]
                                controls = controls.map {
                                    if (it.id == selected.id) {
                                        it.copy(scanCode = next.first)
                                    } else {
                                        it
                                    }
                                }
                            }) { Text(stringResource(R.string.play_key_line, currentKey.second)) }
                        }
                        // Value derived from the control itself
                        // (touch-audit): a remember(selected.id) copy
                        // went stale when pinch-to-scale changed the
                        // scale behind the slider's back.
                        Slider(
                            value = selected.scale,
                            onValueChange = { newScale ->
                                controls = controls.map {
                                    if (it.id == selected.id) it.copy(scale = newScale) else it
                                }
                            },
                            valueRange = 0.6f..1.6f,
                            modifier = Modifier.weight(1f),
                        )
                        TextButton(
                            onClick = {
                                controls = controls.filter { it.id != selected.id }
                                selectedId = null
                            },
                        ) { Text(stringResource(R.string.play_delete)) }
                    }
                }
                Row(
                    modifier = Modifier.padding(top = Dimens.spacingSm),
                    horizontalArrangement = androidx.compose.foundation.layout.Arrangement.spacedBy(Dimens.spacingSm),
                ) {
                    Button(onClick = { onSave(TouchLayout(controls)) }) { Text(stringResource(R.string.play_save_layout)) }
                    TextButton(onClick = onClose) { Text(stringResource(R.string.browse_cancel)) }
                }
            }
        }
    }
}

@Composable
private fun TouchControlView(
    control: TouchControl,
    maxWidthPx: Int,
    maxHeightPx: Int,
    selected: Boolean,
    onStickActive: (Boolean) -> Unit,
    onStickDelta: (Float, Float) -> Unit,
    onButton: (TouchControlKind, Boolean) -> Unit,
    onKeyButton: (Int, Boolean) -> Unit,
    onDragTo: ((Float, Float) -> Unit)?,
    onTapSelect: (() -> Unit)?,
) {
    val latestControl by rememberUpdatedState(control)
    // Stick-up safety (touch-audit): if this control leaves the
    // composition mid-drag (menu opens, mode switches, editor
    // opens), detectDragGestures' cancel may never run — without
    // this the guest mouse button stayed down forever.
    val latestOnStickActive by rememberUpdatedState(onStickActive)
    var stickDown by remember(control.id) { mutableStateOf(false) }
    androidx.compose.runtime.DisposableEffect(control.id) {
        onDispose {
            if (stickDown) latestOnStickActive(false)
        }
    }
    val sizeDp = 64.dp * control.scale
    val offsetX = with(androidx.compose.ui.platform.LocalDensity.current) {
        (maxWidthPx * control.x).toDp()
    }
    val offsetY = with(androidx.compose.ui.platform.LocalDensity.current) {
        (maxHeightPx * control.y).toDp()
    }
    val shape = androidx.compose.foundation.shape.CircleShape
    Box(
        modifier = Modifier
            .offset(offsetX - sizeDp / 2, offsetY - sizeDp / 2)
            .size(sizeDp),
    ) {
        Surface(
            shape = shape,
            color = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.55f),
            modifier = Modifier
                .fillMaxSize()
                .then(
                    if (selected) {
                        Modifier.border(2.dp, MaterialTheme.colorScheme.primary, shape)
                    } else {
                        Modifier
                    },
                )
                // Keys include scanCode + bounds (touch-audit): the
                // gesture lambda captures both; without them a
                // remapped key or a resize kept dispatching with the
                // stale captured values prompting wrong-key input.
                .pointerInput(control.id, control.kind, control.scanCode, onDragTo != null, maxWidthPx, maxHeightPx) {
                    if (onDragTo != null) {
                        // Editor (§7.6): one-finger drag repositions
                        // (pinch-to-scale is observed at the editor
                        // root). Base values are captured at drag
                        // start from the latest control so
                        // recomposition mid-gesture doesn't lose the
                        // accumulated position.
                        var baseX by androidx.compose.runtime.mutableFloatStateOf(control.x)
                        var baseY by androidx.compose.runtime.mutableFloatStateOf(control.y)
                        detectDragGestures(
                            onDragStart = {
                                onTapSelect?.invoke()
                                baseX = latestControl.x
                                baseY = latestControl.y
                            },
                            onDrag = { change, dragAmount ->
                                baseX = (baseX + dragAmount.x / maxWidthPx.toFloat())
                                    .coerceIn(0f, 1f)
                                baseY = (baseY + dragAmount.y / maxHeightPx.toFloat())
                                    .coerceIn(0f, 1f)
                                onDragTo(baseX, baseY)
                                change.consume()
                            },
                        )
                    } else if (onTapSelect != null) {
                        detectTapGestures(onTap = { onTapSelect.invoke() })
                    } else {
                        when (control.kind) {
                            TouchControlKind.STICK -> detectDragGestures(
                                onDragStart = {
                                    stickDown = true
                                    onStickActive(true)
                                },
                                onDragEnd = {
                                    stickDown = false
                                    onStickActive(false)
                                },
                                onDragCancel = {
                                    stickDown = false
                                    onStickActive(false)
                                },
                                onDrag = { change, dragAmount ->
                                    onStickDelta(dragAmount.x, dragAmount.y)
                                    change.consume()
                                },
                            )
                            // detectTapGestures has no onRelease/onCancel
                            // in this version: hold the press scope open
                            // with tryAwaitRelease and send "up" after.
                            TouchControlKind.LEFT_CLICK, TouchControlKind.RIGHT_CLICK ->
                                detectTapGestures(
                                    onPress = {
                                        onButton(control.kind, true)
                                        try {
                                            tryAwaitRelease()
                                        } finally {
                                            onButton(control.kind, false)
                                        }
                                    },
                                )
                            TouchControlKind.KEY -> detectTapGestures(
                                onPress = {
                                    onKeyButton(control.scanCode, true)
                                    try {
                                        tryAwaitRelease()
                                    } finally {
                                        onKeyButton(control.scanCode, false)
                                    }
                                },
                            )
                        }
                    }
                },
        ) {
            Box(contentAlignment = Alignment.Center) {
                Text(
                    text = when (control.kind) {
                        TouchControlKind.STICK -> "◉"
                        TouchControlKind.LEFT_CLICK -> "L"
                        TouchControlKind.RIGHT_CLICK -> "R"
                        TouchControlKind.KEY -> "KEY"
                    },
                    style = MaterialTheme.typography.titleMedium,
                )
            }
        }
    }
}

