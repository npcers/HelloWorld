package com.fsc.android

import android.annotation.SuppressLint
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Color
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Gravity
import android.view.View
import android.webkit.CookieManager
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import org.json.JSONArray
import org.json.JSONObject

/**
 * 通用第三方网页登录/滑块验证页：由插件返回的 WebviewRequest 驱动。
 * - 桌面 Chrome UA + 宽视口：避免夸克/天翼等移动 UA 被重定向到下载页或「页面不存在」；
 * - 支持 init_script / cookies_in / success_url_prefix / cancel_url_prefix /
 *   success_cookie_names / extract_cookies / success_on_cookie_change；
 * - Cookie 采集覆盖多个常见子域（accounts./pc./pan./cloud./m./open. 等），登录成功后立即回传并关闭；
 * - 顶部显示当前 URL 与「取消」按钮；加载失败显示错误页可点击重试；非 http(s) 链接（intent:// 等）交给系统应用打开。
 */
class WebLoginActivity : AppCompatActivity() {
    private lateinit var web: WebView
    private lateinit var urlView: TextView
    private lateinit var errorView: TextView
    private var request: JSONObject? = null
    private var done = false
    private var startedAt = 0L
    private var baseline: Map<String, String>? = null
    private var lastUrl = ""
    private val handler = Handler(Looper.getMainLooper())
    private val poll = object : Runnable {
        override fun run() {
            if (done) return
            checkSuccess()
            handler.postDelayed(this, 650)
        }
    }

    @SuppressLint("SetJavaScriptEnabled")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val raw = intent.getStringExtra("request")
        val req = try {
            JSONObject(raw ?: "{}")
        } catch (e: Exception) {
            JSONObject()
        }
        request = req
        startedAt = SystemClock.elapsedRealtime()
        web = WebView(this)
        val settings = web.settings
        settings.javaScriptEnabled = true
        settings.domStorageEnabled = true
        settings.javaScriptCanOpenWindowsAutomatically = true
        settings.loadWithOverviewMode = true
        settings.useWideViewPort = true
        // 登录页不需要访问本地文件/ContentProvider，收窄攻击面。
        settings.allowFileAccess = false
        settings.allowContentAccess = false
        @Suppress("DEPRECATION")
        settings.allowFileAccessFromFileURLs = false
        @Suppress("DEPRECATION")
        settings.allowUniversalAccessFromFileURLs = false
        // 桌面 UA：夸克/天翼的网页登录页在移动 UA 下会跳下载页或报页面不存在。
        settings.userAgentString = DESKTOP_UA
        CookieManager.getInstance().setAcceptCookie(true)
        CookieManager.getInstance().setAcceptThirdPartyCookies(web, true)

        val root = FrameLayout(this)
        root.addView(web, FrameLayout.LayoutParams(-1, -1))

