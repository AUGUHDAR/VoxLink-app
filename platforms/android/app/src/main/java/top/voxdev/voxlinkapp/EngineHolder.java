package top.voxdev.voxlinkapp;

/** 引擎握手结果的进程内共享点：服务轮询 portfile 写入，Activity 轮询读取。 */
public final class EngineHolder {
    private static volatile int port = 0;
    private static volatile String token = "";

    public static void set(int p, String t) {
        port = p;
        token = t;
    }

    public static void reset() {
        port = 0;
        token = "";
    }

    public static boolean ready() {
        return port > 0 && token != null && !token.isEmpty();
    }

    public static int getPort() {
        return port;
    }

    public static String getToken() {
        return token;
    }

    private EngineHolder() {
    }
}
