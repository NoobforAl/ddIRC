package dev.ddirc.ddirc

import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.util.Log
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import java.io.File

/**
 * Handing one received file to another app, because the user asked to.
 *
 * Received files are in this app's private storage, where nothing else can read
 * them. That is the point of keeping them there, and it also left a phone with
 * no way at all to look at a picture somebody had sent.
 *
 * What goes out is a `content:` address for the one file, which the app that is
 * chosen may read and nothing else: not write, not the folder, not the file
 * beside it. The provider behind it knows only the folder of received files
 * (`res/xml/received_files.xml`), so not even a mistake here could give out the
 * message history or the preferences next door.
 */
object ReceivedFiles {
    private const val TAG = "ddIRC"

    /**
     * Open the file at [path] with an app the user picks, or offer to share it.
     *
     * Always through Android's chooser. A file somebody else chose to send must
     * not go straight to whatever happens to be the default for its type.
     *
     * Returns false when nothing could be asked, or the file is not one of ours
     * to give.
     */
    fun handOver(context: Context, path: String, open: Boolean): Boolean {
        val file = File(path)
        val uri = try {
            if (!file.isFile) return false
            FileProvider.getUriForFile(context, "${context.packageName}.received", file)
        } catch (e: IllegalArgumentException) {
            // Outside the folder the provider knows. It decides on the real path,
            // so a link or a `..` does not get past it.
            Log.w(TAG, "refused to hand over a file from outside the received folder")
            return false
        }

        // By the name, which is all there is: what the sender said it was is not
        // passed on by DCC and would only be a claim.
        val type = MimeTypeMap.getSingleton()
            .getMimeTypeFromExtension(file.extension.lowercase())
            ?: "application/octet-stream"
        val intent = if (open) {
            Intent(Intent.ACTION_VIEW).setDataAndType(uri, type)
        } else {
            Intent(Intent.ACTION_SEND).setType(type).putExtra(Intent.EXTRA_STREAM, uri)
        }
        // The permission to read travels with the clip through the chooser to the
        // app that is picked, and ends with it.
        intent.clipData = ClipData.newRawUri(null, uri)
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)

        return try {
            context.startActivity(
                Intent.createChooser(intent, null).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            )
            true
        } catch (e: ActivityNotFoundException) {
            Log.w(TAG, "nothing on this device can be asked about a file", e)
            false
        }
    }
}
