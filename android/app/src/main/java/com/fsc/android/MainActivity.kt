package com.fsc.android

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.EditText
import android.widget.ImageView
import android.widget.TextView
import androidx.annotation.OptIn
import androidx.appcompat.app.AppCompatActivity
import androidx.media3.common.MediaItem
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.ProgressiveMediaSource
import androidx.media3.ui.PlayerView
import androidx.recyclerview.widget.LinearLayoutManager
import androidx.recyclerview.widget.RecyclerView
import org.json.JSONArray
import org.json.JSONObject

/** 界面壳：连网盘、浏览列表、预览图片、播放视频。本地与网盘共用 Rust 核心，这里只管网盘。 */
@OptIn(UnstableApi::class)
class MainActivity : AppCompatActivity() {
    private data class Item(val key: String, val name: String, val dir: Boolean, val size: Long, val mime: String)

    private val ui = Handler(Looper.getMainLooper())
    private lateinit var urlEdit: EditText
    private lateinit var userEdit: EditText
    private lateinit var passEdit: EditText
    private lateinit var status: TextView
    private lateinit var list: RecyclerView
    private lateinit var preview: ImageView
    private lateinit var playerView: PlayerView
    private val items = mutableListOf<Item>()
    private var player: ExoPlayer? = null

    /** 正在播放的文件的句柄；没有就是 -1。 */
    private var handle: Long = -1
    private var path = "/"

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)
        urlEdit = findViewById(R.id.url)
        userEdit = findViewById(R.id.user)
        passEdit = findViewById(R.id.pass)
        status = findViewById(R.id.status)
        list = findViewById(R.id.list)
        preview = findViewById(R.id.preview)
        playerView = findViewById(R.id.player)
        list.layoutManager = LinearLayoutManager(this)
        list.adapter = Adapter()
        findViewById<Button>(R.id.connect).setOnClickListener { connect() }
        findViewById<Button>(R.id.up).setOnClickListener { goUp() }
    }

    override fun onDestroy() {
        stopPlayback()
        super.onDestroy()
    }

    /** 网络与解密都放到后台线程，结果回主线程。 */
    private fun <T> background(work: () -> T, then: (T) -> Unit) {
        Thread {
            val result = work()
            ui.post { then(result) }
        }.start()
    }

    private fun connect() {
        val url = urlEdit.text.toString().trim()
        val user = userEdit.text.toString()
        val pass = passEdit.text.toString()
        setStatus("正在连接…")
        background({ Native.connect(url, user, pass) }) { error ->
            if (error.isNotEmpty()) {
                setStatus("连接失败：$error")
            } else {
                path = "/"
                load()
            }
        }
    }

    private fun load() {
        val dir = path
        background({ Native.list(dir) }) { json ->
            if (!json.startsWith("[")) {
                setStatus("读取目录失败：$json")
                return@background
            }
            val array = JSONArray(json)
            items.clear()
            for (i in 0 until array.length()) {
                val entry = array.getJSONObject(i)
                items += Item(
                    entry.getString("key"),
                    entry.getString("name"),
                    entry.getString("kind") == "dir",
                    entry.getLong("size"),
                    if (entry.isNull("mime")) "" else entry.getString("mime"),
                )
            }
            list.adapter?.notifyDataSetChanged()
            setStatus("${items.size} 个条目")
        }
    }

    private fun goUp() {
        if (path == "/") {
            return
        }
        val parent = path.substringBeforeLast('/')
        path = if (parent.isEmpty()) "/" else parent
        load()
    }

    private fun open(item: Item) {
        if (item.dir) {
            path = item.key
            load()
            return
        }
        stopPlayback()
        preview.visibility = View.GONE
        when {
            item.mime.startsWith("image/") -> showImage(item)
            item.mime.startsWith("video/") -> play(item)
            else -> setStatus("${item.name}（${item.size} 字节），暂不支持预览")
        }
    }

    private fun showImage(item: Item) {
        setStatus("正在读取 ${item.name}…")
        background({
            val h = Native.open(item.key)
            if (h < 0) {
                return@background "打开失败"
            }
            try {
                val size = JSONObject(Native.info(h)).getLong("size").toInt()
                val plain = ByteArray(size)
                var done = 0
                while (done < size) {
                    val n = Native.read(h, done.toLong(), plain, done, size - done)
                    if (n <= 0) {
                        return@background "读取失败"
                    }
                    done += n
                }
                BitmapFactory.decodeByteArray(plain, 0, size) ?: "无法解码图片"
            } finally {
                Native.close(h)
            }
        }) { result ->
            if (result is Bitmap) {
                preview.setImageBitmap(result)
                preview.visibility = View.VISIBLE
                setStatus("图片 ${result.width}×${result.height}")
            } else {
                setStatus(result.toString())
            }
        }
    }

    private fun play(item: Item) {
        val h = Native.open(item.key)
        if (h < 0) {
            setStatus("打开失败")
            return
        }
        handle = h
        val name = JSONObject(Native.info(h)).getString("name")
        // 播放器按扩展名挑解复用器，所以地址末尾带原始文件名。
        val uri = Uri.parse("fsc://media/${Uri.encode(name)}")
        val exo = ExoPlayer.Builder(this).build()
        player = exo
        playerView.player = exo
        playerView.visibility = View.VISIBLE
        val source = ProgressiveMediaSource.Factory { FscDataSource(h, uri) }
            .createMediaSource(MediaItem.fromUri(uri))
        exo.setMediaSource(source)
        exo.prepare()
        exo.playWhenReady = true
        setStatus("正在播放：$name")
    }

    private fun stopPlayback() {
        player?.release()
        player = null
        playerView.player = null
        playerView.visibility = View.GONE
        if (handle >= 0) {
            Native.close(handle)
            handle = -1
        }
    }

    private fun setStatus(text: String) {
        status.text = text
    }

    private inner class Adapter : RecyclerView.Adapter<Holder>() {
        override fun onCreateViewHolder(parent: ViewGroup, viewType: Int): Holder {
            val text = TextView(parent.context)
            text.setPadding(8, 14, 8, 14)
            text.textSize = 15f
            return Holder(text)
        }

        override fun onBindViewHolder(holder: Holder, position: Int) {
            val item = items[position]
            holder.text.text = if (item.dir) {
                "[目录] ${item.name}"
            } else {
                "[文件] ${item.name}（${item.size} 字节）"
            }
            holder.text.setOnClickListener { open(item) }
        }

        override fun getItemCount(): Int = items.size
    }

    private class Holder(val text: TextView) : RecyclerView.ViewHolder(text)
}
