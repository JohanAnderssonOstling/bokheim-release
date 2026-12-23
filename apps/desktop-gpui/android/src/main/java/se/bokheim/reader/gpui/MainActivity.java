package se.bokheim.reader.gpui;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.ClipData;
import android.content.Intent;
import android.database.Cursor;
import android.media.AudioManager;
import android.net.Uri;
import android.os.Bundle;
import android.os.ParcelFileDescriptor;
import android.provider.DocumentsContract;
import android.provider.OpenableColumns;
import android.util.Log;
import android.view.KeyEvent;
import android.view.WindowManager;

import androidx.activity.result.ActivityResultLauncher;
import androidx.activity.result.contract.ActivityResultContracts;
import androidx.core.graphics.Insets;
import androidx.core.view.ViewCompat;
import androidx.core.view.WindowCompat;
import androidx.core.view.WindowInsetsAnimationCompat;
import androidx.core.view.WindowInsetsCompat;
import androidx.core.view.WindowInsetsControllerCompat;

import com.google.androidgamesdk.GameActivity;


import java.io.IOException;
import java.io.File;
import java.util.ArrayList;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Locale;
import java.util.Set;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

public final class MainActivity extends GameActivity {
    /** Distribution policy is compiled into the Java package, never read from
     * intent extras or inferred from the installer. Rust shares this policy. */
    public static boolean isPlayStoreBuild() {
        return BuildConfig.PLAY_STORE;
    }

    public static boolean isSelfUpdateEnabled() {
        return !BuildConfig.PLAY_STORE && !BuildConfig.FDROID;
    }

    public static String storageCommand(android.content.Context context, String command) {
        return DocumentStorage.command(context, command);
    }

    public static String defaultLibraryLocation(android.content.Context context) {
        String root = DocumentStorage.defaultRoot(context);
        if (root == null) throw new IllegalStateException("Choose a library location before opening Bokheim");
        return root;
    }

    public static String taxonomyFile(android.content.Context context) throws IOException {
        return TaxonomyAssets.prepare(context).getAbsolutePath();
    }

    public static String speechDownloadDirectory(android.content.Context context) {
        return new java.io.File(context.getNoBackupFilesDir(), "tts/downloads").getAbsolutePath();
    }

    // Called on the Rust speech worker; waits for startup extraction if still running.
    public static String speechModelDirectory(android.content.Context context, String voice) throws IOException {
        return SpeechAssets.prepare(context, voice).getAbsolutePath();
    }

    private static volatile java.lang.ref.WeakReference<MainActivity> accountActivity = new java.lang.ref.WeakReference<>(null);
    private AccountDialog accountDialog;
    private native void nativeAuthenticationRequest(long id, String message);
    private final java.util.Map<Long, BookBrowserSurface> bookBrowsers = new java.util.HashMap<>();
    private native void nativeBackPressed();
    private final BackButtonRouter backButtons = new BackButtonRouter(this::navigateBack);
    private static native void nativeBookBrowserEvent(long id, String message);

    private void navigateBack() {
        nativeBackPressed();
    }

    /** Called from GPUI; only the webpage is hosted on Android's UI thread. */
    public static void bookBrowserCommand(String encoded) {
        MainActivity activity = accountActivity.get();
        if (activity == null || activity.isFinishing() || activity.isDestroyed()) {
            throw new IllegalStateException("No active book browser window");
        }
        activity.runOnUiThread(() -> activity.applyBookBrowserCommand(encoded));
    }

    private void applyBookBrowserCommand(String encoded) {
        long id = 0;
        try {
            org.json.JSONObject message = new org.json.JSONObject(encoded);
            id = message.getLong("id");
            if (message.getString("command").equals("close")) {
                BookBrowserSurface browser = bookBrowsers.remove(id);
                if (browser != null) browser.close();
                return;
            }
            if (!message.getString("command").equals("open")) {
                BookBrowserSurface browser = bookBrowsers.get(id);
                if (browser != null) browser.command(message);
                return;
            }
            if (isFinishing() || isDestroyed()) throw new IllegalStateException("The book browser window closed");
            BookBrowserSurface browser = new BookBrowserSurface(this, id, message.getJSONObject("request"), mSurfaceView, (session, event) -> {
                nativeBookBrowserEvent(session, event);
                if (event.equals("{\"kind\":\"closed\"}")) {
                    bookBrowsers.remove(session);
                }
            });
            bookBrowsers.put(id, browser);
        } catch (Exception error) {
            BookBrowserSurface browser = bookBrowsers.remove(id);
            if (browser != null) browser.close();
            try {
                nativeBookBrowserEvent(id, FailureDetails.put(new org.json.JSONObject().put("kind", "error"), "message", error).toString());
            } catch (org.json.JSONException ignored) { }
        }
    }

