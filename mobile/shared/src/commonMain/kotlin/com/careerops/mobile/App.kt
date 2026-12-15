package com.careerops.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.careerops.mobile.resources.Res
import com.careerops.mobile.resources.connect_button
import com.careerops.mobile.resources.connected_to
import com.careerops.mobile.resources.connection_description
import com.careerops.mobile.resources.connection_disclaimer
import com.careerops.mobile.resources.connection_eyebrow
import com.careerops.mobile.resources.connection_title
import com.careerops.mobile.resources.disconnect_button
import com.careerops.mobile.resources.loading_workspace
import com.careerops.mobile.resources.refresh_button
import com.careerops.mobile.resources.retry_button
import com.careerops.mobile.resources.security_confirmation
import com.careerops.mobile.resources.security_description
import com.careerops.mobile.resources.security_title
import com.careerops.mobile.resources.server_address_invalid
import com.careerops.mobile.resources.server_address_label
import com.careerops.mobile.resources.server_address_placeholder
import com.careerops.mobile.resources.server_section_title
import com.careerops.mobile.resources.workspace_title
import com.careerops.mobile.resources.workspace_unavailable_description
import com.careerops.mobile.resources.workspace_unavailable_title
import org.jetbrains.compose.resources.stringResource

/**
 * Mobile entry point. The connected server remains responsible for all Career Ops data
 * and workflows; this app only owns the short-lived connection session and browser shell.
 */
@Composable
fun App() {
    CareerOpsTheme {
        var connectedAddress by remember { mutableStateOf<ServerAddress?>(null) }

        if (connectedAddress == null) {
            ConnectionScreen(onConnect = { connectedAddress = it })
        } else {
            WorkspaceScreen(
                address = connectedAddress!!,
                onDisconnect = { connectedAddress = null },
            )
        }
    }
}

@Composable
private fun ConnectionScreen(onConnect: (ServerAddress) -> Unit) {
    var addressInput by remember { mutableStateOf("") }
    var confirmedOrigin by remember { mutableStateOf<String?>(null) }
    val serverAddress = remember(addressInput) { parseServerAddress(addressInput) }
    val accessConfirmed = serverAddress?.origin != null && confirmedOrigin == serverAddress.origin

    Scaffold(
        contentWindowInsets = WindowInsets.safeDrawing,
        containerColor = MaterialTheme.colorScheme.background,
    ) { insets ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .padding(insets)
                .padding(horizontal = 24.dp, vertical = 28.dp),
            verticalArrangement = Arrangement.spacedBy(24.dp),
        ) {
            Column(verticalArrangement = Arrangement.spacedBy(14.dp)) {
                Surface(
                    modifier = Modifier.size(52.dp),
                    shape = MaterialTheme.shapes.large,
                    color = MaterialTheme.colorScheme.primary,
                ) {
                    Box(contentAlignment = Alignment.Center) {
                        Text(
                            text = "CO",
                            color = MaterialTheme.colorScheme.onPrimary,
                            fontWeight = FontWeight.Black,
                            letterSpacing = 1.sp,
                        )
                    }
                }
                Text(
                    text = stringResource(Res.string.connection_eyebrow),
                    color = MaterialTheme.colorScheme.primary,
                    fontSize = 12.sp,
                    fontWeight = FontWeight.Bold,
                    letterSpacing = 1.4.sp,
                )
                Text(
                    text = stringResource(Res.string.connection_title),
                    style = MaterialTheme.typography.headlineMedium,
                    fontWeight = FontWeight.Bold,
                )
                Text(
                    text = stringResource(Res.string.connection_description),
                    style = MaterialTheme.typography.bodyLarge,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            Card(
                modifier = Modifier.fillMaxWidth(),
                colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface),
            ) {
                Column(
                    modifier = Modifier.padding(20.dp),
                    verticalArrangement = Arrangement.spacedBy(16.dp),
                ) {
                    Text(
                        text = stringResource(Res.string.server_section_title),
                        style = MaterialTheme.typography.titleMedium,
                        fontWeight = FontWeight.SemiBold,
                    )
                    OutlinedTextField(
                        value = addressInput,
                        onValueChange = {
                            addressInput = it
                            confirmedOrigin = null
                        },
                        modifier = Modifier.fillMaxWidth(),
                        label = { Text(stringResource(Res.string.server_address_label)) },
                        placeholder = { Text(stringResource(Res.string.server_address_placeholder)) },
                        singleLine = true,
                        isError = addressInput.isNotBlank() && serverAddress == null,
                        keyboardOptions = KeyboardOptions(
                            keyboardType = KeyboardType.Uri,
                            imeAction = ImeAction.Go,
                        ),
                        keyboardActions = KeyboardActions(
                            onGo = { if (serverAddress != null && accessConfirmed) onConnect(serverAddress) },
                        ),
                        supportingText = if (addressInput.isNotBlank() && serverAddress == null) {
                            { Text(stringResource(Res.string.server_address_invalid)) }
                        } else {
                            null
                        },
                    )
                    SecurityNotice(
                        accessConfirmed = accessConfirmed,
                        enabled = serverAddress != null,
                        onConfirmationChanged = { checked ->
                            confirmedOrigin = if (checked) serverAddress?.origin else null
                        },
                    )
                    Button(
                        onClick = { serverAddress?.let(onConnect) },
                        modifier = Modifier.fillMaxWidth(),
                        enabled = serverAddress != null && accessConfirmed,
                    ) {
                        Text(stringResource(Res.string.connect_button))
                    }
                }
            }
        }
    }
}

