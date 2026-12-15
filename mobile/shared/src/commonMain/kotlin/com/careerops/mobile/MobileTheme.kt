package com.careerops.mobile

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

private val CareerOpsColors = darkColorScheme(
    primary = Color(0xFF67E6C1),
    onPrimary = Color(0xFF06251F),
    secondary = Color(0xFFB5C4D8),
    background = Color(0xFF0A1020),
    onBackground = Color(0xFFEAF0F8),
    surface = Color(0xFF111A2B),
    onSurface = Color(0xFFEAF0F8),
    surfaceVariant = Color(0xFF1A2537),
    onSurfaceVariant = Color(0xFFB1BED1),
    error = Color(0xFFFFB4AB),
)

@Composable
internal fun CareerOpsTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = CareerOpsColors,
        content = content,
    )
}
