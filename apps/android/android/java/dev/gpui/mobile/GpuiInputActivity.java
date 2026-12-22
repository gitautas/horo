// From gpui-mobile's example app (github.com/longbridge/gpui-mobile, commit e65684f,
// the one gpui-pre-mobile 0.1.0 was published from). Apache-2.0 / GPL-3.0+ / AGPL-3.0+.
// The Rust side (gpui-pre-mobile's android::jni) calls into it by these names.
// horo's additions: watchInsets, which reports the system bars and the keyboard,
// enter as a key press (nativeIme kind 5) rather than a line break,
// characters the keyboard sends as key presses, telling lt.uwu.horo.Phone
// when it opens, comes back and is answered, lt.uwu.horo.Saver when its dialog
// is, lt.uwu.horo.Back when it's pressed, and openLink and openFile.
package dev.gpui.mobile;

import android.app.NativeActivity;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.Insets;
import android.os.Build;
import android.os.Bundle;
import android.text.Editable;
import android.text.InputType;
import android.text.Selection;
import android.text.TextWatcher;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.view.WindowInsetsAnimation;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputConnectionWrapper;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;

import java.util.List;

import lt.uwu.horo.Back;
import lt.uwu.horo.Opener;
import lt.uwu.horo.Phone;
import lt.uwu.horo.Saver;

/** NativeActivity with a UI-thread InputConnection for multistage IMEs. */
public class GpuiInputActivity extends NativeActivity {
    private InputProxy input;

    @Override protected void onCreate(Bundle state) {
        // NativeActivity's dlopen alone does not register JNI native methods.
        try {
            String library = getPackageManager().getActivityInfo(getComponentName(),
                    PackageManager.GET_META_DATA).metaData.getString("android.app.lib_name");
            if (library != null) System.loadLibrary(library);
        } catch (PackageManager.NameNotFoundException error) {
            throw new IllegalStateException(error);
        }
        super.onCreate(state);
        Phone.opened(this);
        Back.opened(this);
        watchInsets();
    }

    /** Before Android 13; from there on Back listens for itself. */
    @SuppressWarnings("deprecation")
    @Override public void onBackPressed() {
        Back.pressed();
    }

    @Override protected void onResume() {
        super.onResume();
        Phone.resumed();
    }

    @Override public void onRequestPermissionsResult(int request, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(request, permissions, results);
        Phone.answered(request, results);
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        Saver.answered(this, request, result, data);
    }

    /** gpui's open_url, called on its own thread. */
    public void openLink(String url) {
        Opener.say(this, Opener.link(this, url));
    }

    /** gpui's open_with_system, called on its own thread. */
    public void openFile(String path) {
        Opener.say(this, Opener.file(this, path));
    }

    /**
     * Tell Rust how much of the window the system bars and the keyboard cover.
     * The window always spans the whole screen (from Android 15 there's no
     * choice), so nothing resizes when the keyboard opens: gpui pads instead.
     */
    private void watchInsets() {
        View decor = getWindow().getDecorView();
        if (Build.VERSION.SDK_INT >= 30) {
            getWindow().setDecorFitsSystemWindows(false);
            KeyboardAnimation animation = new KeyboardAnimation(decor);
            decor.setWindowInsetsAnimationCallback(animation);
            decor.setOnApplyWindowInsetsListener((view, insets) -> {
                // During the animation this is already where it will end.
                if (!animation.running) reportInsets(insets);
                return view.onApplyWindowInsets(insets);
            });
        } else {
            decor.setOnApplyWindowInsetsListener((view, insets) -> {
                reportInsetsBefore30(insets);
                return view.onApplyWindowInsets(insets);
            });
        }
        decor.requestApplyInsets();
    }

    private static void reportInsets(WindowInsets insets) {
        Insets bars = insets.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
        int keyboard = insets.getInsets(WindowInsets.Type.ime()).bottom;
        nativeInsets(bars.left, bars.top, bars.right, bars.bottom, keyboard);
    }

    /** The bottom inset covers both the navigation bar and the keyboard. */
    @SuppressWarnings("deprecation")
    private static void reportInsetsBefore30(WindowInsets insets) {
        int bottom = insets.getSystemWindowInsetBottom();
        int bar = Math.min(bottom, insets.getStableInsetBottom());
        nativeInsets(insets.getSystemWindowInsetLeft(), insets.getSystemWindowInsetTop(),
                insets.getSystemWindowInsetRight(), bar, bottom > bar ? bottom : 0);
    }