    // JNI calls from the GPUI thread; all Android views stay on the main thread.
    public static void authenticationCommand(String encoded) {
        MainActivity activity = accountActivity.get();
        if (activity == null) return;
        activity.runOnUiThread(() -> activity.applyAuthenticationCommand(encoded));
    }
    private void applyAuthenticationCommand(String encoded) {
        if (isFinishing() || isDestroyed()) return;
        try {
            org.json.JSONObject message = new org.json.JSONObject(encoded);
            long id = message.getLong("id");
            switch (message.getString("command")) {
                case "open":
                    if (accountDialog != null) accountDialog.dismiss();
                    AccountDialog.Theme theme = new AccountDialog.Theme(message.getJSONObject("theme"));
                    accountDialog = new AccountDialog(this, id, message.getInt("minimum"), message.getInt("resendCooldownSeconds"), theme, (session, request) -> {
                        nativeAuthenticationRequest(session, request);
                        try {
                            if (new org.json.JSONObject(request).getString("action").equals("closed") && accountDialog != null && accountDialog.sessionId == session) accountDialog = null;
                        } catch (org.json.JSONException ignored) { }
                    });
                    if (!message.isNull("resetEmail")) accountDialog.startPasswordReset(message.getString("resetEmail"));
                    accountDialog.show();
                    break;
                case "result":
                    if (accountDialog != null && accountDialog.sessionId == id) accountDialog.complete(message.isNull("error") ? null : message.getString("error"));
                    break;
                case "close":
                    if (accountDialog != null && accountDialog.sessionId == id) accountDialog.dismiss();
                    break;
            }
        } catch (org.json.JSONException malformed) {
            // Do not log the payload: account messages may contain credentials.
            android.util.Log.e(LOG_TAG, "Invalid authentication command");
        }
    }

    private static final String LOG_TAG = "Bokheim";
    private static final String[] BOOK_EXTENSIONS = {"epub", "pdf", "mobi", "azw", "azw3", "m4b", "fb2", "fbz", "fb2.zip", "cbz"};

    private final ExecutorService fileExecutor = Executors.newSingleThreadExecutor();
    private ActivityResultLauncher<Intent> pathPromptLauncher;
    private ActivityResultLauncher<Intent> updateInstallerLauncher;

