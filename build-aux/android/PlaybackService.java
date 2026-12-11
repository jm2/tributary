package io.github.jm2.tributary;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ServiceInfo;
import android.graphics.drawable.Icon;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.media.MediaMetadata;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.util.Log;

/**
 * Keeps the process running, and its network up, while music plays with the
 * window hidden or the screen locked: without a foreground service Android
 * freezes the process and cuts its network. Also publishes the track to the
 * lock screen and forwards its buttons, and pauses for calls, for other apps'
 * sound and when headphones are unplugged. Driven by src/android/media_controls.rs.
 */
public final class PlaybackService extends Service {
    private static final String TAG = "tributary";
    private static final String CHANNEL = "playback";
    private static final int NOTIFICATION = 1;

    // Shared with src/android/media_controls.rs.
    private static final int STOPPED = 0;
    private static final int PLAYING = 2;
    private static final int ACTION_PLAY = 0;
    private static final int ACTION_PAUSE = 1;
    private static final int ACTION_NEXT = 2;
    private static final int ACTION_PREVIOUS = 3;
    private static final int ACTION_STOP = 4;
    private static final int ACTION_SEEK = 5;

    /** The action a notification button starts this service with. */
    private static final String EXTRA_ACTION = "io.github.jm2.tributary.ACTION";

    private static native void onAction(int action, long positionMs);

    private static final Handler MAIN = new Handler(Looper.getMainLooper());

    // Main thread only.
    private static PlaybackService running;
    private static boolean starting;
    private static String title = "";
    private static String artist = "";
    private static String album = "";
    private static long durationMs = -1;
    private static long positionMs;
    private static int state = STOPPED;

    private MediaSession session;
    private PowerManager.WakeLock wakeLock;
    private AudioManager audio;
    private AudioFocusRequest focus;
    private boolean wasPlaying;
    /** Paused for something short, such as a call, after which to play again. */
    private boolean interrupted;

    private final BroadcastReceiver headphonesUnplugged = new BroadcastReceiver() {
        @Override public void onReceive(Context context, Intent intent) {
            userAction(ACTION_PAUSE, 0);
        }
    };

    /** Called from the GTK thread. A negative duration means a live stream. */
    public static void update(Context app, String title, String artist, String album,
                              long durationMs, long positionMs, int state) {
        MAIN.post(() -> {
            PlaybackService.title = title;
            PlaybackService.artist = artist;
            PlaybackService.album = album;
            PlaybackService.durationMs = durationMs;
            PlaybackService.positionMs = positionMs;
            PlaybackService.state = state;
            if (running != null) {
                running.refresh();
            } else if (state == PLAYING && !starting) {
                try {
                    app.startForegroundService(new Intent(app, PlaybackService.class));
                    starting = true;
                } catch (IllegalStateException e) {
                    // Playback started while the app was in the background.
                    Log.w(TAG, "Android refused to start the playback service", e);
                }
            }
        });
    }