        val top = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setBackgroundColor(Color.parseColor("#CC0B0E1C"))
            setPadding(24, 28, 16, 12)
        }
        urlView = TextView(this).apply {
            setTextColor(Color.parseColor("#97A3C2"))
            textSize = 11f
            maxLines = 1
            ellipsize = android.text.TextUtils.TruncateAt.MIDDLE
        }
        val cancelBtn = TextView(this).apply {
            text = "取消"
            setTextColor(Color.parseColor("#FF2BD6"))
            textSize = 13f
            setPadding(28, 12, 12, 12)
            setOnClickListener { finishOutcome(true, web.url ?: lastUrl) }
        }
        top.addView(urlView, LinearLayout.LayoutParams(0, -2, 1f))
        top.addView(cancelBtn)
        root.addView(top, FrameLayout.LayoutParams(-1, -2, Gravity.TOP))

        errorView = TextView(this).apply {
            setTextColor(Color.parseColor("#FF2BD6"))
            textSize = 14f
            gravity = Gravity.CENTER
            setBackgroundColor(Color.parseColor("#E606070D"))
            setPadding(48, 48, 48, 48)
            visibility = View.GONE
            setOnClickListener {
                visibility = View.GONE
                if (lastUrl.isNotEmpty()) web.loadUrl(lastUrl)
            }
        }
        root.addView(errorView, FrameLayout.LayoutParams(-1, -1))
        setContentView(root)

        val cookiesIn = req.optJSONArray("cookies_in") ?: JSONArray()
        for (i in 0 until cookiesIn.length()) {
            val c = cookiesIn.optJSONObject(i) ?: continue
            val name = c.optString("name")
            val value = c.optString("value")
            val domain = c.optString("domain").trim().trimStart('.')
            if (name.isNotEmpty() && domain.isNotEmpty()) {
                CookieManager.getInstance().setCookie("https://$domain/", "$name=$value; Domain=.$domain; Path=/")
            }
        }
        val initScript = req.optString("init_script")
        val successPrefix = req.optString("success_url_prefix")
        val cancelPrefix = req.optString("cancel_url_prefix")

        web.webViewClient = object : WebViewClient() {
            override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
                return intercept(request.url.toString())
            }

            override fun shouldOverrideUrlLoading(view: WebView, url: String): Boolean {
                return intercept(url)
            }

            override fun onPageStarted(view: WebView?, url: String?, favicon: Bitmap?) {
                super.onPageStarted(view, url, favicon)
                lastUrl = url ?: lastUrl
                urlView.text = if (lastUrl.isEmpty()) "正在加载…" else "加载中：$lastUrl"
                errorView.visibility = View.GONE
                if (view != null && initScript.isNotEmpty()) view.evaluateJavascript(initScript, null)
            }

            override fun onPageFinished(view: WebView?, url: String?) {
                super.onPageFinished(view, url)
                lastUrl = url ?: lastUrl
                urlView.text = lastUrl
                if (view != null && initScript.isNotEmpty()) view.evaluateJavascript(initScript, null)
                // 页面加载完成时采样 Cookie 基线（而非固定 2.2s），再开始监听滑块/验证带来的 Cookie 变化。
                if (baseline == null) baseline = mergedCookies()
                checkSuccess()
            }

            override fun onReceivedError(view: WebView?, request: WebResourceRequest?, error: WebResourceError?) {
                super.onReceivedError(view, request, error)
                if (request?.isForMainFrame != true) return
                errorView.text = "页面加载失败：${error?.description ?: "网络错误"}\n点击此处重试"
                errorView.visibility = View.VISIBLE
            }

            private fun intercept(url: String): Boolean {
                if (cancelPrefix.isNotEmpty() && url.startsWith(cancelPrefix)) {
                    finishOutcome(cancelled = true, url = url)
                    return true
                }
                if (successPrefix.isNotEmpty() && url.startsWith(successPrefix)) {
                    finishOutcome(cancelled = false, url = url)
                    return true
                }
                val scheme = runCatching { Uri.parse(url).scheme?.lowercase() }.getOrNull() ?: ""
                if (scheme.isNotEmpty() && scheme != "http" && scheme != "https" && scheme != "about" && scheme != "javascript") {
                    openExternal(url)
                    return true
                }
                return false
            }
        }
        val loginUrl = req.optString("url")
        if (loginUrl.isNotEmpty()) {
            web.loadUrl(loginUrl)
        } else {
            finishOutcome(true, "")
            return
        }
        handler.postDelayed(poll, 650)
    }

    /** APP 内授权深链（fsc://auth?url=...）：命中成功/取消前缀则结束登录，否则当作 http(s) 地址继续加载。 */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        val raw = intent.dataString ?: return
        val req = request ?: return
        val parsed = Uri.parse(raw)
        val target = parsed.getQueryParameter("url") ?: raw
        val successPrefix = req.optString("success_url_prefix")
        val cancelPrefix = req.optString("cancel_url_prefix")
        if (cancelPrefix.isNotEmpty() && target.startsWith(cancelPrefix)) {
            finishOutcome(cancelled = true, url = target)
            return
        }
        if (successPrefix.isNotEmpty() && target.startsWith(successPrefix)) {
            finishOutcome(cancelled = false, url = target)
            return
        }
        if (target.startsWith("http://") || target.startsWith("https://")) {
            web.loadUrl(target)
        }
    }

    /** 非 http(s) 链接（intent://、alipays://、weixin:// 等）交给系统应用；失败时回退浏览器地址。 */
    private fun openExternal(url: String) {
        runCatching {
            val intent = if (url.startsWith("intent://")) {
                Intent.parseUri(url, Intent.URI_INTENT_SCHEME).apply {
                    val fallback = getStringExtra("browser_fallback_url")
                    if (fallback != null) putExtra("fsc_fallback", fallback)
                }
            } else {
                Intent(Intent.ACTION_VIEW, Uri.parse(url))
            }
            startActivity(intent)
        }.onFailure {
            runCatching {
                if (url.startsWith("intent://")) {
                    val fallback = Intent.parseUri(url, Intent.URI_INTENT_SCHEME)
                        .getStringExtra("browser_fallback_url")
                    if (!fallback.isNullOrEmpty()) startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(fallback)))
                }
            }
        }
    }

    private fun cookieMap(url: String): Map<String, String> {
        val raw = CookieManager.getInstance().getCookie(url) ?: return emptyMap()
        val out = LinkedHashMap<String, String>()
        for (pair in raw.split(';')) {
            val idx = pair.indexOf('=')
            if (idx <= 0) continue
            val name = pair.substring(0, idx).trim()
            val value = pair.substring(idx + 1).trim()
            if (name.isNotEmpty() && value.isNotEmpty()) out[name] = value
        }
        return out
    }

    /** 候选 URL：当前页、初始页 + 抽取域的常见子域（Cookie 常挂在其它子域）。 */
    private fun candidateUrls(): List<String> {
        val req = request ?: return emptyList()
        val urls = LinkedHashSet<String>()
        val current = web.url
        if (!current.isNullOrEmpty()) urls.add(current)
        val reqUrl = req.optString("url")
        if (reqUrl.isNotEmpty()) urls.add(reqUrl)
        val domains = LinkedHashSet<String>()
        val hosts = ArrayList<String>()
        for (u in listOf(current ?: "", reqUrl)) {
            val h = runCatching { Uri.parse(u).host }.getOrNull()
            if (!h.isNullOrEmpty()) hosts.add(h)
        }
        val extract = req.optJSONObject("extract_cookies")
        if (extract != null) {
            val arr = extract.optJSONArray("domains") ?: JSONArray()
            for (i in 0 until arr.length()) {
                val d = arr.optString(i).trim().trimStart('.')
                if (d.isNotEmpty()) domains.add(d)
            }
        }
        for (h in hosts) {
            val parts = h.split('.')
            if (parts.size >= 2) domains.add(parts.takeLast(2).joinToString("."))
        }
        val subs = listOf("", "www.", "accounts.", "pc.", "pan.", "cloud.", "m.", "open.", "passport.", "login.", "openapi.", "passport2.")
        for (d in domains) {
            if (d.isEmpty() || !d.contains('.')) continue
            for (sub in subs) urls.add("https://$sub$d/")
        }
        return urls.toList()
    }

    private fun mergedCookies(): Map<String, String> {
        val merged = LinkedHashMap<String, String>()
        for (u in candidateUrls()) merged.putAll(cookieMap(u))
        return merged
    }

    private fun checkSuccess() {
        val req = request ?: return
        if (done) return
        val url = web.url ?: req.optString("url")

        // ① 指定 Cookie 全部出现即成功（蓝奏/夸克等）
        val names = req.optJSONArray("success_cookie_names")
        if (names != null && names.length() > 0) {
            val merged = mergedCookies()
            var all = true
            for (i in 0 until names.length()) {
                val n = names.optString(i)
                if (n.isEmpty() || !merged.containsKey(n)) {
                    all = false
                    break
                }
            }
            if (all) {
                finishOutcome(cancelled = false, url = url)
                return
            }
        }

        // ② 滑块/人机验证：与页面加载完成后的基线相比出现新增或值变化的 Cookie 即通过。
        if (req.optBoolean("success_on_cookie_change")) {
            val now = mergedCookies()
            val base = baseline
            if (base == null) {
                // 页面长时间未触发 onPageFinished 时的兜底基线。
                if (SystemClock.elapsedRealtime() - startedAt >= 2200L) baseline = now
            } else {
                val changed = now.any { (k, v) -> base[k] != v }
                if (changed) finishOutcome(cancelled = false, url = url)
            }
        }
    }

    private fun finishOutcome(cancelled: Boolean, url: String) {
        if (done) return
        done = true
        handler.removeCallbacksAndMessages(null)
        val req = request ?: JSONObject()
        val cookies = JSONArray()
        val extract = req.optJSONObject("extract_cookies")
        val names = HashSet<String>()
        if (extract != null) {
            val n = extract.optJSONArray("names")
            if (n != null) for (i in 0 until n.length()) names.add(n.optString(i))
        }
        val merged = LinkedHashMap<String, String>()
        merged.putAll(mergedCookies())
        if (url.isNotEmpty()) merged.putAll(cookieMap(url))
        val seen = HashSet<String>()
        for ((name, value) in merged) {
            if (names.isNotEmpty() && !names.contains(name)) continue
            val key = name + "|" + value
            if (!seen.add(key)) continue
            cookies.put(JSONObject().put("name", name).put("value", value).put("domain", ""))
        }
        val outcome = JSONObject()
            .put("cancelled", cancelled)
            .put("url", url)
            .put("cookies", cookies)
        setResult(RESULT_OK, Intent().putExtra("outcome", outcome.toString()))
        finish()
    }

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() {
        if (!done) finishOutcome(true, web.url ?: "")
        super.onBackPressed()
    }

    override fun onDestroy() {
        handler.removeCallbacksAndMessages(null)
        super.onDestroy()
    }

    companion object {
        private const val DESKTOP_UA =
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36"
    }
}