    /** Follows the keyboard as it slides. Its own class: it needs Android 11. */
    private static final class KeyboardAnimation extends WindowInsetsAnimation.Callback {
        private final View decor;
        boolean running;

        KeyboardAnimation(View decor) {
            super(DISPATCH_MODE_CONTINUE_ON_SUBTREE);
            this.decor = decor;
        }

        @Override public void onPrepare(WindowInsetsAnimation animation) {
            if ((animation.getTypeMask() & WindowInsets.Type.ime()) != 0) running = true;
        }

        @Override public WindowInsets onProgress(WindowInsets insets, List<WindowInsetsAnimation> animations) {
            if (running) reportInsets(insets);
            return insets;
        }

        @Override public void onEnd(WindowInsetsAnimation animation) {
            if ((animation.getTypeMask() & WindowInsets.Type.ime()) == 0) return;
            running = false;
            WindowInsets insets = decor.getRootWindowInsets();
            if (insets != null) reportInsets(insets);
        }
    }

    public void gpuiShowKeyboard(int keyboardType, long session) {
        runOnUiThread(() -> {
            if (input == null) {
                input = new InputProxy();
                input.setAlpha(0f);
                input.setPadding(0, 0, 0, 0);
                addContentView(input, new ViewGroup.LayoutParams(1, 1));
            }
            input.reset(session);
            int type = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE;
            switch (keyboardType) {
                case 1: type = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS; break;
                case 2: type = InputType.TYPE_CLASS_PHONE; break;
                case 3: type = InputType.TYPE_CLASS_NUMBER; break;
                case 4: type = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI; break;
                case 5: type = InputType.TYPE_CLASS_NUMBER | InputType.TYPE_NUMBER_FLAG_DECIMAL; break;
            }
            input.setInputType(type);
            input.setImeOptions(EditorInfo.IME_FLAG_NO_EXTRACT_UI);
            input.setFocusable(true);
            input.setFocusableInTouchMode(true);
            input.requestFocus();
            InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
            imm.restartInput(input);
            imm.showSoftInput(input, InputMethodManager.SHOW_IMPLICIT);
        });
    }

    public void gpuiHideKeyboard(long session) {
        runOnUiThread(() -> {
            if (input == null) return;
            input.reset(session);
            InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
            imm.hideSoftInputFromWindow(input.getWindowToken(), 0);
            // No field to type into: not focusable either, or Android gives it
            // focus again and brings the keyboard back on returning to the app.
            input.setFocusable(false);
        });
    }

    public void gpuiResetComposition(long session) {
        runOnUiThread(() -> {
            if (input == null) return;
            input.reset(session);
            ((InputMethodManager) getSystemService(INPUT_METHOD_SERVICE)).restartInput(input);
        });
    }

    private final class InputProxy extends EditText {
        private long session;
        private int depth;
        private boolean marked;
        /** Enter was pressed: tell Rust once the text before it has gone. */
        private boolean enter;

        InputProxy() {
            super(GpuiInputActivity.this);
            addTextChangedListener(new TextWatcher() {
                public void beforeTextChanged(CharSequence s, int start, int count, int after) {}
                public void onTextChanged(CharSequence s, int start, int before, int count) {}
                public void afterTextChanged(Editable text) {
                    // Hardware keyboards edit the widget directly, outside its
                    // InputConnection. IME mutations are batched by depth below.
                    if (depth == 0) { depth++; endEdit(); }
                }
            });
        }

        @Override public boolean onKeyDown(int code, KeyEvent event) {
            if (code == KeyEvent.KEYCODE_DEL && getText().length() == 0 && !marked) {
                nativeIme(session, 3, "", 1, 0);
                return true;
            }
            if (code == KeyEvent.KEYCODE_ENTER && !event.isShiftPressed()) {
                depth++;
                enter = true;
                endEdit();
                return true;
            }
            return super.onKeyDown(code, event);
        }

        void reset(long nextSession) {
            depth++;
            getText().clear();
            marked = false;
            enter = false;
            session = nextSession;
            depth = 0;
        }

        private void endEdit() {
            if (--depth != 0) return;
            Editable text = getText();
            boolean composing = BaseInputConnection.getComposingSpanStart(text) >= 0;
            if (composing || marked || text.length() > 0) {
                nativeIme(session, composing ? 0 : 1, text.toString(),
                        Math.max(0, Selection.getSelectionStart(text)),
                        Math.max(0, Selection.getSelectionEnd(text)));
                marked = composing;
                if (!composing) {
                    depth++;
                    text.clear();
                    depth--;
                }
            }
            if (enter) {
                enter = false;
                nativeIme(session, 5, "", 0, 0);
            }
        }

