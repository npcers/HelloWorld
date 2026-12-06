package com.vesper.data.thumbnail

/**
 * 内存账本：记录每张冻结位图的真实字节数。
 *
 * 只记账、不决定显示。释放由上层决定（丢弃视口外条目），账本负责让读数准确，
 * 供"是否该逐出"的判断使用。
 *
 * 与桌面差异（有意）：桌面用两个 ConcurrentDictionary + 自增时钟，
 * 这里用一把锁保护「大小表 + 访问序号表」。理由：Android 侧读写都在内存缓存路径上，
 * 竞争远小于桌面（UI 线程 + 解码 worker 各 4 个），而单锁换来的**序号严格单调**更容易对拍。
 */
class MemoryLedger {

    private val lock = Any()
    private val sizes = HashMap<String, Long>()
    private val touched = HashMap<String, Long>()
    private var used = 0L
    private var clock = 0L

    val usedBytes: Long get() = synchronized(lock) { used }

    val count: Int get() = synchronized(lock) { sizes.size }

    /**
     * 记入一张图。**重复 Add 同一 key 不累加**（返回 false），
     * 与桌面 `TryAdd` 语义一致——否则同一张图被解两次会让读数虚高。
     */
    fun add(key: String, bytes: Long): Boolean {
        require(key.isNotEmpty()) { "键不能为空。" }
        if (bytes <= 0) return false

        synchronized(lock) {
            if (sizes.containsKey(key)) {
                touched[key] = ++clock
                return false
            }
            sizes[key] = bytes
            used += bytes
            touched[key] = ++clock
            return true
        }
    }

    fun remove(key: String): Long = synchronized(lock) {
        val bytes = sizes.remove(key) ?: return 0
        touched.remove(key)
        used -= bytes
        bytes
    }

    fun touch(key: String) {
        synchronized(lock) {
            if (sizes.containsKey(key)) {
                touched[key] = ++clock
            }
        }
    }

    /** 该 key 的记账字节数；未记入返回 null。 */
    fun bytesOf(key: String): Long? = synchronized(lock) { sizes[key] }

    /**
     * 按最近使用时间返回最久未访问的 key，最多 count 个。
     * 只返回候选，是否释放由调用方判断（可能有可见项仍在使用）。
     */
    fun coldest(count: Int): List<String> {
        if (count <= 0) return emptyList()
        synchronized(lock) {
            return touched.entries
                .sortedBy { it.value }
                .take(count)
                .map { it.key }
        }
    }

    fun clear() {
        synchronized(lock) {
            sizes.clear()
            touched.clear()
            used = 0
            clock = 0
        }
    }
}