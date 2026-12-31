package dev.applemusicrust;

import android.app.NativeActivity;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Intent;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.WindowManager;

import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Native UI activity. Playback and the Rust audio engine live in the process
 * alongside {@link PlaybackService} and survive Activity recreation.
 */
public class MainActivity extends NativeActivity {
    private static final String TAG = "AppleMusicRust";
    private final Handler mainHandler = new Handler(Looper.getMainLooper());

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        if (Build.VERSION.SDK_INT >= 28) {
            WindowManager.LayoutParams lp = getWindow().getAttributes();
            lp.layoutInDisplayCutoutMode =
                    WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES;
            getWindow().setAttributes(lp);
        }
        super.onCreate(savedInstanceState);
    }

    @Override
    protected void onResume() {
        super.onResume();
        Intent service = new Intent(this, PlaybackService.class);
        if (Build.VERSION.SDK_INT >= 26) {
            startForegroundService(service);
        } else {
            startService(service);
        }
    }

    @Override
    protected void onDestroy() {
        Log.i(TAG, "MainActivity onDestroy (isChangingConfigurations=" + isChangingConfigurations() + ")");
        super.onDestroy();
    }

    /** Called from Rust JNI to read plain text from the Android clipboard. */
    public String getClipboardText() {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            return readClipboardOnMainThread();
        }
        AtomicReference<String> result = new AtomicReference<>("");
        CountDownLatch latch = new CountDownLatch(1);
        mainHandler.post(() -> {
            try {
                result.set(readClipboardOnMainThread());
            } finally {
                latch.countDown();
            }
        });
        try {
            latch.await(500, TimeUnit.MILLISECONDS);
        } catch (InterruptedException ignored) {
            Thread.currentThread().interrupt();
        }
        return result.get();
    }

    /** Called from Rust JNI to write plain text to the Android clipboard. */
    public void setClipboardText(String text) {
        String safe = text != null ? text : "";
        if (Looper.myLooper() == Looper.getMainLooper()) {
            writeClipboardOnMainThread(safe);
            return;
        }
        mainHandler.post(() -> writeClipboardOnMainThread(safe));
    }

    private String readClipboardOnMainThread() {
        ClipboardManager cm = getSystemService(ClipboardManager.class);
        if (cm == null || !cm.hasPrimaryClip()) {
            return "";
        }
        ClipData clip = cm.getPrimaryClip();
        if (clip == null || clip.getItemCount() == 0) {
            return "";
        }
        CharSequence seq = clip.getItemAt(0).coerceToText(this);
        return seq != null ? seq.toString() : "";
    }

    private void writeClipboardOnMainThread(String text) {
        ClipboardManager cm = getSystemService(ClipboardManager.class);
        if (cm != null) {
            cm.setPrimaryClip(ClipData.newPlainText("Apple Music Rust", text));
        }
    }
}
