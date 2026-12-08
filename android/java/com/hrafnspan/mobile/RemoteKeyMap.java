package com.hrafnspan.mobile;

import android.view.KeyEvent;

/** Android keys to Windows virtual keys and PS/2 scan codes. */
public final class RemoteKeyMap {
    private RemoteKeyMap() {}
    static int resolveKeyCode(int keyCode, int scan) {
        if (keyCode != KeyEvent.KEYCODE_UNKNOWN) return keyCode;
        // Some vendor keyboard layouts leave the Linux navigation scan unmapped.
        switch (scan) {
            case 103: return KeyEvent.KEYCODE_DPAD_UP;
            case 105: return KeyEvent.KEYCODE_DPAD_LEFT;
            case 106: return KeyEvent.KEYCODE_DPAD_RIGHT;
            case 108: return KeyEvent.KEYCODE_DPAD_DOWN;
            default: return keyCode;
        }
    }

    static boolean isArrow(int keyCode) {
        return keyCode == KeyEvent.KEYCODE_DPAD_UP || keyCode == KeyEvent.KEYCODE_DPAD_DOWN
                || keyCode == KeyEvent.KEYCODE_DPAD_LEFT || keyCode == KeyEvent.KEYCODE_DPAD_RIGHT;
    }
    public static int virtualKey(int keyCode) {
        if (keyCode >= KeyEvent.KEYCODE_A && keyCode <= KeyEvent.KEYCODE_Z) {
            return 0x41 + (keyCode - KeyEvent.KEYCODE_A);
        }
        if (keyCode >= KeyEvent.KEYCODE_0 && keyCode <= KeyEvent.KEYCODE_9) {
            return 0x30 + (keyCode - KeyEvent.KEYCODE_0);
        }
        if (keyCode >= KeyEvent.KEYCODE_F1 && keyCode <= KeyEvent.KEYCODE_F12) {
            return 0x70 + (keyCode - KeyEvent.KEYCODE_F1);
        }
        if (keyCode >= KeyEvent.KEYCODE_NUMPAD_0 && keyCode <= KeyEvent.KEYCODE_NUMPAD_9) {
            return 0x60 + (keyCode - KeyEvent.KEYCODE_NUMPAD_0);
        }
        switch (keyCode) {
            case KeyEvent.KEYCODE_ENTER:
            case KeyEvent.KEYCODE_NUMPAD_ENTER:
                return 0x0D;
            case KeyEvent.KEYCODE_DEL:
                return 0x08;
            case KeyEvent.KEYCODE_TAB:
                return 0x09;
            case KeyEvent.KEYCODE_ESCAPE:
                return 0x1B;
            case KeyEvent.KEYCODE_SPACE:
                return 0x20;
            case KeyEvent.KEYCODE_FORWARD_DEL:
                return 0x2E;
            case KeyEvent.KEYCODE_INSERT:
                return 0x2D;
            case KeyEvent.KEYCODE_MOVE_HOME:
                return 0x24;
            case KeyEvent.KEYCODE_MOVE_END:
                return 0x23;
            case KeyEvent.KEYCODE_PAGE_UP:
                return 0x21;
            case KeyEvent.KEYCODE_PAGE_DOWN:
                return 0x22;
            case KeyEvent.KEYCODE_DPAD_LEFT:
                return 0x25;
            case KeyEvent.KEYCODE_DPAD_UP:
                return 0x26;
            case KeyEvent.KEYCODE_DPAD_RIGHT:
                return 0x27;
            case KeyEvent.KEYCODE_DPAD_DOWN:
                return 0x28;
            case KeyEvent.KEYCODE_CTRL_LEFT:
                return 0xa2;
            case KeyEvent.KEYCODE_CTRL_RIGHT:
                return 0xa3;
            case KeyEvent.KEYCODE_SHIFT_LEFT:
                return 0xa0;
            case KeyEvent.KEYCODE_SHIFT_RIGHT:
                return 0xa1;
            case KeyEvent.KEYCODE_ALT_LEFT:
                return 0xa4;
            case KeyEvent.KEYCODE_ALT_RIGHT:
                return 0xa5;
            case KeyEvent.KEYCODE_META_LEFT:
                return 0x5B;
            case KeyEvent.KEYCODE_META_RIGHT:
                return 0x5C;
            case KeyEvent.KEYCODE_MENU: return 0x5d;
            case KeyEvent.KEYCODE_NUM_LOCK: return 0x90;
            case KeyEvent.KEYCODE_SCROLL_LOCK: return 0x91;
            case KeyEvent.KEYCODE_SYSRQ: return 0x2c;
            case KeyEvent.KEYCODE_BREAK: return 0x13;
            case KeyEvent.KEYCODE_NUMPAD_DIVIDE: return 0x6f;
            case KeyEvent.KEYCODE_NUMPAD_MULTIPLY: return 0x6a;
            case KeyEvent.KEYCODE_NUMPAD_SUBTRACT: return 0x6d;
            case KeyEvent.KEYCODE_NUMPAD_ADD: return 0x6b;
            case KeyEvent.KEYCODE_NUMPAD_DOT: return 0x6e;
            case KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE: return 0xb3;
            case KeyEvent.KEYCODE_MEDIA_STOP: return 0xb2;
            case KeyEvent.KEYCODE_MEDIA_NEXT: return 0xb0;
            case KeyEvent.KEYCODE_MEDIA_PREVIOUS: return 0xb1;
            case KeyEvent.KEYCODE_CAPS_LOCK:
                return 0x14;
            case KeyEvent.KEYCODE_MINUS:
                return 0xBD;
            case KeyEvent.KEYCODE_EQUALS:
                return 0xBB;
            case KeyEvent.KEYCODE_LEFT_BRACKET:
                return 0xDB;
            case KeyEvent.KEYCODE_RIGHT_BRACKET:
                return 0xDD;
            case KeyEvent.KEYCODE_BACKSLASH:
                return 0xDC;
            case KeyEvent.KEYCODE_SEMICOLON:
                return 0xBA;
            case KeyEvent.KEYCODE_APOSTROPHE:
                return 0xDE;
            case KeyEvent.KEYCODE_GRAVE:
                return 0xC0;
            case KeyEvent.KEYCODE_COMMA:
                return 0xBC;
            case KeyEvent.KEYCODE_PERIOD:
                return 0xBE;
            case KeyEvent.KEYCODE_SLASH:
                return 0xBF;
            default:
                return 0;
        }
    }