@Composable
private fun SecurityNotice(
    accessConfirmed: Boolean,
    enabled: Boolean,
    onConfirmationChanged: (Boolean) -> Unit,
) {
    val confirmationDescription = stringResource(Res.string.security_confirmation)
    Card(
        modifier = Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceVariant),
    ) {
        Column(
            modifier = Modifier.padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Surface(
                    modifier = Modifier.size(34.dp),
                    shape = MaterialTheme.shapes.medium,
                    color = MaterialTheme.colorScheme.primary.copy(alpha = 0.14f),
                ) {
                    Box(contentAlignment = Alignment.Center) {
                        Text("◆", color = MaterialTheme.colorScheme.primary, fontSize = 15.sp)
                    }
                }
                Spacer(Modifier.width(10.dp))
                Text(
                    text = stringResource(Res.string.security_title),
                    style = MaterialTheme.typography.titleSmall,
                    fontWeight = FontWeight.SemiBold,
                )
            }
            Text(
                text = stringResource(Res.string.security_description),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .toggleable(
                        value = accessConfirmed,
                        role = Role.Checkbox,
                        enabled = enabled,
                        onValueChange = onConfirmationChanged,
                    )
                    .semantics { contentDescription = confirmationDescription },
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Checkbox(checked = accessConfirmed, onCheckedChange = null, enabled = enabled)
                Spacer(Modifier.width(8.dp))
                Text(
                    text = stringResource(Res.string.security_confirmation),
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurface,
                )
            }
            Text(
                text = stringResource(Res.string.connection_disclaimer),
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
private fun WorkspaceScreen(
    address: ServerAddress,
    onDisconnect: () -> Unit,
) {
    var loadState by remember(address.baseUrl) { mutableStateOf(WebLoadState.Loading) }
    var reloadSignal by remember(address.baseUrl) { mutableIntStateOf(0) }

    Scaffold(
        contentWindowInsets = WindowInsets.safeDrawing,
        containerColor = MaterialTheme.colorScheme.background,
        topBar = {
            Column {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(60.dp)
                        .padding(horizontal = 16.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = stringResource(Res.string.workspace_title),
                            style = MaterialTheme.typography.titleMedium,
                            fontWeight = FontWeight.Bold,
                        )
                        Text(
                            text = stringResource(Res.string.connected_to, address.origin.removePrefix("https://")),
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    IconButton(onClick = { reloadSignal += 1 }) {
                        Text(
                            text = "↻",
                            modifier = Modifier.semantics {
                                contentDescription = stringResource(Res.string.refresh_button)
                            },
                            fontSize = 24.sp,
                            color = MaterialTheme.colorScheme.primary,
                        )
                    }
                    TextButton(onClick = onDisconnect) {
                        Text(stringResource(Res.string.disconnect_button))
                    }
                }
                HorizontalDivider(color = MaterialTheme.colorScheme.surfaceVariant)
                if (loadState == WebLoadState.Loading) {
                    LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                }
            }
        },
    ) { insets ->
        Box(
            modifier = Modifier
                .fillMaxSize()
                .padding(insets),
        ) {
            CareerOpsWebView(
                url = address.baseUrl,
                reloadSignal = reloadSignal,
                modifier = Modifier.fillMaxSize(),
                onLoadStateChanged = { loadState = it },
            )

            when (loadState) {
                WebLoadState.Loading -> LoadingOverlay()
                WebLoadState.Ready -> Unit
                WebLoadState.Failed -> UnavailableOverlay(onRetry = { reloadSignal += 1 })
            }
        }
    }
}

@Composable
private fun LoadingOverlay() {
    Surface(
        modifier = Modifier.fillMaxSize(),
        color = MaterialTheme.colorScheme.background,
    ) {
        Column(
            modifier = Modifier.fillMaxSize().padding(24.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center,
        ) {
            CircularProgressIndicator()
            Spacer(Modifier.height(16.dp))
            Text(
                text = stringResource(Res.string.loading_workspace),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
private fun UnavailableOverlay(onRetry: () -> Unit) {
    Surface(
        modifier = Modifier.fillMaxSize(),
        color = MaterialTheme.colorScheme.background,
    ) {
        Column(
            modifier = Modifier.fillMaxSize().padding(28.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center,
        ) {
            Text(
                text = "!",
                color = MaterialTheme.colorScheme.error,
                style = MaterialTheme.typography.headlineLarge,
                fontWeight = FontWeight.Bold,
            )
            Spacer(Modifier.height(12.dp))
            Text(
                text = stringResource(Res.string.workspace_unavailable_title),
                style = MaterialTheme.typography.titleLarge,
                fontWeight = FontWeight.Bold,
            )
            Spacer(Modifier.height(8.dp))
            Text(
                text = stringResource(Res.string.workspace_unavailable_description),
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.height(20.dp))
            Button(onClick = onRetry) {
                Text(stringResource(Res.string.retry_button))
            }
        }
    }
}
