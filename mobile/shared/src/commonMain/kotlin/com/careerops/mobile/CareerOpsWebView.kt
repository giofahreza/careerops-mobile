package com.careerops.mobile

import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier

internal enum class WebLoadState {
    Loading,
    Ready,
    Failed,
}

@Composable
internal expect fun CareerOpsWebView(
    url: String,
    reloadSignal: Int,
    modifier: Modifier,
    onLoadStateChanged: (WebLoadState) -> Unit,
)
