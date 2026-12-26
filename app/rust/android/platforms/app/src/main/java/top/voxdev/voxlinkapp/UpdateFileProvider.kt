package top.voxdev.voxlinkapp

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import java.io.File

/** 零依赖更新包 ContentProvider：只暴露 filesDir/update 下的 APK 给系统安装器。 */
class UpdateFileProvider : ContentProvider() {
    companion object {
        const val AUTHORITY = "top.voxdev.voxlinkapp.update"
        fun uriFor(name: String): Uri = Uri.parse("content://$AUTHORITY/${Uri.encode(name)}")
    }

    private fun resolveFile(uri: Uri): File? {
        val raw = uri.lastPathSegment?.trim().orEmpty()
        if (raw.isEmpty() || raw.contains('/') || raw.contains("..")) return null
        val dir = File(requireNotNull(context).filesDir, "update").canonicalFile
        val file = File(dir, raw).canonicalFile
        return file.takeIf {
            it.parentFile == dir && it.isFile && it.name.lowercase().endsWith(".apk")
        }
    }

    override fun onCreate(): Boolean = true

    override fun getType(uri: Uri): String = "application/vnd.android.package-archive"

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor? {
        val file = resolveFile(uri) ?: return null
        return ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
    }

    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor? = null

    override fun insert(uri: Uri, values: ContentValues?): Uri? = null

    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0

    override fun update(
        uri: Uri,
        values: ContentValues?,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int = 0
}