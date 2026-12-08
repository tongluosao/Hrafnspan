package com.hrafnspan.mobile;

import android.content.Context;
import android.text.InputType;
import android.view.KeyEvent;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputConnectionWrapper;
import android.widget.EditText;

/** 隐藏的输入法接入口：输入法「已确认」的字符直接转发到被控端，本地不留文本。
 *  不能用可见输入框 + TextWatcher：拼音输入时 TextWatcher 会先收到组合中的字母（远端多打一串拼音），可见输入框还会把编辑现场搬到手机上、出现两个光标；所以拦截 InputConnection，只发 commitText。
 *  分工：字符（含中文/emoji）走 InputText 用 Unicode 注入、不依赖键盘布局；退格/回车/Esc 走虚拟键码；组合预览（setComposingText）一律丢弃。 */
final class ImeCatcher extends EditText {

    interface Listener {
        /** 已确认的一段文本（可能含多字符，例如一次上屏一个词组）。 */
        void onText(String text);

        /** 退格：一次删 count 个字符。 */
        void onBackspace(int count);

        void onEnter();

        void onEscape();

        boolean onNavigationKey(KeyEvent event);
    }

    private Listener listener;

    ImeCatcher(Context context) {
        super(context);
        // 视图本身 2x2 像素、全透明：IME 需要一个可聚焦的编辑控件，但用户不该看见它。
        setBackgroundColor(0x00000000);
        setTextColor(0x00000000);
        setHighlightColor(0x00000000);
        setCursorVisible(false);
        setSingleLine(false);
        // 必须保留普通文本类型：VISIBLE_PASSWORD 会关掉中文组合，拼音会被拆成单个字母直接发出去。
        setInputType(InputType.TYPE_CLASS_TEXT
                | InputType.TYPE_TEXT_FLAG_MULTI_LINE
                | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        setImeOptions(EditorInfo.IME_FLAG_NO_EXTRACT_UI | EditorInfo.IME_FLAG_NO_FULLSCREEN);
    }

    void setListener(Listener listener) {
        this.listener = listener;
    }

    /** 收起键盘时清掉本地残留（组合文本可能还留在 Editable 里）。 */
    void resetText() {
        android.text.Editable e = getText();
        if (e != null) {
            e.clear();
        }
    }

    @Override
    public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
        InputConnection base = super.onCreateInputConnection(outAttrs);
        if (base == null) {
            return null;
        }
        // 横屏时不弹出「全屏编辑」浮层，否则输入法会盖住整个画面。
        outAttrs.imeOptions |= EditorInfo.IME_FLAG_NO_EXTRACT_UI
                | EditorInfo.IME_FLAG_NO_FULLSCREEN;
        outAttrs.inputType = getInputType();
        return new InputConnectionWrapper(base, true) {
            @Override
            public boolean commitText(CharSequence text, int newCursorPosition) {
                deliver(text == null ? "" : text.toString());
                return true;
            }

            @Override
            public boolean setComposingText(CharSequence text, int newCursorPosition) {
                // 组合中的拼音/笔画只是预览，不是用户确认的内容。
                return true;
            }

            @Override
            public boolean setComposingRegion(int start, int end) {
                return true;
            }

            @Override
            public boolean finishComposingText() {
                return true;
            }

            @Override
            public boolean deleteSurroundingText(int beforeLength, int afterLength) {
                if (beforeLength > 0 && listener != null) {
                    listener.onBackspace(beforeLength);
                }
                return true;
            }

            @Override
            public boolean deleteSurroundingTextInCodePoints(int beforeLength, int afterLength) {
                if (beforeLength > 0 && listener != null) {
                    listener.onBackspace(beforeLength);
                }
                return true;
            }

            @Override
            public boolean sendKeyEvent(KeyEvent event) {
                int keyCode = RemoteKeyMap.resolveKeyCode(event.getKeyCode(), event.getScanCode());
                if (listener != null && RemoteKeyMap.isArrow(keyCode)) {
                    return listener.onNavigationKey(event);
                }
                if (event.getAction() == KeyEvent.ACTION_DOWN && listener != null) {
                    switch (event.getKeyCode()) {
                        case KeyEvent.KEYCODE_ENTER:
                        case KeyEvent.KEYCODE_NUMPAD_ENTER:
                            listener.onEnter();
                            return true;
                        case KeyEvent.KEYCODE_DEL:
                            listener.onBackspace(1);
                            return true;
                        case KeyEvent.KEYCODE_ESCAPE:
                            listener.onEscape();
                            return true;
                        default:
                            break;
                    }
                }
                // 其余按键不再交给本地输入框：本地不留任何内容。
                return true;
            }
        };
    }

    /** 按换行拆段：换行翻成 Enter 键，其余按文本发。 */
    private void deliver(String text) {
        if (listener == null || text.isEmpty()) {
            return;
        }
        int start = 0;
        for (int i = 0; i < text.length(); i++) {
            char c = text.charAt(i);
            if (c == '\n' || c == '\r') {
                if (i > start) {
                    listener.onText(text.substring(start, i));
                }
                listener.onEnter();
                start = i + 1;
            }
        }
        if (start < text.length()) {
            listener.onText(text.substring(start));
        }
    }
}