    /** Android scan codes use Linux evdev numbering; E0 keys differ from Windows PS/2. */
    public static int scanCode(int keyCode, int rawScan) {
        switch (keyCode) {
            case KeyEvent.KEYCODE_CTRL_RIGHT: return 0x1d;
            case KeyEvent.KEYCODE_ALT_RIGHT: return 0x38;
            case KeyEvent.KEYCODE_NUMPAD_ENTER: return 0x1c;
            case KeyEvent.KEYCODE_NUMPAD_DIVIDE: return 0x35;
            case KeyEvent.KEYCODE_MOVE_HOME: return 0x47;
            case KeyEvent.KEYCODE_MOVE_END: return 0x4f;
            case KeyEvent.KEYCODE_PAGE_UP: return 0x49;
            case KeyEvent.KEYCODE_PAGE_DOWN: return 0x51;
            case KeyEvent.KEYCODE_INSERT: return 0x52;
            case KeyEvent.KEYCODE_FORWARD_DEL: return 0x53;
            case KeyEvent.KEYCODE_DPAD_LEFT: return 0x4b;
            case KeyEvent.KEYCODE_DPAD_RIGHT: return 0x4d;
            case KeyEvent.KEYCODE_DPAD_UP: return 0x48;
            case KeyEvent.KEYCODE_DPAD_DOWN: return 0x50;
            case KeyEvent.KEYCODE_META_LEFT: return 0x5b;
            case KeyEvent.KEYCODE_META_RIGHT: return 0x5c;
            case KeyEvent.KEYCODE_MENU: return 0x5d;
            case KeyEvent.KEYCODE_SYSRQ: return 0x37;
            case KeyEvent.KEYCODE_BREAK: return 0;
            default: return rawScan > 0 && rawScan <= 88 ? rawScan : 0;
        }
    }

    /** 需要 KEYEVENTF_EXTENDEDKEY 的键（方向键、编辑键、右 Ctrl/Alt、小键盘回车）。 */
    public static boolean extended(int keyCode) {
        switch (keyCode) {
            case KeyEvent.KEYCODE_DPAD_LEFT:
            case KeyEvent.KEYCODE_DPAD_UP:
            case KeyEvent.KEYCODE_DPAD_RIGHT:
            case KeyEvent.KEYCODE_DPAD_DOWN:
            case KeyEvent.KEYCODE_MOVE_HOME:
            case KeyEvent.KEYCODE_MOVE_END:
            case KeyEvent.KEYCODE_PAGE_UP:
            case KeyEvent.KEYCODE_PAGE_DOWN:
            case KeyEvent.KEYCODE_INSERT:
            case KeyEvent.KEYCODE_FORWARD_DEL:
            case KeyEvent.KEYCODE_CTRL_RIGHT:
            case KeyEvent.KEYCODE_ALT_RIGHT:
            case KeyEvent.KEYCODE_NUMPAD_ENTER:
            case KeyEvent.KEYCODE_NUMPAD_DIVIDE:
            case KeyEvent.KEYCODE_META_LEFT:
            case KeyEvent.KEYCODE_META_RIGHT:
            case KeyEvent.KEYCODE_MENU:
            case KeyEvent.KEYCODE_SYSRQ:
                return true;
            default:
                return false;
        }
    }

}
