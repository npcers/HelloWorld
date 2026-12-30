package com.fsc.android

import android.annotation.SuppressLint
import android.content.Intent
import android.graphics.Bitmap
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.webkit.CookieManager
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.appcompat.app.AppCompatActivity
import org.json.JSONArray
import org.json.JSONObject

/**
 * 通用第三方网页登录页：由插件返回的 WebviewRequest 驱动（url / init_script / cookies_in /
 * success_url_prefix / cancel_url_prefix / success_cookie_names / extract_cookies），
 * 完成后把 WebviewOutcome（cancelled / url / cookies）交回 Compose 侧继续 auth 状态机。
 */
class WebLoginActivity : AppCompatActivity() {
    private lateinit var web: WebView
    private var request: JSONObject? = null
    private var done = false
    private val handler = Handler(Looper.getMainLooper())
    private val poll = object : Runnable {
        override fun run() {
            if (done) return
            checkSuccessCookie()
            handler.postDelayed(this, 700)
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
        web = WebView(this)
        setContentView(web)
        web.settings.javaScriptEnabled = true
        web.settings.domStorageEnabled = true
        web.settings.javaScriptCanOpenWindowsAutomatically = true
        web.settings.loadWithOverviewMode = true
        web.settings.useWideViewPort = true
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
                checkSuccessCookie()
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
        handler.postDelayed(poll, 700)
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

    private fun checkSuccessCookie() {
        val req = request ?: return
        if (done) return
        val names = req.optJSONArray("success_cookie_names") ?: return
        if (names.length() == 0) return
        val urls = ArrayList<String>()
        val current = web.url
        if (!current.isNullOrEmpty()) urls.add(current)
        val extract = req.optJSONObject("extract_cookies")
        if (extract != null) {
            val domains = extract.optJSONArray("domains") ?: JSONArray()
            for (i in 0 until domains.length()) {
                val d = domains.optString(i).trim().trimStart('.')
                if (d.isNotEmpty()) urls.add("https://$d/")
            }
        }
        val merged = LinkedHashMap<String, String>()
        for (u in urls) merged.putAll(cookieMap(u))
        var all = true
        for (i in 0 until names.length()) {
            val n = names.optString(i)
            if (n.isEmpty() || !merged.containsKey(n)) {
                all = false
                break
            }
        }
        if (all) finishOutcome(cancelled = false, url = current ?: req.optString("url"))
    }

    private fun finishOutcome(cancelled: Boolean, url: String) {
        if (done) return
        done = true
        handler.removeCallbacksAndMessages(null)
        val req = request ?: JSONObject()
        val cookies = JSONArray()
        val extract = req.optJSONObject("extract_cookies")
        val names = HashSet<String>()
        val domains = ArrayList<String>()
        if (extract != null) {
            val n = extract.optJSONArray("names")
            if (n != null) for (i in 0 until n.length()) names.add(n.optString(i))
            val d = extract.optJSONArray("domains")
            if (d != null) for (i in 0 until d.length()) domains.add(d.optString(i).trim().trimStart('.'))
        }
        val urls = ArrayList<String>()
        if (url.isNotEmpty()) urls.add(url)
        for (d in domains) if (d.isNotEmpty()) urls.add("https://$d/")
        if (req.optString("url").isNotEmpty()) urls.add(req.optString("url"))
        val seen = HashSet<String>()
        for (u in urls) {
            if (u.isEmpty()) continue
            for ((name, value) in cookieMap(u)) {
                if (names.isNotEmpty() && !names.contains(name)) continue
                val key = name + "|" + value
                if (!seen.add(key)) continue
                cookies.put(JSONObject().put("name", name).put("value", value).put("domain", ""))
            }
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
}
