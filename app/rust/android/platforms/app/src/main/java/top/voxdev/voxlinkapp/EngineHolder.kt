package top.voxdev.voxlinkapp

/** 引擎握手结果的进程内共享点：服务轮询 portfile 写入，Activity 轮询读取。 */
object EngineHolder {
    @Volatile
    private var port = 0

    @Volatile
    private var token = ""

    fun set(p: Int, t: String) {
        port = p
        token = t
    }

    fun reset() {
        port = 0
        token = ""
    }

    fun ready(): Boolean = port > 0 && token.isNotEmpty()

    fun getPort(): Int = port

    fun getToken(): String = token
}
