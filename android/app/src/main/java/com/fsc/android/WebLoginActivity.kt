package com.fsc.android

import android.annotation.SuppressLint
import android.content.Intent
import android.graphics.Bitmap
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.webkit.CookieManager
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.appcompat.app.AppCompatActivity
import org.json.JSONArray
import org.json.JSONObject

/**
 * 通用第三方网页登录/滑块验证页：由插件返回的 WebviewRequest 驱动。
 * - 桌面 Chrome UA + 宽视口：避免夸克/天翼等移动 UA 被重定向到下载页或「页面不存在」；
 * - 支持 init_script / cookies_in / success_url_prefix / cancel_url_prefix /
 *   success_cookie_names / extract_cookies / success_on_cookie_change；
 * - Cookie 采集覆盖多个常见子域（accounts./pc./pan./cloud./m./open. 等），登录成功后立即回传并关闭。
 */
class WebLoginActivity : AppCompatActivity() {
    private lateinit var web: WebView
    private var request: JSONObject? = null
    private var done = false
    private var startedAt = 0L
    private var baseline: Map<String, String>? = null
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
        setContentView(web)
        val settings = web.settings
        settings.javaScriptEnabled = true
        settings.domStorageEnabled = true
        settings.javaScriptCanOpenWindowsAutomatically = true
        settings.loadWithOverviewMode = true
        settings.useWideViewPort = true
        // 桌面 UA：夸克/天翼的网页登录页在移动 UA 下会跳下载页或报页面不存在。
        settings.userAgentString = DESKTOP_UA
        CookieManager.getInstance().setAcceptCookie(true)
        CookieManager.getInstance().setAcceptThirdPartyCookies(web, true)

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
                if (view != null && initScript.isNotEmpty()) view.evaluateJavascript(initScript, null)
            }

            override fun onPageFinished(view: WebView?, url: String?) {
                super.onPageFinished(view, url)
                if (view != null && initScript.isNotEmpty()) view.evaluateJavascript(initScript, null)
                checkSuccess()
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

        // ② 滑块/人机验证：与开窗后基线相比出现新增或值变化的 Cookie 即通过（桌面端同款 2.2s 基线）
        if (req.optBoolean("success_on_cookie_change")) {
            if (SystemClock.elapsedRealtime() - startedAt >= 2200L) {
                val now = mergedCookies()
                val base = baseline
                if (base == null) {
                    baseline = now
                } else {
                    val changed = now.any { (k, v) -> base[k] != v }
                    if (changed) finishOutcome(cancelled = false, url = url)
                }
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