    /** Called on the native update worker. Every UI command originates from an
     * explicit Settings action; installer return codes never prove activation.
     */
    public static String updateCommand(android.content.Context context, String encoded) throws Exception {
        if (!isSelfUpdateEnabled()) throw new UnsupportedOperationException("Application updates are managed by the distribution channel");
        org.json.JSONObject request = new org.json.JSONObject(encoded);
        String action = request.getString("action");
        if (action.equals("prepare")) {
            UpdateMigrationService.prepare(context, request.getString("path"));
            return "";
        }
        if (action.equals("permission")) return Boolean.toString(ApkInstaller.permissionGranted(context));
        MainActivity activity = accountActivity.get();
        if (activity == null || activity.isFinishing() || activity.isDestroyed()) throw new IllegalStateException("No active update window");
        if (action.equals("install")) {
            if (!ApkInstaller.permissionGranted(context)) return "permission";
            final File apk;
            try {
                apk = ApkInstaller.verify(context, new File(request.getString("path")), request.getString("version"), request.getLong("bytes"), request.getString("sha256"));
            } catch (ApkInstaller.InvalidPackageException invalid) {
                Log.w(LOG_TAG, "Quarantining invalid update package", invalid);
                return "invalidPackage";
            }
            activity.runUpdateAction(() -> activity.updateInstallerLauncher.launch(ApkInstaller.installIntent(activity, apk)));
        } else if (action.equals("grantPermission")) {
            activity.runUpdateAction(() -> activity.startActivity(ApkInstaller.permissionIntent(activity)));
        } else if (action.equals("restart")) {
            activity.runUpdateAction(() -> activity.startActivity(new Intent(activity, UpdateRestartActivity.class)
                .putExtra("old_pid", android.os.Process.myPid()).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)));
        } else throw new IllegalArgumentException("Unknown update action");
        return "";
    }
    private void runUpdateAction(Runnable action) {
        runOnUiThread(() -> {
            if (isFinishing() || isDestroyed()) return;
            try { action.run(); }
            catch (RuntimeException error) {
                // The approved package remains available; an unavailable Android
                // installer/settings activity must not crash the running reader.
                Log.w(LOG_TAG, "Could not open Android update action", error);
            }
        });
    }
    private PathPrompt pendingPathPrompt;
    private volatile boolean captureVolumeButtons;
    private boolean systemBarsVisible = true;
    private boolean immersiveBarsHidden;
    private long suppressReaderChromeRevealUntil;
    private boolean keepScreenAwake;
    private Insets lastSafeAreaInsets;
    private Insets lastImeInsets;
    private AlertDialog batteryPermissionPrompt;
    private boolean resumed;

    private static final class PathPrompt {
        final long id;
        final boolean returnFileDescriptors;
        final boolean returnDirectoryTree;
        final String[] extensions;

        PathPrompt(long id, boolean returnFileDescriptors, boolean returnDirectoryTree, String[] extensions) {
            this.id = id;
            this.returnFileDescriptors = returnFileDescriptors;
            this.returnDirectoryTree = returnDirectoryTree;
            this.extensions = extensions;
        }
    }

    private native void nativeSelectedFileDescriptor(long requestId, String name, int fileDescriptor);
    private native void nativeFilePromptResult(long requestId, String error, boolean cancelled);
    private native void nativeSelectedDirectoryRoot(long requestId, String name);
    private native void nativeDirectoryPromptResult(long requestId, String error, boolean cancelled);
    private native void nativeSelectedDirectoryLocalRoot(long requestId, String path);
    private native void nativeOpenBook(String name, int fileDescriptor);
    private native void nativeOpenReaderLink(String url);
    private native void nativeVolumeButton(boolean next);
    private native void nativeWindowInsets(
        int safeLeft,
        int safeTop,
        int safeRight,
        int safeBottom,
        int imeLeft,
        int imeTop,
        int imeRight,
        int imeBottom
    );
    private native void nativeReaderChromeRevealed();

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setVolumeControlStream(AudioManager.STREAM_MUSIC);
        SpeechAssets.prepareInBackground(getApplicationContext());
        accountActivity = new java.lang.ref.WeakReference<>(this);
        getOnBackPressedDispatcher().addCallback(this, new androidx.activity.OnBackPressedCallback(true) {
            @Override public void handleOnBackPressed() { backButtons.onBackPressed(); }
        });
        updateInstallerLauncher = registerForActivityResult(
            new ActivityResultContracts.StartActivityForResult(), result -> {
                // Keep the approved package on cancellation/failure. The next
                // native poll reads permission; next launch reads installed code.
            });
        pathPromptLauncher = registerForActivityResult(
            new ActivityResultContracts.StartActivityForResult(),
            result -> handlePathPromptResult(result.getResultCode(), result.getData())
        );
        WindowCompat.setDecorFitsSystemWindows(getWindow(), false);
        installWindowInsetsReporting();
        applySystemBarsVisibility();

        handleIncomingBookIntent(getIntent());
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);

        handleIncomingBookIntent(intent);
    }

    public void requestAllFilesAccess() {
        AllFilesAccess.openSettings(this);
    }

    @Override
    protected void onResume() {
        super.onResume();
        resumed = true;
        suppressReaderChromeReveal();
        applyKeepScreenAwake();

    }

    private void handleIncomingBookIntent(Intent intent) {
        if (intent == null || !Intent.ACTION_VIEW.equals(intent.getAction()) || intent.getData() == null) {
            return;
        }
        Uri uri = intent.getData();
        intent.setAction(null);
        intent.setData(null);
        if ("bokheim".equals(uri.getScheme())) {
            nativeOpenReaderLink(uri.toString());
            return;
        }
        fileExecutor.execute(() -> {
            try {
                String name = queryDisplayName(uri);
                if (!matchesExtension(name, BOOK_EXTENSIONS)) {
                    Log.w(LOG_TAG, "Ignoring unsupported incoming book " + name);
                    return;
                }
                try (ParcelFileDescriptor descriptor = getContentResolver().openFileDescriptor(uri, "r")) {
                    if (descriptor == null) {
                        throw new IOException("The document provider could not open " + name);
                    }
                    nativeOpenBook(name, descriptor.detachFd());
                }
            } catch (Exception error) {
                Log.e(LOG_TAG, "Could not open incoming book", error);
            }
        });
    }

    public void openFilePrompt(long requestId, boolean multiple, String extensionList) {
        if (pendingPathPrompt != null) {
            nativeFilePromptResult(requestId, "Another path prompt is already open", false);
            return;
        }

        String[] extensions = extensionList.isEmpty() ? new String[0] : extensionList.split("\\n");
        pendingPathPrompt = new PathPrompt(requestId, true, false, extensions);
        try {
            pathPromptLauncher.launch(filePromptIntent(multiple, extensions));
        } catch (RuntimeException error) {
            pendingPathPrompt = null;
            nativeFilePromptResult(requestId, error.toString(), false);
        }
    }

    public void openDirectoryPrompt(long requestId, String extensionList) {
        if (pendingPathPrompt != null) {
            nativeDirectoryPromptResult(requestId, "Another path prompt is already open", false);
            return;
        }
        String[] extensions = extensionList.isEmpty() ? new String[0] : extensionList.split("\\n");
        pendingPathPrompt = new PathPrompt(requestId, false, true, extensions);
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
        intent.putExtra(Intent.EXTRA_LOCAL_ONLY, true);
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION | Intent.FLAG_GRANT_PREFIX_URI_PERMISSION);
        try {
            pathPromptLauncher.launch(intent);
        } catch (RuntimeException error) {
            pendingPathPrompt = null;
            nativeDirectoryPromptResult(requestId, error.toString(), false);
        }
    }

    public int openDocumentDescriptor(String uriText) {
        try {
            ParcelFileDescriptor descriptor = getContentResolver().openFileDescriptor(Uri.parse(uriText), "r");
            return descriptor == null ? -1 : descriptor.detachFd();
        } catch (Exception error) {
            return -1;
        }
    }

    public static void playbackCommand(android.content.Context context, String command, boolean speech) {
        PlaybackService.dispatch(context, command, speech);
        promptForPlaybackBatteryAccess(command, speech ? "start" : "load");
    }

    public static String localSpeechCommand(android.content.Context context, String command) {
        return DeviceSpeech.dispatch(context.getApplicationContext(), command);
    }

    private static void promptForPlaybackBatteryAccess(String encoded, String startCommand) {
        try {
            if (!startCommand.equals(new org.json.JSONObject(encoded).optString("command"))) return;
        } catch (org.json.JSONException malformed) {
            return;
        }
        MainActivity activity = accountActivity.get();
        if (activity == null) return;
        activity.runOnUiThread(() -> {
            if (!activity.resumed || activity.isFinishing() || activity.isDestroyed()) return;
            if (activity.batteryPermissionPrompt == null || !activity.batteryPermissionPrompt.isShowing()) {
                activity.batteryPermissionPrompt = BatteryOptimization.promptIfNeeded(activity);
            }
        });
    }

    public void setVolumeButtonCapture(boolean enabled) {
        captureVolumeButtons = enabled;
    }

    public void setSystemBarsVisible(boolean visible) {
        if (systemBarsVisible != visible) {
            // A visibility transition requested by the reader can itself
            // produce a system-bar animation. Do not interpret that animation
            // (or an immediate follow-up) as the user's edge-swipe reveal.
            suppressReaderChromeReveal();
        }
        systemBarsVisible = visible;
        applySystemBarsVisibility();
    }

    public void setKeepScreenAwake(boolean awake) {
        keepScreenAwake = awake;
        applyKeepScreenAwake();
    }

    @Override
    protected void onPause() {
        resumed = false;
        suppressReaderChromeReveal();
        getWindow().clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        super.onPause();
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        int keyCode = event.getKeyCode();
        // Never pass system Back to GameActivity's keyboard/focus dispatch.
        if (backButtons.dispatchKeyEvent(event)) return true;
        boolean isVolumeButton = keyCode == KeyEvent.KEYCODE_VOLUME_UP || keyCode == KeyEvent.KEYCODE_VOLUME_DOWN;
        if (!captureVolumeButtons || !isVolumeButton) {
            return super.dispatchKeyEvent(event);
        }
        if (event.getAction() == KeyEvent.ACTION_DOWN && event.getRepeatCount() == 0) {
            nativeVolumeButton(keyCode == KeyEvent.KEYCODE_VOLUME_DOWN);
        }
        return true;
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        suppressReaderChromeReveal();
        if (hasFocus) {
            applySystemBarsVisibility();
        }
    }

    private void handlePathPromptResult(int resultCode, Intent data) {
        if (pendingPathPrompt == null) {
            return;
        }

        PathPrompt prompt = pendingPathPrompt;
        pendingPathPrompt = null;
        if (resultCode != Activity.RESULT_OK || data == null) {
            if (prompt.returnDirectoryTree) {
                nativeDirectoryPromptResult(prompt.id, null, true);
            } else if (prompt.returnFileDescriptors) {
                nativeFilePromptResult(prompt.id, null, true);
            }
            return;
        }

        fileExecutor.execute(() -> {
            try {
                if (prompt.returnDirectoryTree) {
                    transferSelectedDirectory(prompt, data);
                    return;
                } else if (prompt.returnFileDescriptors) {
                    transferSelectedFileDescriptors(prompt, data);
                    return;
                }
            } catch (Exception error) {
                if (prompt.returnDirectoryTree) {
                    nativeDirectoryPromptResult(prompt.id, FailureDetails.encode(error), false);
                } else if (prompt.returnFileDescriptors) {
                    nativeFilePromptResult(prompt.id, FailureDetails.encode(error), false);
                }
            }
        });
    }

    @Override
    protected void onDestroy() {
        if (isFinishing()) {
            PlaybackService.stopForAppClose(this);
        }
        if (batteryPermissionPrompt != null) batteryPermissionPrompt.dismiss();
        if (accountDialog != null) accountDialog.dismiss();
        for (BookBrowserSurface browser : new ArrayList<>(bookBrowsers.values())) browser.close();
        bookBrowsers.clear();
        if (accountActivity.get() == this) accountActivity.clear();
        fileExecutor.shutdownNow();
        super.onDestroy();
    }

    private void suppressReaderChromeReveal() {
        immersiveBarsHidden = false;
        suppressReaderChromeRevealUntil = android.os.SystemClock.uptimeMillis() + 400;
    }

    private void applySystemBarsVisibility() {
        WindowInsetsControllerCompat controller = WindowCompat.getInsetsController(getWindow(), getWindow().getDecorView());
        controller.setSystemBarsBehavior(WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
        if (systemBarsVisible) {
            controller.show(WindowInsetsCompat.Type.systemBars());
        } else {
            controller.hide(WindowInsetsCompat.Type.systemBars());
        }
    }

    private void installWindowInsetsReporting() {
        android.view.View decorView = getWindow().getDecorView();
        ViewCompat.setOnApplyWindowInsetsListener(decorView, (view, insets) -> {
            publishWindowInsets(insets);
            return insets;
        });
        ViewCompat.setWindowInsetsAnimationCallback(
            decorView,
            new WindowInsetsAnimationCompat.Callback(
                WindowInsetsAnimationCompat.Callback.DISPATCH_MODE_CONTINUE_ON_SUBTREE
            ) {
                @Override
                public WindowInsetsAnimationCompat.BoundsCompat onStart(
                    WindowInsetsAnimationCompat animation,
                    WindowInsetsAnimationCompat.BoundsCompat bounds
                ) {
                    if (!resumed || !decorView.hasWindowFocus()) {
                        suppressReaderChromeReveal();
                        return bounds;
                    }
                    // Showing or dismissing the keyboard can animate the
                    // navigation bar too. That is not an edge-swipe request
                    // to reveal the reader's controls.
                    if ((animation.getTypeMask() & WindowInsetsCompat.Type.ime()) != 0
                        || lastImeInsets.bottom > 0) {
                        suppressReaderChromeRevealUntil = android.os.SystemClock.uptimeMillis() + 400;
                        return bounds;
                    }
                    // The second system-bar animation after immersive mode has
                    // settled is Android's own edge reveal. It is delivered
                    // even on devices where transient bars do not relayout.
                    if (!systemBarsVisible
                        && immersiveBarsHidden
                        && android.os.SystemClock.uptimeMillis() >= suppressReaderChromeRevealUntil
                        && (animation.getTypeMask() & WindowInsetsCompat.Type.systemBars()) != 0) {
                        immersiveBarsHidden = false;
                        nativeReaderChromeRevealed();
                    }
                    return bounds;
                }

                @Override
                public WindowInsetsCompat onProgress(
                    WindowInsetsCompat insets,
                    List<WindowInsetsAnimationCompat> runningAnimations
                ) {
                    publishWindowInsets(insets);
                    return insets;
                }
            }
        );
        ViewCompat.requestApplyInsets(decorView);
    }

    private void publishWindowInsets(WindowInsetsCompat insets) {
        if (resumed && getWindow().getDecorView().hasWindowFocus()
            && !systemBarsVisible && !insets.isVisible(WindowInsetsCompat.Type.systemBars())) {
            immersiveBarsHidden = true;
        }
        Insets safeArea = insets.getInsets(
            WindowInsetsCompat.Type.systemBars() | WindowInsetsCompat.Type.displayCutout()
        );
        Insets ime = insets.getInsets(WindowInsetsCompat.Type.ime());
        if (safeArea.equals(lastSafeAreaInsets) && ime.equals(lastImeInsets)) {
            return;
        }
        if (!ime.equals(lastImeInsets)) {
            suppressReaderChromeRevealUntil = android.os.SystemClock.uptimeMillis() + 400;
        }
        lastSafeAreaInsets = safeArea;
        lastImeInsets = ime;
        nativeWindowInsets(
            safeArea.left,
            safeArea.top,
            safeArea.right,
            safeArea.bottom,
            ime.left,
            ime.top,
            ime.right,
            ime.bottom
        );
    }

    private void applyKeepScreenAwake() {
        if (keepScreenAwake) {
            getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        } else {
            getWindow().clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        }
    }

    private void transferSelectedFileDescriptors(PathPrompt prompt, Intent data) throws IOException {
        for (Uri uri : selectedFileUris(data)) {
            String name = queryDisplayName(uri);
            try (ParcelFileDescriptor descriptor = getContentResolver().openFileDescriptor(uri, "r")) {
                if (descriptor == null) {
                    throw new IOException("The document provider could not open " + name);
                }
                nativeSelectedFileDescriptor(prompt.id, name, descriptor.detachFd());
            }
        }
        nativeFilePromptResult(prompt.id, null, false);
    }

    private void transferSelectedDirectory(PathPrompt prompt, Intent data) throws Exception {
        String selectedRoot = DocumentStorage.retain(this, data);
        Uri tree = data.getData();
        Uri root = DocumentsContract.buildDocumentUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree));
        nativeSelectedDirectoryRoot(prompt.id, queryDisplayName(root));
        nativeSelectedDirectoryLocalRoot(prompt.id, selectedRoot);
        nativeDirectoryPromptResult(prompt.id, null, false);
    }

    private static boolean matchesExtension(String name, String[] extensions) {
        if (extensions.length == 0) {
            return true;
        }
        int separator = name.lastIndexOf('.');
        if (separator < 0 || separator == name.length() - 1) {
            return false;
        }
        for (String accepted : extensions) {
            if (name.toLowerCase(Locale.ROOT).endsWith("." + accepted.toLowerCase(Locale.ROOT))) {
                return true;
            }
        }
        return false;
    }

    private static Set<Uri> selectedFileUris(Intent data) throws IOException {
        Set<Uri> uris = new LinkedHashSet<>();
        if (data.getData() != null) {
            uris.add(data.getData());
        }
        ClipData clipData = data.getClipData();
        if (clipData != null) {
            for (int index = 0; index < clipData.getItemCount(); index++) {
                uris.add(clipData.getItemAt(index).getUri());
            }
        }
        if (uris.isEmpty()) {
            throw new IOException("The document provider returned no files");
        }
        return uris;
    }

    private String queryDisplayName(Uri uri) throws IOException {
        try (Cursor cursor = getContentResolver().query(uri, new String[]{OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (cursor == null || !cursor.moveToFirst()) {
                throw new IOException("The document provider returned no filename for " + uri);
            }
            String name = cursor.getString(cursor.getColumnIndexOrThrow(OpenableColumns.DISPLAY_NAME));
            if (name == null || name.isEmpty()) {
                throw new IOException("The document provider returned an empty filename");
            }
            return name;
        }
    }

    private static Intent filePromptIntent(boolean multiple, String[] extensions) {
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        String[] mimeTypes = BookFormats.mimeTypesFor(extensions);
        intent.setType(mimeTypes.length == 1 ? mimeTypes[0] : "*/*");
        if (mimeTypes.length > 1) {
            intent.putExtra(Intent.EXTRA_MIME_TYPES, mimeTypes);
        }
        intent.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, multiple);
        return intent;
    }
}
