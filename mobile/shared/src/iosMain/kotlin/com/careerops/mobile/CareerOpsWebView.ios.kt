package com.careerops.mobile

import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.viewinterop.UIKitView
import platform.Foundation.NSURL
import platform.UIKit.UIApplication
import platform.WebKit.WKNavigation
import platform.WebKit.WKNavigationAction
import platform.WebKit.WKNavigationActionPolicy
import platform.WebKit.WKNavigationDelegateProtocol
import platform.WebKit.WKPreferences
import platform.WebKit.WKWebView
import platform.WebKit.WKWebViewConfiguration
import platform.WebKit.WKWebsiteDataStore
import platform.darwin.NSObject
import platform.Foundation.NSError
import kotlinx.cinterop.readValue

@Composable
internal actual fun CareerOpsWebView(
    url: String,
    reloadSignal: Int,
    modifier: Modifier,
    onLoadStateChanged: (WebLoadState) -> Unit,
) {
    val currentLoadCallback by rememberUpdatedState(onLoadStateChanged)
    val delegate = remember(url) {
        CareerOpsNavigationDelegate(url) { state -> currentLoadCallback(state) }
    }
    var currentUrl by remember { mutableStateOf(url) }
    var currentReloadSignal by remember { mutableStateOf(reloadSignal) }

    UIKitView(
        modifier = modifier,
        factory = {
            val configuration = WKWebViewConfiguration().apply {
                websiteDataStore = WKWebsiteDataStore.nonPersistentDataStore()
                preferences = WKPreferences().apply {
                    javaScriptCanOpenWindowsAutomatically = false
                }
            }
            WKWebView(frame = platform.CoreGraphics.CGRectZero.readValue(), configuration = configuration).apply {
                navigationDelegate = delegate
                allowsBackForwardNavigationGestures = true
                currentLoadCallback(WebLoadState.Loading)
                val nativeUrl = NSURL.URLWithString(url)
                if (nativeUrl == null) {
                    currentLoadCallback(WebLoadState.Failed)
                } else {
                    loadRequest(platform.Foundation.NSURLRequest.requestWithURL(nativeUrl))
                }
            }
        },
        update = { webView ->
            if (currentUrl != url) {
                currentUrl = url
                currentLoadCallback(WebLoadState.Loading)
                NSURL.URLWithString(url)?.let { webView.loadRequest(platform.Foundation.NSURLRequest.requestWithURL(it)) }
            } else if (currentReloadSignal != reloadSignal) {
                currentReloadSignal = reloadSignal
                currentLoadCallback(WebLoadState.Loading)
                webView.reload()
            }
        },
        onRelease = { webView ->
            webView.stopLoading()
            webView.navigationDelegate = null
            webView.uiDelegate = null
            webView.loadHTMLString("", baseURL = null)
        },
    )
}

private class CareerOpsNavigationDelegate(
    private val baseUrl: String,
    private val onStateChanged: (WebLoadState) -> Unit,
) : NSObject(), WKNavigationDelegateProtocol {
    override fun webView(webView: WKWebView, didStartProvisionalNavigation: WKNavigation?) {
        onStateChanged(WebLoadState.Loading)
    }

    override fun webView(webView: WKWebView, didFinishNavigation: WKNavigation?) {
        onStateChanged(WebLoadState.Ready)
    }

    override fun webView(webView: WKWebView, didFailProvisionalNavigation: WKNavigation?, withError: NSError) {
        onStateChanged(WebLoadState.Failed)
    }

    override fun webView(webView: WKWebView, didFailNavigation: WKNavigation?, withError: NSError) {
        onStateChanged(WebLoadState.Failed)
    }

    override fun webView(
        webView: WKWebView,
        decidePolicyForNavigationAction: WKNavigationAction,
        decisionHandler: (WKNavigationActionPolicy) -> Unit,
    ) {
        val navigation = decidePolicyForNavigationAction
        if (navigation.targetFrame?.mainFrame == false) {
            decisionHandler(WKNavigationActionPolicy.WKNavigationActionPolicyAllow)
            return
        }
        val target = navigation.request.URL?.absoluteString
        if (navigation.targetFrame == null && target != null && hasSameHttpsOrigin(baseUrl, target)) {
            decisionHandler(WKNavigationActionPolicy.WKNavigationActionPolicyCancel)
            webView.loadRequest(navigation.request)
            return
        }
        when {
            target == null -> decisionHandler(WKNavigationActionPolicy.WKNavigationActionPolicyCancel)
            hasSameHttpsOrigin(baseUrl, target) -> decisionHandler(WKNavigationActionPolicy.WKNavigationActionPolicyAllow)
            target.startsWith("https://", ignoreCase = true) -> {
                openExternalHttps(target)
                decisionHandler(WKNavigationActionPolicy.WKNavigationActionPolicyCancel)
            }
            else -> decisionHandler(WKNavigationActionPolicy.WKNavigationActionPolicyCancel)
        }
    }
}

private fun openExternalHttps(url: String) {
    if (!url.startsWith("https://", ignoreCase = true)) return
    val nativeUrl = NSURL.URLWithString(url) ?: return
    UIApplication.sharedApplication.openURL(nativeUrl)
}
