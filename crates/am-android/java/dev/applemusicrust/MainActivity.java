package dev.applemusicrust;

import android.app.NativeActivity;
import android.content.Intent;
import android.os.Build;
import android.util.Log;

/**
 * Native UI activity. Playback and the Rust audio engine live in the process
 * alongside {@link PlaybackService} and survive Activity recreation.
 */
public class MainActivity extends NativeActivity {
    private static final String TAG = "AppleMusicRust";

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
}
