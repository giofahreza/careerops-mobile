package com.careerops.mobile

import android.app.DownloadManager
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Environment
import android.view.ViewGroup
import android.webkit.CookieManager
import android.webkit.DownloadListener
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import android.webkit.WebStorage
import android.webkit.WebSettings
import android.webkit.ValueCallback
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.viewinterop.AndroidView

@Composable
internal actual fun CareerOpsWebView(
    url: String,
    reloadSignal: Int,
    modifier: Modifier,
    onLoadStateChanged: (WebLoadState) -> Unit,
) {
    val context = LocalContext.current
    val currentLoadCallback by rememberUpdatedState(onLoadStateChanged)
    var webView by remember { mutableStateOf<WebView?>(null) }
    var currentUrl by remember { mutableStateOf(url) }
    var currentReloadSignal by remember { mutableIntStateOf(reloadSignal) }
    var pendingFileChooser by remember { mutableStateOf<ValueCallback<Array<Uri>>?>(null) }

    val singleFilePicker = rememberLauncherForActivityResult(ActivityResultContracts.GetContent()) { uri ->
        pendingFileChooser?.onReceiveValue(uri?.let { arrayOf(it) })
        pendingFileChooser = null
    }
    val multipleFilePicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        pendingFileChooser?.onReceiveValue(uris.takeIf { it.isNotEmpty() }?.toTypedArray())
        pendingFileChooser = null
    }

    BackHandler(enabled = webView?.canGoBack() == true) {
        webView?.goBack()
    }

    AndroidView(
        modifier = modifier,
        factory = { viewContext ->
            WebView(viewContext).apply {
                layoutParams = ViewGroup.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.MATCH_PARENT,
                )
                setBackgroundColor(android.graphics.Color.TRANSPARENT)
                overScrollMode = WebView.OVER_SCROLL_NEVER

                settings.apply {
                    javaScriptEnabled = true
                    domStorageEnabled = true
                    databaseEnabled = false
                    allowFileAccess = false
                    allowContentAccess = false
                    allowFileAccessFromFileURLs = false
                    allowUniversalAccessFromFileURLs = false
                    mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
                    cacheMode = WebSettings.LOAD_NO_CACHE
                    setSupportMultipleWindows(false)
                    javaScriptCanOpenWindowsAutomatically = false
                    safeBrowsingEnabled = true
                }

                CookieManager.getInstance().setAcceptCookie(true)
                CookieManager.getInstance().setAcceptThirdPartyCookies(this, false)

                webViewClient = object : WebViewClient() {
                    override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
                        if (!request.isForMainFrame) return false
                        val target = request.url.toString()
                        if (hasSameHttpsOrigin(url, target)) {
                            if (isPdfNavigation(request.url)) {
                                openExternalHttps(view.context, request.url)
                                return true
                            }
                            return false
                        }

                        if (request.url.scheme.equals("https", ignoreCase = true)) {
                            openExternalHttps(view.context, request.url)
                        }
                        return true
                    }

                    override fun onPageStarted(view: WebView, pageUrl: String?, favicon: android.graphics.Bitmap?) {
                        currentLoadCallback(WebLoadState.Loading)
                    }

                    override fun onPageFinished(view: WebView, pageUrl: String?) {
                        currentLoadCallback(WebLoadState.Ready)
                    }

                    override fun onReceivedError(
                        view: WebView,
                        request: WebResourceRequest,
                        error: android.webkit.WebResourceError,
                    ) {
                        if (request.isForMainFrame) currentLoadCallback(WebLoadState.Failed)
                    }
                }

                webChromeClient = object : WebChromeClient() {
                    override fun onShowFileChooser(
                        view: WebView,
                        filePathCallback: ValueCallback<Array<Uri>>,
                        fileChooserParams: FileChooserParams,
                    ): Boolean {
                        pendingFileChooser?.onReceiveValue(null)
                        pendingFileChooser = filePathCallback
                        val acceptTypes = fileChooserParams.acceptTypes
                            .filter { it.isNotBlank() && '/' in it }
                            .toTypedArray()
                            .ifEmpty { arrayOf("*/*") }
                        runCatching {
                            if (fileChooserParams.mode == WebChromeClient.FileChooserParams.MODE_OPEN_MULTIPLE) {
                                multipleFilePicker.launch(acceptTypes)
                            } else {
                                val contentType = acceptTypes.singleOrNull() ?: "*/*"
                                singleFilePicker.launch(contentType)
                            }
                        }.onFailure {
                            pendingFileChooser?.onReceiveValue(null)
                            pendingFileChooser = null
                        }
                        return true
                    }
                }

                setDownloadListener(
                    DownloadListener { downloadUrl, userAgent, _, mimeType, _ ->
                        downloadUrl?.let {
                            enqueueSameOriginDownload(
                                context = context,
                                url = it,
                                userAgent = userAgent,
                                mimeType = mimeType,
                                baseUrl = url,
                            )
                        }
                    },
                )

                webView = this
                loadUrl(url)
            }
        },
        update = { view ->
            if (currentUrl != url) {
                currentUrl = url
                view.loadUrl(url)
            } else if (currentReloadSignal != reloadSignal) {
                currentReloadSignal = reloadSignal
                view.reload()
            }
        },
        onRelease = { releasedView ->
            if (webView === releasedView) webView = null
            pendingFileChooser?.onReceiveValue(null)
            pendingFileChooser = null
            clearBrowserSession(releasedView)
        },
    )

    DisposableEffect(Unit) {
        onDispose {
            pendingFileChooser?.onReceiveValue(null)
            pendingFileChooser = null
        }
    }
}