    @Override
    public void onCreate() {
        getSystemService(NotificationManager.class).createNotificationChannel(
                new NotificationChannel(CHANNEL, "Playback", NotificationManager.IMPORTANCE_LOW));
        wakeLock = getSystemService(PowerManager.class)
                .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "tributary:playback");
        wakeLock.setReferenceCounted(false);
        session = new MediaSession(this, "Tributary");
        session.setCallback(new MediaSession.Callback() {
            @Override public void onPlay() { userAction(ACTION_PLAY, 0); }
            @Override public void onPause() { userAction(ACTION_PAUSE, 0); }
            @Override public void onSkipToNext() { userAction(ACTION_NEXT, 0); }
            @Override public void onSkipToPrevious() { userAction(ACTION_PREVIOUS, 0); }
            @Override public void onStop() { userAction(ACTION_STOP, 0); }
            @Override public void onSeekTo(long position) { userAction(ACTION_SEEK, position); }
        });
        audio = getSystemService(AudioManager.class);
        focus = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
                .setAudioAttributes(new AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_MEDIA)
                        .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                        .build())
                .setOnAudioFocusChangeListener(this::onFocusChange, MAIN)
                .build();
        registerReceiver(headphonesUnplugged, new IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY));
        running = this;
        starting = false;
    }

    /**
     * The user's own pause or stop, or unplugged headphones: then nothing plays
     * again by itself once a call or another app's sound has ended.
     */
    private void userAction(int action, long position) {
        if (action == ACTION_PAUSE || action == ACTION_STOP) {
            interrupted = false;
            if (state != PLAYING) {
                // Already paused for the interruption, so refresh() won't run.
                audio.abandonAudioFocusRequest(focus);
            }
        }
        onAction(action, position);
    }

    /** Android lowers the volume by itself for sounds that music may play under. */
    private void onFocusChange(int change) {
        if (change == AudioManager.AUDIOFOCUS_GAIN) {
            if (interrupted) {
                interrupted = false;
                onAction(ACTION_PLAY, 0);
            }
        } else if (change != AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK) {
            interrupted = state == PLAYING && change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT;
            onAction(ACTION_PAUSE, 0);
        }
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        // Required after startForegroundService(), even if playback has ended
        // again by now; refresh() stops the service in that case.
        startForeground(NOTIFICATION, notification(), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK);
        if (intent != null && intent.hasExtra(EXTRA_ACTION)) {
            userAction(intent.getIntExtra(EXTRA_ACTION, ACTION_PAUSE), 0);
        }
        refresh();
        Log.i(TAG, "PlaybackService started");
        return START_NOT_STICKY;
    }

    private void refresh() {
        boolean playing = state == PLAYING;
        if (playing) {
            wakeLock.acquire();
        } else {
            wakeLock.release();
        }
        if (playing && !wasPlaying) {
            interrupted = false;
            if (audio.requestAudioFocus(focus) != AudioManager.AUDIOFOCUS_REQUEST_GRANTED) {
                onAction(ACTION_PAUSE, 0);  // during a call
            }
        } else if (!playing && !interrupted) {
            audio.abandonAudioFocusRequest(focus);
        }
        wasPlaying = playing;
        if (state == STOPPED) {
            // An update that comes before onDestroy() starts a new service.
            running = null;
            stopForeground(STOP_FOREGROUND_REMOVE);
            stopSelf();
            return;
        }
        MediaMetadata.Builder metadata = new MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_TITLE, title)
                .putString(MediaMetadata.METADATA_KEY_ARTIST, artist)
                .putString(MediaMetadata.METADATA_KEY_ALBUM, album)
                .putLong(MediaMetadata.METADATA_KEY_DURATION, durationMs);
        session.setMetadata(metadata.build());
        long actions = PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PAUSE
                | PlaybackState.ACTION_PLAY_PAUSE | PlaybackState.ACTION_STOP
                | PlaybackState.ACTION_SKIP_TO_NEXT | PlaybackState.ACTION_SKIP_TO_PREVIOUS;
        if (durationMs > 0) {
            actions |= PlaybackState.ACTION_SEEK_TO;
        }
        session.setPlaybackState(new PlaybackState.Builder()
                .setActions(actions)
                .setState(playing ? PlaybackState.STATE_PLAYING : PlaybackState.STATE_PAUSED,
                        positionMs, playing ? 1f : 0f)
                .build());
        session.setActive(true);
        getSystemService(NotificationManager.class).notify(NOTIFICATION, notification());
    }

    private Notification notification() {
        // The launcher's own intent: it brings the running window forward
        // instead of starting a second, blank one.
        Intent open = getPackageManager().getLaunchIntentForPackage(getPackageName());
        boolean playing = state == PLAYING;
        // Android 13 and newer make the buttons from the session, and Android 12
        // from these.
        return new Notification.Builder(this, CHANNEL)
                .setSmallIcon(android.R.drawable.ic_media_play)
                .setContentTitle(title)
                .setContentText(artist)
                .setContentIntent(PendingIntent.getActivity(this, 0, open, PendingIntent.FLAG_IMMUTABLE))
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .setOngoing(playing)
                .addAction(button(android.R.drawable.ic_media_previous, "Previous", ACTION_PREVIOUS))
                .addAction(playing
                        ? button(android.R.drawable.ic_media_pause, "Pause", ACTION_PAUSE)
                        : button(android.R.drawable.ic_media_play, "Play", ACTION_PLAY))
                .addAction(button(android.R.drawable.ic_media_next, "Next", ACTION_NEXT))
                .setStyle(new Notification.MediaStyle()
                        .setMediaSession(session.getSessionToken())
                        .setShowActionsInCompactView(0, 1, 2))
                .build();
    }

    private Notification.Action button(int icon, String label, int action) {
        Intent intent = new Intent(this, PlaybackService.class).putExtra(EXTRA_ACTION, action);
        PendingIntent start = PendingIntent.getService(this, action, intent,
                PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        return new Notification.Action.Builder(Icon.createWithResource(this, icon), label, start).build();
    }

    @Override
    public void onDestroy() {
        if (running == this) {
            running = null;
        }
        unregisterReceiver(headphonesUnplugged);
        audio.abandonAudioFocusRequest(focus);
        wakeLock.release();
        session.release();
        Log.i(TAG, "PlaybackService stopped");
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