        @Override public boolean onKeyPreIme(int code, KeyEvent event) {
            if (code == KeyEvent.KEYCODE_BACK && event.getAction() == KeyEvent.ACTION_UP) {
                nativeIme(session, 4, "", 0, 0);
            }
            return super.onKeyPreIme(code, event);
        }

        @Override public InputConnection onCreateInputConnection(EditorInfo info) {
            InputConnection connection = super.onCreateInputConnection(info);
            if (connection == null) return null;
            final long connectionSession = session;
            return new InputConnectionWrapper(connection, false) {
                @Override public boolean beginBatchEdit() {
                    if (connectionSession != session) return false;
                    depth++;
                    return super.beginBatchEdit();
                }
                @Override public boolean endBatchEdit() {
                    if (connectionSession != session) return false;
                    boolean result = super.endBatchEdit();
                    if (depth > 0) endEdit();
                    return result;
                }
                @Override public boolean setComposingText(CharSequence text, int cursor) {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.setComposingText(text, cursor); }
                    finally { endEdit(); }
                }
                @Override public boolean setComposingRegion(int start, int end) {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.setComposingRegion(start, end); }
                    finally { endEdit(); }
                }
                @Override public boolean finishComposingText() {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.finishComposingText(); }
                    finally { endEdit(); }
                }
                @Override public boolean commitText(CharSequence text, int cursor) {
                    if (connectionSession != session) return false;
                    depth++;
                    if ("\n".contentEquals(text)) {
                        // The enter key. What it does is up to the field: a
                        // form submits, plain multi-line text breaks the line.
                        enter = true;
                        try { return super.finishComposingText(); }
                        finally { endEdit(); }
                    }
                    try { return super.commitText(text, cursor); }
                    finally { endEdit(); }
                }
                @Override public boolean setSelection(int start, int end) {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.setSelection(start, end); }
                    finally { endEdit(); }
                }
                @Override public boolean deleteSurroundingText(int before, int after) {
                    if (connectionSession != session) return false;
                    if (getText().length() == 0 && !marked) {
                        nativeIme(session, 2, "", before, after);
                        return true;
                    }
                    depth++;
                    try { return super.deleteSurroundingText(before, after); }
                    finally { endEdit(); }
                }
                @Override public boolean deleteSurroundingTextInCodePoints(int before, int after) {
                    if (connectionSession != session) return false;
                    if (getText().length() == 0 && !marked) {
                        nativeIme(session, 3, "", before, after);
                        return true;
                    }
                    depth++;
                    try { return super.deleteSurroundingTextInCodePoints(before, after); }
                    finally { endEdit(); }
                }
                @Override public boolean sendKeyEvent(KeyEvent event) {
                    if (connectionSession != session) return false;
                    if (event.getKeyCode() == KeyEvent.KEYCODE_DEL) {
                        if (event.getAction() == KeyEvent.ACTION_DOWN) deleteSurroundingText(1, 0);
                        return true;
                    }
                    if (event.getKeyCode() == KeyEvent.KEYCODE_ENTER) {
                        if (event.getAction() == KeyEvent.ACTION_DOWN) commitText("\n", 1);
                        return true;
                    }
                    // Keyboards built on Android's own (FUTO, HeliBoard) send
                    // digits as key presses. Keep them in order with the text.
                    int character = event.getUnicodeChar();
                    if (character >= ' ' && !event.isCtrlPressed() && !event.isMetaPressed()) {
                        if (event.getAction() == KeyEvent.ACTION_DOWN) {
                            commitText(new String(Character.toChars(character)), 1);
                        }
                        return true;
                    }
                    return super.sendKeyEvent(event);
                }
                @Override public boolean performEditorAction(int action) {
                    if (connectionSession != session) return false;
                    if (action == EditorInfo.IME_ACTION_DONE) {
                        finishComposingText();
                        nativeIme(session, 4, "", 0, 0);
                        return true;
                    }
                    return commitText("\n", 1);
                }
            };
        }
    }

    private static native void nativeIme(long session, int kind, String text, int start, int end);
    private static native void nativeInsets(int left, int top, int right, int bottom, int keyboard);
}