private fun openExternalHttps(context: Context, uri: Uri) {
    if (!uri.scheme.equals("https", ignoreCase = true)) return
    val intent = Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE)
    if (context !is android.app.Activity) intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
    runCatching { context.startActivity(intent) }
}

private fun isPdfNavigation(uri: Uri): Boolean = when (uri.path) {
    "/api/cv-pdf", "/api/cover-pdf" -> true
    "/api/documents" -> uri.getQueryParameter("id") != null
    "/api/output" -> uri.getQueryParameter("path")?.endsWith(".pdf", ignoreCase = true) == true
    else -> uri.path?.endsWith(".pdf", ignoreCase = true) == true
}

private fun enqueueSameOriginDownload(
    context: Context,
    url: String,
    userAgent: String?,
    mimeType: String?,
    baseUrl: String,
) {
    if (!hasSameHttpsOrigin(baseUrl, url)) return
    val uri = runCatching { Uri.parse(url) }.getOrNull() ?: return
    if (!uri.scheme.equals("https", ignoreCase = true)) return

    val extension = when (mimeType?.substringBefore(';')?.lowercase()) {
        "application/pdf" -> ".pdf"
        "text/plain" -> ".txt"
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" -> ".docx"
        else -> ""
    }
    val request = DownloadManager.Request(uri)
        .setTitle("Career Ops document")
        .setDescription("Download from your Career Ops workspace")
        .setNotificationVisibility(DownloadManager.Request.VISIBILITY_VISIBLE_NOTIFY_COMPLETED)
        .setAllowedOverMetered(true)
        .setAllowedOverRoaming(false)
        .setDestinationInExternalFilesDir(
            context,
            Environment.DIRECTORY_DOWNLOADS,
            "career-ops-${System.currentTimeMillis()}$extension",
        )
    if (!mimeType.isNullOrBlank()) request.setMimeType(mimeType)
    if (!userAgent.isNullOrBlank()) request.addRequestHeader("User-Agent", userAgent)

    runCatching {
        val manager = context.getSystemService(Context.DOWNLOAD_SERVICE) as DownloadManager
        manager.enqueue(request)
    }
}

private fun clearBrowserSession(webView: WebView) {
    webView.stopLoading()
    webView.webChromeClient = null
    webView.webViewClient = WebViewClient()
    webView.clearHistory()
    webView.clearFormData()
    webView.clearCache(true)
    WebStorage.getInstance().deleteAllData()
    webView.removeAllViews()
    CookieManager.getInstance().removeAllCookies { webView.destroy() }
}
