package com.hrafnspan.mobile;

import android.app.Activity;
import android.app.Dialog;
import android.content.ClipData;
import android.content.ContentValues;
import android.content.Intent;
import android.content.SharedPreferences;
import android.database.Cursor;
import android.net.Uri;
import android.provider.OpenableColumns;
import android.graphics.Bitmap;
import android.graphics.Color;
import android.graphics.drawable.ColorDrawable;
import android.graphics.drawable.GradientDrawable;
import android.text.Editable;
import android.text.InputType;
import android.text.TextWatcher;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.PixelCopy;
import android.view.PointerIcon;
import android.provider.MediaStore;
import android.os.SystemClock;

import com.hrafnspan.mobile.input.CaptureSwitches;
import com.hrafnspan.mobile.input.PalmGuard;
import com.hrafnspan.mobile.input.PenCapture;
import com.hrafnspan.mobile.input.TouchCapture;
import com.hrafnspan.mobile.input.TouchMapper;
import com.hrafnspan.mobile.input.ViewportGeometry;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.inputmethod.InputMethodManager;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowManager;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import android.widget.TextView;

import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;

/** 控制端主界面：全屏 Surface 出画，顶部一行状态，触摸直接映射成被控端鼠标。 */
public class MainActivity extends Activity
        implements SurfaceHolder.Callback, DecoderLoop.Listener,
        androidx.lifecycle.LifecycleOwner,
        androidx.lifecycle.ViewModelStoreOwner,
        androidx.savedstate.SavedStateRegistryOwner {
    private static final String TAG = "Hrafnspan";
    private static final String DEFAULT_ADDR = "127.0.0.1:9000";
    private final OfflineReturnDialog offlineReturnDialog = new OfflineReturnDialog();
    private final WindowsSessionDialog windowsSessionDialog = new WindowsSessionDialog();

    private SurfaceView surfaceView;
    private TextView statusView;
    /** 工具条整行：可收起，收起来后只留左上角一个「⋯」把手。 */
    private android.widget.LinearLayout toolBar;
    /** 收起工具条之后的把手。 */
    private TextView uiToggle;
    /** 连接信息面板（地址/编码/码率/时长），默认隐藏。 */
    private TextView infoPanel;
    private boolean uiHidden;
    private boolean infoVisible;
    /** 本次连接开始的时刻，用来显示会话时长。 */
    private long sessionStartMs;
    /** 被控端声音的播放端；拿到 AudioFormat 之后才建。 */
    private AudioPlayer audioPlayer;
    private boolean soundOn;
    private TextView soundToggle;
    private final int[] audioFmt = new int[2];
    private final Stats stats = new Stats();
    private long handle;
    private DecoderLoop decoder;
    /** [decoder] 绑定的会话句柄：句柄一变必须停旧线程、按新句柄重建。 */
    private long decoderHandle;
    /** Surface 是否可用：由 surfaceCreated/surfaceDestroyed 维护，重建解码线程前要检查。 */
    private boolean surfaceReady;
    /** 解码器策略：hardware（默认）/ software / auto，来自 --es decoder；重连沿用。 */
    private String connDecoder = DecoderLoop.MODE_HARDWARE;
    /** 编码：h264（默认）/ raw；切换只让 Rust 侧重握手，界面与设置不重置。 */
    private String connCodec = SessionDefaults.CODEC_H264;
    private final Handler ui = new Handler(Looper.getMainLooper());

    private int videoWidth;
    private int videoHeight;
    /** 黑边兜底转发只打一次日志：真机上每帧都打会把 logcat 冲掉。 */
    private boolean bandTouchLogged;

    // ---- 断线重连 ----
    // 只做「同一目标重试」：参数在首次连接时存下，退避封顶 8 秒。
    private String connAddr;
    private String connPair;
    /** 账号会话下发的短期中继；空地址表示沿用设置页的直连/长期中继配置。 */
    private String connRelayAddr;
    private String connRelayRoom;
    private String connRelayToken;
    /** 连接码原文；只用于第一次拨号，用掉或失败即置空（见 startSession）。 */
    private String connCode;
    /** 入口页挑出来的地址：连接码路径下先拨它，避免先撞上码里本机 TUN 的地址。 */
    private String connHint;
    private boolean allowPresence = true;
    private String connDir;
    private int connFps = 60;
    private int connKbps = 8000;
    private int connTls = 2;
    // ---- 首次连接指纹确认（TOFU）----
    /** 本次会话是否已通过指纹确认；false 时即使进入串流也不跑剪贴板/麦克风等外发动作。 */
    private boolean trustConfirmed;
    /** 确认框是否已弹出：statusTick 每 500ms 一拍，不能重复弹同一个框。 */
    private boolean trustPrompting;
    /** 待确认的对端指纹（用户点「信任」时写盘的那一个）。 */
    private String trustActual = "";
    /** 自动化入口：--ez autoTrust true 时首次连接直接信任（指纹变化仍要弹框）。只活在本进程。 */
    private boolean autoTrust;
    /** 本次会话是否已把对端自报设备名写进本地记录：每段会话只写一次，避免每拍落盘。 */
    private boolean peerNameRecorded;
    private int reconnectAttempt;
    /** 本次会话是否已经问过显示器列表（进入串流后只问一次）。 */
    private boolean loggedOutputs;
    /** 模式表轮询次数（被控端枚举慢，需要重试）。 */
    private int modesPolls;

    private boolean reconnecting;
    private boolean userClosed;
    /** 设置里的断线自动重连开关（默认开）；掉线时决定排不排重连。 */
    private boolean autoReconnect = ReconnectPolicy.DEFAULT_ENABLED;
    /** 关掉自动重连后只提示一次：状态机每 250ms 回调，不能把同一句日志刷成瀑布。 */
    private boolean reconnectStopped;

    // ---- 上传速率显示：上一拍的文件名/已发送字节/时间，换文件或结束就清空 ----
    private String lastSentName = "";
    private long lastSentBytes;
    /** 上一拍传输是否在进行中：用来识别「刚结束」这一拍，好收面板/给结论。 */
    private boolean transferWasActive;
    private long lastSentAtMs;

    // ---- 剪贴板同步：lastClipSent 防回发自己发出的内容，lastClipApplied 防刚写入的内容回弹 ----
    private boolean clipboardSync;
    /** 剪贴板图片的直读缓冲：按需扩到最大一张图的大小，避免每帧分配。 */
    private java.nio.ByteBuffer clipImgBuf;
    /** 上一次发出去的剪贴板图片 URI：同一个 URI 只发一次（否则每 500ms 重发一遍 8 MB）。 */
    private String lastClipImgUri;
    /** 正在解码/发送图片，防止上一张还没发完又叠一张。 */
    private boolean clipImgBusy;
    /** 是否已拿到本机剪贴板真值：Android 10 起后台读为 null，未拿到就记基线会把旧内容误发出去。 */
    private boolean clipBaselineReady;
    private TextView clipToggle;
    /** 自动化入口：--es clipSend 文本，连上后立刻发一次（冒烟脚本用它验证上行）。 */
    private String pendingClip;
    private String lastClipSent = "";
    private String lastClipApplied = "";

    /** 输入法在屏底占掉的高度（像素）：从可用高度扣除，画面整体缩到键盘上方。 */
    private int imeBottomPx;
    private int touchX;
    private int touchY;

    /** 触摸语义翻译器：纯 Kotlin 实现，单测覆盖（见 android/src/test）。 */
    private TouchMapper inputMapper;
    /** 原始触摸/手写笔采集器：打开时手指与笔走独立流；绑着会话句柄，重连/尺寸变化后重建。 */
    private TouchCapture touchCapture;
    private PenCapture penCapture;
    /** 采集器当前绑定的句柄与尺寸：只有四者一致才复用，否则重建。 */
    private long captureHandle;
    private int captureViewW;
    private int captureViewH;
    private int captureVideoW;
    private int captureVideoH;
    /** 「尺寸没就绪」只报一次日志，避免 statusTick 每拍刷屏。 */
    private boolean loggedInputWait;
    /** 触控板模式（相对移动）还是直接触摸（Windows 触摸屏手感）。 */
    private boolean touchpadMode;
    /** 会话前台通过无障碍转发系统交付的外接按键。 */
    private boolean keyboardCapture;
    private boolean remoteKeysResumed;
    private final RemoteKeyRouter remoteKeys = new RemoteKeyRouter((down, vk, scan, extended) ->
            handle != 0 && Native.sendInput(handle, down ? 4 : 5, vk, scan, extended ? 1 : 0) == 0);
    private final RemoteInputService.KeyHandler accessibilityKeys = new RemoteInputService.KeyHandler() {
        @Override public boolean onKey(KeyEvent event) {
            int key = RemoteKeyMap.resolveKeyCode(event.getKeyCode(), event.getScanCode());
            return keyboardCapture && !typingMode && remoteKeyContext()
                    && mapKey(key) != 0 && forwardRemoteKey(event);
        }
        @Override public void release() { releaseRemoteKeys(); }
    };
    private final android.hardware.input.InputManager.InputDeviceListener keyboardDevices =
            new android.hardware.input.InputManager.InputDeviceListener() {
                @Override public void onInputDeviceAdded(int id) { }
                @Override public void onInputDeviceChanged(int id) { remoteKeys.releaseDevice(id); }
                @Override public void onInputDeviceRemoved(int id) { remoteKeys.releaseDevice(id); }
            };
    /** 外接鼠标捕获：开启后系统指针不动，相对位移全部转发给被控端。 */
    private boolean mouseCapture;
    private boolean showRemoteCursor;
    private RemoteCursorView remoteCursorView;
    private int hintedStreamFps;
    private final Runnable remoteCursorTick = new Runnable() {
        @Override public void run() {
            if (remoteCursorView != null) {
                if (showRemoteCursor && stats.state == 2) {
                    remoteCursorView.update(handle, videoWidth, videoHeight);
                } else {
                    remoteCursorView.clear();
                }
            }
            int interval = netStats.appliedFps > 60 ? 8 : 16;
            ui.postDelayed(this, showRemoteCursor ? interval : 100);
        }
    };
    /** 远端光标位置（用**桌面像素**记，按钮与滚轮事件都带这个坐标）。 */
    private int remoteCursorX = 32;
    private int remoteCursorY = 24;
    /** 粘滞修饰键位掩码：点一下 Ctrl/Alt/Shift/Win，再点下一个键就带上它。 */
    private int stickyMods;
    private static final int MOD_CTRL = 1;
    private static final int MOD_SHIFT = 2;
    private static final int MOD_ALT = 4;
    private static final int MOD_WIN = 8;
    private TextView modeToggle;
    private TextView keyboardCaptureToggle;
    private TextView mouseCaptureToggle;
    private TextView stickyCtrl;
    private TextView stickyShift;
    private TextView stickyAlt;
    private TextView stickyWin;
    private SharedPreferences prefs;

    // ---- 传输断点恢复 ----
    /** 未完成传输的记录（SharedPreferences 里一个键，见 PendingTransferStore）。 */
    private PendingTransferStore pendingStore;
    /** 当前这次传输对应的记录；为空表示没有在记（也没得清）。 */
    private PendingTransfer activePending;
    /** 当前这次拉取对应的记录：下载的名字/大小只有 Rust 侧的接收器知道。 */
    private PendingTransfer activePull;
    /** 状态行的一次性提示（「已下载到…」这类）：挂几秒自己撤掉，不另造控件。 */
    private String noticeLine = "";
    /** 上面那条提示的失效时刻。 */
    private long noticeUntilMs;
    /** 上一次判过方向的传输失败（文件名|错误正文）：同一段失败状态每拍都要显示，方向只判一次。 */
    private String transferFailKey = "";
    private String transferFailText = "";
    /** API 28 及以下：等用户在权限弹窗点「允许」后再落「下载」的那份文件。 */
    private File pendingLegacyPublish;
    private String pendingLegacyPublishName;
    /** 本轮串流是否已经弹过「继续」提示：断线重连后可以再问一次。 */
    private boolean resumePrompted;
    /** 提示框是否正开着（每 500 ms 一拍，不能重复弹）。 */
    private boolean resumeDialogOpen;
    /** 上次把进度写回 SharedPreferences 的时刻，按秒节流。 */
    private long lastPendingSyncMs;
    /** 目录上传的总字节与已完成字节，用来给整棵树的记录写进度。 */
    private long dirBytesTotal;
    private long dirBytesDone;
    /** 自动化入口：--ez autoResume true 时，「继续」提示弹出后自动点继续（真机点坐标不可靠）。 */
    private boolean autoResume;

    /** 目录选择器返回码：整棵树的文件依次拷进 cache 再按相对目录发出去。 */
    private static final int REQ_PICK_TREE = 0x0F12;

    /** 文件选择器返回码：选中后拷贝到 cache 再交给 Rust（跨进程只认真实路径）。 */
    private static final int REQ_PICK_FILE = 0x0F11;

    /** 「发送文件」多选返回码：一次最多 [MAX_SEND_FILES] 个，按选择顺序排队发。 */
    private static final int REQ_PICK_FILES = 0x0F13;
    /** API 28 及以下写入公共「下载」目录的权限请求码（Android 10+ 走 MediaStore，不需要权限）。 */
    private static final int REQ_WRITE_DOWNLOADS = 0x0F14;
    /** 自动化/分享入口：启动时带的本地文件，连上后自动上传。 */
    private String pendingSend;
    /** 待发送的剪贴板图片路径（自动化入口用）。 */
    private String pendingClipImage;

    /** 自动化入口：待上传的本地目录（相对 filesDir 或绝对路径），连上后立即整棵树上行。 */
    private String pendingTree;

    /** 麦克风上行：null 表示没开。开关只看用户意图，重连后自动恢复。 */
    private AudioCapture micCapture;
    private boolean micOn;

    // ---- 会话录制 ----
    /** 是否正在录（会话线程是权威，这里只是镜像，每拍从 recordState 同步）。 */
    private boolean recOn;
    /** 正在写的私有文件（.h264）；停止收尾后 recordState 会给出 .mp4 路径。 */
    private String recPath;
    /** 最近一次保存到相册的录像 Uri（「回放录像」用它，file:// 在 targetSdk 24+ 会抛 FileUriExposed）。 */
    private String lastRecUri;
    /** 最近一次成功保存的录像在私有目录里的路径（回放失败时的兜底提示）。 */
    private String lastRecPath;
    private long recStartedMs;
    /** 本次录制是否真的收到了音频包（决定时长后面是否显示「含声音」）。 */
    private boolean recHasAudio;
    /** 音频侧提示：超限、没收到包、丢包。停录时原样告诉用户，别让人猜为什么没声音。 */
    private String recNote = "";
    /** 自动化入口：连上后录多少毫秒自动停（0 表示不自动）。 */
    private long autoRecordMs;
    /** 自动化录制是否已经启动过（只触发一次，避免每拍都开一段）。 */
    private boolean autoRecordStarted;
    private TextView micToggle;

    /** 目录上传队列：每项 {本地 cache 路径, 相对树根的父目录}；串行发，同一时刻只允许一个传输。 */
    private final java.util.ArrayList<String[]> uploadQueue = new java.util.ArrayList<>();
    /** 队列总数与已完成数，状态条上显示「目录 3/12」。 */
    private int dirTotal;
    private int dirDone;
    /** 目录上传线程；同一时刻只允许一个（重复点「目录」会先取消上一次）。 */
    private Thread uploadThread;

    /** 一次「发送文件」最多选几个：再多用户也来不及看进度，队列还会拖很久。 */
    private static final int MAX_SEND_FILES = 10;

    /** 单个文件超过这个大小就先问一句（移动网络下顺带提示流量）。 */
    private static final long LARGE_FILE_BYTES = 200L * 1024 * 1024;

    /** 「取消排队」标记：只停还没开始的那几份，正在传的那一份会传完（协议里没有中途掐断）。 */
    private volatile boolean sendCancel;

    /** 批量发送线程是否在跑：浮层据此决定要不要显示「取消排队」。 */
    private volatile boolean sendQueueActive;

    /** 输入法接入口：只转发「候选上屏」的字符，本地不留文本（远端才是编辑现场）。 */
    private ImeCatcher textInput;
    private TextView keyboardToggle;
    private FrameLayout rootLayout;
    private FrameLayout.LayoutParams inputParams;
    /** 首次打开键盘时提示一次「输入直接发到对方」。 */
    private boolean imeHintShown;

    /** Compose 浮层要 ViewTreeLifecycleOwner；原生 Activity 没有，这里自建最小 LifecycleRegistry。 */
    private final androidx.lifecycle.LifecycleRegistry lifecycleRegistry =
            new androidx.lifecycle.LifecycleRegistry(this);

    /** ComposeView 还要求 ViewModelStore 与 SavedStateRegistry，同样自己补一份最小的。 */
    private final androidx.lifecycle.ViewModelStore viewModelStore =
            new androidx.lifecycle.ViewModelStore();
    private final androidx.savedstate.SavedStateRegistryController savedStateController =
            androidx.savedstate.SavedStateRegistryController.create(this);

    @Override
    public androidx.lifecycle.Lifecycle getLifecycle() {
        return lifecycleRegistry;
    }

    @Override
    public androidx.lifecycle.ViewModelStore getViewModelStore() {
        return viewModelStore;
    }

    @Override
    public androidx.savedstate.SavedStateRegistry getSavedStateRegistry() {
        return savedStateController.getSavedStateRegistry();
    }

    /** 会话页浮层（Compose）：顶部胶囊、底部状态、菜单/信息/画质面板。 */
    private androidx.compose.ui.platform.ComposeView overlay;
    /** 最近一拍的链路颜色：0 正常、1 降级、2 中断（浮层指示点用）。 */
    private int lastQualityColor = 2;

    // 先结束输入和串流，再让首页接管触摸。
    @Override
    public void finish() {
        if (isFinishing()) return;
        long closingAt = SystemClock.uptimeMillis();
        userClosed = true;
        ui.removeCallbacks(statusTick);
        ui.removeCallbacks(reconnectTask);
        ui.removeCallbacks(tickTask);
        resetInputModeOnExit();
        teardownSession();
        SessionReturnTouchGuard.arm(closingAt, SystemClock.uptimeMillis());
        super.finish();
        overridePendingTransition(android.R.anim.fade_in, android.R.anim.fade_out);
    }

    @Override
    public boolean dispatchTouchEvent(MotionEvent event) {
        if (userClosed || isFinishing()) return true;
        return super.dispatchTouchEvent(event);
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        hideSystemBars();
        savedStateController.performRestore(savedInstanceState);
        lifecycleRegistry.handleLifecycleEvent(androidx.lifecycle.Lifecycle.Event.ON_CREATE);

        // 解码器策略要在 Surface 创建之前定好：surfaceCreated 里会立刻建 DecoderLoop。
        connDecoder = normalizeDecoder(getIntent().getStringExtra("decoder"));
        prefs = getSharedPreferences("hrafnspan", MODE_PRIVATE);
        // 会话页可能被 adb/通知直接拉起，这里再下发一次连接策略（幂等）。
        ConnectRace.INSTANCE.sendFromSettings(new SettingsStore(new SharedPrefsStore(prefs)));
        // 中继/打洞同样在进程启动时下发（见 RelayConfig）：会话页直连被拉起时也要带上。
        RelayConfig.INSTANCE.sendFromSettings(new SettingsStore(new SharedPrefsStore(prefs)));
        updateStatusPrefs();
        // 编码同样要在 connect 之前定好（Native.setCodec 在 startSession 里先于 connect）。
        connCodec = SessionDefaults.Companion.normalizeCodec(
                getIntent().hasExtra("codec")
                        ? getIntent().getStringExtra("codec")
                        : prefs.getString(SettingsStore.KEY_CODEC, SessionDefaults.CODEC_H264));
        // 断点恢复的记录和设置放同一个 prefs：卸载即清，不需要单独备份策略。
        pendingStore = new PendingTransferStore(new SharedPrefsStore(prefs));
        // 自动化入口：清掉上次未传完的记录；独立对话框会吃掉后续 adb 按键。
        if (getIntent().getBooleanExtra("clearPending", false)) {
            pendingStore.clear();
            Log.i(TAG, "已清空未完成传输记录（自动化）");
        }
        autoResume = getIntent().getBooleanExtra("autoResume", false);
        autoReconnect = prefs.getBoolean(SettingsStore.KEY_AUTO_RECONNECT, ReconnectPolicy.DEFAULT_ENABLED);
        touchpadMode = prefs.getBoolean("touchpad", false);
        new java.io.File(getFilesDir(), "keys.log").delete();
        keyboardCapture = prefs.getBoolean("keyboard.capture", false);
        mouseCapture = prefs.getBoolean("mouse.capture", false);
        showRemoteCursor = prefs.getBoolean("session.showRemoteCursor", true);
        SessionUi.INSTANCE.setShowRemoteCursor(showRemoteCursor);
        // 剪贴板默认开（远程桌面核心诉求），也是唯一带内容出本机的通道，故留一键关闭。
        clipboardSync = prefs.getBoolean("clipboard.sync", true);
        soundOn = prefs.getBoolean("sound.on", true);
        // 麦克风默认关：避免默认开麦和常驻麦克风指示。
        micOn = prefs.getBoolean("mic.on", false);
        lastRecUri = prefs.getString("rec.uri", "");
        lastRecPath = prefs.getString("rec.path", "");
        inputMapper = new TouchMapper(inputSink);
        inputMapper.setMode(touchpadMode ? TouchMapper.Mode.TOUCHPAD : TouchMapper.Mode.DIRECT);
        inputMapper.setGain(prefs.getFloat("touchpad.gain", 1.6f));
        inputMapper.setLongPressMs(prefs.getLong("longpress.ms", 500L));
        ui.postDelayed(tickTask, 16);

        FrameLayout root = new FrameLayout(this);
        surfaceView = new SurfaceView(this);
        surfaceView.setFocusableInTouchMode(true);
        updateVideoPointerIcon();
        surfaceView.setOnHoverListener((view, event) -> {
            if (!isExternalMouse(event)) return false;
            forwardAbsoluteMouse(event);
            return true;
        });
        surfaceView.setOnGenericMotionListener((view, event) ->
                isExternalMouse(event) && forwardAbsoluteMouse(event));
        surfaceView.getHolder().addCallback(this);
        surfaceView.setOnTouchListener(new View.OnTouchListener() {
            @Override
            public boolean onTouch(View v, MotionEvent event) {
                if (isExternalMouse(event)) return forwardAbsoluteMouse(event);
                // 摸画面就退出打字模式，否则物理键盘按键会被当成文本灌进远端。
                if (event.getActionMasked() == MotionEvent.ACTION_DOWN && typingMode) {
                    setTypingMode(false);
                }
                return forwardTouch(event);
            }
        });
        surfaceView.setOnCapturedPointerListener(new View.OnCapturedPointerListener() {
            @Override
            public boolean onCapturedPointer(View view, MotionEvent event) {
                return forwardCapturedPointer(event);
            }
        });
        // 黑底：画面按比例缩放后两侧/上下留出的就是它，不能让窗口主题色漏出来。
        root.setBackgroundColor(Color.BLACK);
        root.addView(surfaceView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        remoteCursorView = new RemoteCursorView(this, surfaceView);
        root.addView(remoteCursorView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        // SurfaceView 只覆盖视频区，黑边上的手指到不了它的 OnTouchListener：这里把坐标换算回视频区转发。
        // 只在原始触摸开启时兜底；越界部分由 ViewportGeometry 夹进画面。
        root.setOnTouchListener(new View.OnTouchListener() {
            @Override
            public boolean onTouch(View v, MotionEvent event) {
                if (isExternalMouse(event) || surfaceView == null
                        || touchCapture == null || !touchCapture.getEnabled()) {
                    return false;
                }
                MotionEvent mapped = MotionEvent.obtain(event);
                mapped.offsetLocation(-surfaceView.getLeft(), -surfaceView.getTop());

                if (!bandTouchLogged && event.getActionMasked() == MotionEvent.ACTION_DOWN) {
                    bandTouchLogged = true;
                    Log.i(TAG, "黑边触摸进入链路 x=" + (int) mapped.getX() + " y=" + (int) mapped.getY()
                            + "（视频区 " + surfaceView.getWidth() + "x" + surfaceView.getHeight() + "）");
                }
                boolean handled = forwardTouch(mapped);
                mapped.recycle();
                return handled;
            }
        });

        statusView = new TextView(this);
        statusView.setTextColor(0xEEFFFFFF);
        statusView.setTextSize(11);
        statusView.setBackground(pill(0x99101216, 0x22FFFFFF));
        statusView.setPadding(dp(12), dp(6), dp(12), dp(6));
        // 状态条贴底、两侧留边：顶部留给工具条，两者半透明叠在一起会糊掉数字。
        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        lp.gravity = Gravity.BOTTOM | Gravity.CENTER_HORIZONTAL;
        lp.bottomMargin = dp(8);
        root.addView(statusView, lp);
        // 断点续传不弹「上次未完成」：记录由 PendingTransferStore 静默保留。

        setContentView(root);
        // ComposeView 顺着视图树找 LifecycleOwner，不设会抛 ViewTreeLifecycleOwner not found。
        androidx.lifecycle.ViewTreeLifecycleOwner.set(root, this);
        androidx.lifecycle.ViewTreeViewModelStoreOwner.set(root, this);
        androidx.savedstate.ViewTreeSavedStateRegistryOwner.set(root, this);

        // 输入法通道：2x2 透明接入口，只有「候选上屏」的字符发给被控端。
        textInput = new ImeCatcher(this);
        textInput.setListener(new ImeCatcher.Listener() {
            @Override
            public boolean onNavigationKey(KeyEvent event) {
                if (!remoteKeyContext()) return false;
                return forwardRemoteKey(event);
            }

            @Override
            public void onText(String text) {
                if (handle != 0) {
                    Native.sendText(handle, text);
                }
            }

            @Override
            public void onBackspace(int count) {
                if (handle == 0) {
                    return;
                }
                for (int i = 0; i < count && i < 32; i++) {
                    Native.sendInput(handle, 4, 0x08, 0x0E, 0);
                    Native.sendInput(handle, 5, 0x08, 0x0E, 0);
                }
            }

            @Override
            public void onEnter() {
                if (handle == 0) {
                    return;
                }
                Native.sendInput(handle, 4, 0x0D, 0x1C, 0);
                Native.sendInput(handle, 5, 0x0D, 0x1C, 0);
            }

            @Override
            public void onEscape() {
                if (handle == 0) {
                    return;
                }
                Native.sendInput(handle, 4, 0x1B, 0x01, 0);
                Native.sendInput(handle, 5, 0x1B, 0x01, 0);
            }
        });
        // 必须可见且可聚焦才有输入连接；挪到屏幕外，避免组合浮层在屏内露出白框。
        inputParams = new FrameLayout.LayoutParams(dp(2), dp(2));
        inputParams.gravity = Gravity.TOP | Gravity.START;
        inputParams.leftMargin = -dp(400);
        inputParams.topMargin = -dp(400);
        rootLayout = root;
        // 根布局尺寸变化（含输入法弹出导致的收缩）都要重算画面比例。
        rootLayout.addOnLayoutChangeListener(new View.OnLayoutChangeListener() {
            @Override
            public void onLayoutChange(View v, int left, int top, int right, int bottom,
                                       int oldLeft, int oldTop, int oldRight, int oldBottom) {
                if (right - left != oldRight - oldLeft || bottom - top != oldBottom - oldTop) {
                    applyVideoLayout();
                }
            }
        });
        rootLayout.setOnApplyWindowInsetsListener(new View.OnApplyWindowInsetsListener() {
            @Override
            public WindowInsets onApplyWindowInsets(View v, WindowInsets insets) {
                int bottom;
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    bottom = insets.getInsets(WindowInsets.Type.ime()).bottom;
                } else {
                    bottom = insets.getSystemWindowInsetBottom();
                }
                if (bottom != imeBottomPx) {
                    imeBottomPx = bottom;
                    // 输入框贴着键盘上沿：键盘弹出/收起时只挪这一行，画面保持整屏。
                    if (textInput != null && inputParams != null) {
                        inputParams.bottomMargin = imeBottomPx;
                        textInput.setLayoutParams(inputParams);
                    }
                }
                return insets;
            }
        });
        // 需要打字时才 addView；只 hide + clearFocus 断不开输入连接，第三方输入法仍会截获按键。

        // 输入法开关：在画面上常驻一个小按钮，点一下弹出输入框并聚焦，再点收起。
        keyboardToggle = new TextView(this);
        keyboardToggle.setText("⌨");
        keyboardToggle.setTextSize(20);
        keyboardToggle.setTextColor(0xCCFFFFFF);
        keyboardToggle.setBackgroundColor(0x66000000);
        keyboardToggle.setPadding(24, 12, 24, 12);
        keyboardToggle.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                setTypingMode(!typingMode);
            }
        });
        FrameLayout.LayoutParams klp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        klp.gravity = Gravity.TOP | Gravity.END;
        klp.topMargin = 64;
        root.addView(keyboardToggle, klp);

        // 输入工具条：模式、外设捕获、粘滞修饰键。放在左上角，避免挡住右侧的快捷按钮。
        android.widget.LinearLayout toolbar = new android.widget.LinearLayout(this);
        toolbar.setOrientation(android.widget.LinearLayout.HORIZONTAL);
        modeToggle = toolButton();
        modeToggle.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                touchpadMode = !touchpadMode;
                inputMapper.setMode(touchpadMode ? TouchMapper.Mode.TOUCHPAD : TouchMapper.Mode.DIRECT);
                updateToolLabels();
                prefs.edit().putBoolean("touchpad", touchpadMode).apply();
                Log.i(TAG, "输入模式 -> " + (touchpadMode ? "触控板" : "触摸"));
            }
        });
        toolbar.addView(modeToggle);

        keyboardCaptureToggle = toolButton();
        keyboardCaptureToggle.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                toggleKeyboardCapture();
                updateToolLabels();
            }
        });
        toolbar.addView(keyboardCaptureToggle);

        mouseCaptureToggle = toolButton();
        mouseCaptureToggle.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                setMouseCapture(!mouseCapture);
            }
        });
        toolbar.addView(mouseCaptureToggle);

        stickyCtrl = stickyButton(MOD_CTRL, "Ctrl");
        stickyShift = stickyButton(MOD_SHIFT, "Shift");
        stickyAlt = stickyButton(MOD_ALT, "Alt");
        stickyWin = stickyButton(MOD_WIN, "Win");
        toolbar.addView(stickyCtrl);
        toolbar.addView(stickyShift);
        toolbar.addView(stickyAlt);
        toolbar.addView(stickyWin);

        TextView fileButton = toolButton();
        fileButton.setText("发送");
        fileButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                // 工具栏这颗和浮层里的一行是同一个入口：都能多选，别让两处行为不一致。
                pickFilesForSend();
            }
        });
        toolbar.addView(fileButton);

        TextView treeButton = toolButton();
        treeButton.setText("目录");
        treeButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                pickTree();
            }
        });
        toolbar.addView(treeButton);

        TextView pullButton = toolButton();
        pullButton.setText("下载");
        pullButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                promptPull();
            }
        });
        toolbar.addView(pullButton);

        // 「画质」走 SetFps / SetBitrate，不重连也不重建编码器。
        TextView qualityButton = toolButton();
        qualityButton.setText("画质");
        qualityButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                openQualityDialog();
            }
        });
        toolbar.addView(qualityButton);

        // 麦克风上行默认关，打开才申请录音权限。
        micToggle = toolButton();
        micToggle.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                if (!micOn) {
                    if (!ensureRecordPermission()) {
                        return;
                    }
                    micOn = true;
                } else {
                    micOn = false;
                }
                prefs.edit().putBoolean("mic.on", micOn).apply();
                updateToolLabels();
                if (micOn) {
                    startMic();
                } else {
                    stopMic();
                }
                Log.i(TAG, "麦克风开关 -> " + micOn);
            }
        });
        toolbar.addView(micToggle);

        // 声音开关默认开；只决定是否拉音频流，不影响视频。
        soundToggle = toolButton();
        soundToggle.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                soundOn = !soundOn;
                prefs.edit().putBoolean("sound.on", soundOn).apply();
                if (!soundOn && audioPlayer != null) {
                    audioPlayer.stop();
                    audioPlayer = null;
                }
                updateToolLabels();
                Log.i(TAG, "声音 -> " + (soundOn ? "开" : "关"));
            }
        });
        toolbar.addView(soundToggle);

        // 剪贴板同步开关：默认开，关掉后两个方向都停（既不读本机剪贴板，也不写）。
        clipToggle = toolButton();
        clipToggle.setText("剪贴板");
        clipToggle.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                clipboardSync = !clipboardSync;
                prefs.edit().putBoolean("clipboard.sync", clipboardSync).apply();
                updateToolLabels();
                Log.i(TAG, "剪贴板同步 -> " + (clipboardSync ? "开" : "关"));
            }
        });
        toolbar.addView(clipToggle);

        // 「截图」用 PixelCopy：SurfaceView 在独立合成层，View.draw() 出来是黑的。
        TextView shotButton = toolButton();
        shotButton.setText("截图");
        shotButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                saveScreenshot();
            }
        });
        toolbar.addView(shotButton);

        // 「断开」放最右：本机退出改回入口页，被控端由 onDestroy 里的 Native.stop/free 收尾。
        TextView disconnectButton = toolButton();
        disconnectButton.setText("断开");
        disconnectButton.setTextColor(0xFFFFB4A9);
        disconnectButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                Log.i(TAG, "用户主动断开");
                finish();
            }
        });
        toolbar.addView(disconnectButton);

        // 「信息」：把地址/编码/码率/时长摊开看一眼，不挡画面（半透明卡片，再点一次收起）。
        TextView infoButton = toolButton();
        infoButton.setText("信息");
        infoButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                infoVisible = !infoVisible;
                if (infoVisible) {
                    // 面板一直 GONE（会话信息在 Compose 浮层里），展开前先把文本刷到最新。
                    refreshInfoPanel();
                }
                infoPanel.setVisibility(infoVisible ? View.VISIBLE : View.GONE);
                Log.i(TAG, "信息面板 -> " + (infoVisible ? "开" : "关"));
            }
        });
        toolbar.addView(infoButton);

        // 「收起」：沉浸看片/操作远端时把工具条和状态行全藏掉，只剩左上角一个把手。
        TextView hideButton = toolButton();
        hideButton.setText("收起");
        hideButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                setUiHidden(true);
            }
        });
        toolbar.addView(hideButton);

        FrameLayout.LayoutParams tlp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        tlp.gravity = Gravity.TOP | Gravity.START;
        tlp.leftMargin = 8;
        tlp.topMargin = 8;
        root.addView(toolbar, tlp);
        toolBar = toolbar;

        // 信息面板：紧贴工具条下面。等宽字体保留（两列数字仍然对得齐），但改用「标签染色」
        // 代替纯空格对齐——手机字号下 4 个空格经常被字体裁剪成 2 个，标签就会和值黏在一起。
        // 面板本身加深一档、行距放大到 4dp：叠在视频画面上也要读得清。
        infoPanel = new TextView(this);
        infoPanel.setTextColor(INFO_TEXT_COLOR);
        infoPanel.setTextSize(12);
        infoPanel.setTypeface(android.graphics.Typeface.MONOSPACE);
        infoPanel.setBackground(pill(0xE6101216, 0x26FFFFFF));
        infoPanel.setPadding(dp(14), dp(12), dp(16), dp(12));
        infoPanel.setLineSpacing(dp(4), 1f);
        infoPanel.setVisibility(View.GONE);
        FrameLayout.LayoutParams ilp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        ilp.gravity = Gravity.TOP | Gravity.START;
        ilp.leftMargin = 8;
        ilp.topMargin = 62;
        root.addView(infoPanel, ilp);

        // 收起后的把手：圆形小点，位置固定在左上角（那里本来就被工具条占着，误触代价最低）。
        uiToggle = new TextView(this);
        uiToggle.setText("⋯");
        uiToggle.setTextSize(18);
        uiToggle.setTextColor(0xCCFFFFFF);
        uiToggle.setGravity(Gravity.CENTER);
        uiToggle.setBackground(pill(0x99101216, 0x22FFFFFF));
        uiToggle.setPadding(dp(10), dp(4), dp(10), dp(4));
        uiToggle.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                setUiHidden(false);
            }
        });
        uiToggle.setVisibility(View.GONE);
        FrameLayout.LayoutParams ulp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        ulp.gravity = Gravity.TOP | Gravity.START;
        ulp.leftMargin = 8;
        ulp.topMargin = 8;
        root.addView(uiToggle, ulp);
        updateToolLabels();

        // 会话页浮层：所有按钮都搬进 Compose，左上角那排十七个胶囊退场。
        // 旧的 toolBar/statusView/infoPanel/uiToggle 仍然构建（逻辑与坐标都还依赖它们），
        // 但一律 GONE：它们的 setText 只是写进不可见视图，代价可以忽略。
        SessionUi.INSTANCE.setAct(new SessionUi.SessionAct() {
            @Override
            public void onAction(String id) {
                if ("panel_changed".equals(id)) {
                    if (!SessionUi.INSTANCE.getPanel().isEmpty()) releaseRemoteKeys();
                    syncAccessibilityKeys();
                    return;
                }
                handleOverlayAction(id);
            }
        });
        overlay = new androidx.compose.ui.platform.ComposeView(this);
        root.addView(overlay, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        SessionOverlayKt.installOverlay(overlay);
        SessionUi.INSTANCE.setHidden(true);
        SessionUi.INSTANCE.setPanel("");
        SessionUi.INSTANCE.setSavedDisplaySettings(false);
        SessionUi.INSTANCE.setDisplayRequestPending(false);
        SessionUi.INSTANCE.setDisplayModeIssue("");
        SessionUi.INSTANCE.setModes(java.util.Collections.emptyList());
        SessionUi.INSTANCE.setOriginalModes(java.util.Collections.emptyList());
        SessionUi.INSTANCE.setVirtualDisplayActive(false);
        SessionUi.INSTANCE.setScaleChoices(java.util.Collections.emptyList());
        SessionUi.INSTANCE.setScaleLoading(false);
        SessionUi.INSTANCE.setScaleSaving(false);
        SessionUi.INSTANCE.setScaleError("");
        SessionUi.INSTANCE.setSelectedOutput(0);
        toolBar.setVisibility(View.GONE);
        statusView.setVisibility(View.GONE);
        infoPanel.setVisibility(View.GONE);
        uiToggle.setVisibility(View.GONE);
        keyboardToggle.setVisibility(View.GONE);
        syncOverlayFlags();

        connDir = getFilesDir().getAbsolutePath();
        int logRc = Native.initLog(connDir);

        ui.post(new Runnable() {
            @Override
            public void run() {
                applyVideoLayout();
            }
        });

        String addr = getIntent().getStringExtra("addr");
        // 入口页挑出来的地址留着给连接码路径做拨号偏好；没有就传空串。
        connHint = addr == null ? "" : addr;
        if (addr == null || addr.isEmpty()) {
            addr = DEFAULT_ADDR;
        }
        connAddr = addr;
        connPair = getIntent().getStringExtra("pair");
        // 账号会话的中继随会话下发，只活在本次会话；重连时按保存的字段重新下发。
        connRelayAddr = getIntent().getStringExtra("relayAddr");
        connRelayRoom = getIntent().getStringExtra("relayRoom");
        connRelayToken = getIntent().getStringExtra("relayToken");
        // 连接码只用于第一次拨号；重连用已保存的设备地址与已配对身份。
        connCode = getIntent().getStringExtra("linkcode");
        // 自动化入口：--es sendFile up.bin（相对 filesDir）或绝对路径，连上后自动上传。
        pendingSend = getIntent().getStringExtra("sendFile");
        // 自动化入口：--es sendTree tt（相对 filesDir 的目录）或绝对路径，连上后整棵树上行。
        pendingTree = getIntent().getStringExtra("sendTree");
        pendingClip = getIntent().getStringExtra("clipSend");
        // 自动化入口：--es clipImage 指定图片当剪贴板图片发（脚本没法往系统剪贴板塞图）。
        pendingClipImage = getIntent().getStringExtra("clipImage");
        // 自动化入口：--ez mic true/false 直接开关麦克风，不必点工具条按钮。
        if (getIntent().hasExtra("mic")) {
            micOn = getIntent().getBooleanExtra("mic", true);
            prefs.edit().putBoolean("mic.on", micOn).apply();
        }
        // 自动化入口：--es action/--es panel 按顺序执行浮层动作，走与按钮相同的 handleOverlayAction。
        final String autoAction = getIntent().getStringExtra("action");
        final String autoPanel = getIntent().getStringExtra("panel");
        connFps = intExtra("fps", 60);
        connKbps = intExtra("kbps", 8000);
        // tls：默认要求加密；调试时可以用 --ei tls 0 走明文。
        connTls = intExtra("tls", 2);
        Log.i(TAG, "连接参数 addr=" + connAddr + " fps=" + connFps + " kbps=" + connKbps
                + " tls=" + connTls + " decoder=" + connDecoder + " codec=" + connCodec
                + " linkcode=" + (connCode == null || connCode.isEmpty() ? "no" : "yes")
                + " log_rc=" + logRc);

        // 自动化入口：--ez autoTrust true 首次连接直接信任；指纹变化仍要人工确认，只活在本进程。
        autoTrust = getIntent().getBooleanExtra("autoTrust", false);

        // 自动化入口：--ez rawTouch/--ez stylus 显式复位两个原始输入开关。
        SettingsStore inputSwitches = new SettingsStore(new SharedPrefsStore(prefs));
        if (getIntent().hasExtra("rawTouch")) {
            inputSwitches.setRawTouch(getIntent().getBooleanExtra("rawTouch", false));
        }
        if (getIntent().hasExtra("stylus")) {
            inputSwitches.setStylusPassthrough(getIntent().getBooleanExtra("stylus", false));
        }

        startSession();

        // 自动化入口：--ez ime true 连上后自动打开输入法。
        if (getIntent().getBooleanExtra("ime", false)) {
            ui.postDelayed(new Runnable() {
                @Override
                public void run() {
                    if (!typingMode) {
                        setTypingMode(true);
                    }
                }
            }, 1200);
        }

        if (autoAction != null && !autoAction.isEmpty()) {
            ui.postDelayed(new Runnable() {
                @Override
                public void run() {
                    for (String id : autoAction.split(",")) {
                        String one = id.trim();
                        if (!one.isEmpty()) {
                            handleOverlayAction(one);
                        }
                    }
                }
            }, 2500);
        }
        if (autoPanel != null && !autoPanel.isEmpty()) {
            ui.postDelayed(new Runnable() {
                @Override
                public void run() {
                    SessionUi.INSTANCE.setPanel(autoPanel);
                }
            }, 2500);
        }

        // 自动化入口：--ei recordMs N 连上后录 N 毫秒再停，走真实的 toggleRecord()。
        autoRecordMs = intExtra("recordMs", 0);

        // 自动化入口：--ez shot true 连上 5 秒后自动截一张，走真实的 saveScreenshot()。
        if (getIntent().getBooleanExtra("shot", false)) {
            ui.postDelayed(new Runnable() {
                @Override
                public void run() {
                    saveScreenshot();
                }
            }, 5000);
        }

        ui.post(statusTick);
    }

    /** 建会话并连接；失败立刻排一次重连。重连走的是同一条路径，参数早就存好了。 */
    private void startSession() {
        sessionStartMs = System.currentTimeMillis();
        // 遮罩的「已等待」按本机时钟算：原生阶段事件只在阶段变化时写一次。
        linkStartedMs = sessionStartMs;
        firstFrameSeen = false;
        SessionUi.INSTANCE.setConnectStartedAtMs(sessionStartMs);
        SessionUi.INSTANCE.setFirstFrameAtMs(0L);
        SessionUi.INSTANCE.setConnError("");
        SessionUi.INSTANCE.setConnState(1);
        SessionUi.INSTANCE.setPairPrompt(null);
        // 手动重开一次会话：允许下一次掉线再提示一遍「自动重连已关闭」。
        reconnectStopped = false;
        loggedOutputs = false;
        // 新会话重新确认身份：上一次的「已信任」不能顺延到这一次（尤其是换了被控端）。
        trustConfirmed = false;
        trustPrompting = false;
        trustActual = "";
        peerNameRecorded = false;
        SessionUi.INSTANCE.clearTrust();
        handle = Native.sessionNew();
        if (handle == 0) {
            statusView.setText("原生会话创建失败");
            return;
        }
        // 新句柄要立刻接上解码线程：重连时 Surface 不重建，只靠 surfaceCreated 会停在最后一帧。
        ensureDecoder();
        Native.setAutoReconnect(handle, autoReconnect ? 1 : 0);
        // 编码必须在 connect 之前落到会话上：被控端只在 StartStream 里读一次。
        int codecRc = Native.setCodec(handle, SessionDefaults.Companion.codecId(connCodec));
        Log.i(TAG, "编码 " + connCodec + " rc=" + codecRc);
        // 配对可能需要重试。保留连接码，直到原生层完成握手并核对指纹。
        boolean withLinkCode = connCode != null && !connCode.isEmpty();
        String accountUdpToken = getIntent().getStringExtra("accountUdpToken");
        AccountUdpRequest accountUdp = accountUdpToken == null ? null : AccountUdpHandoff.consume(accountUdpToken);
        if (accountUdpToken != null) getIntent().removeExtra("accountUdpToken");
        if (!withLinkCode && accountUdp == null && allowPresence && connTls != 0) {
            String server = prefs.getString(SettingsStore.KEY_PRESENCE, "");
            Device saved = deviceStore().findByAddr(connAddr);
            if (saved != null && saved.getTrustedAt() > 0 && !saved.getPresenceTrust().isEmpty()) {
                Native.setPresence(handle, server == null ? "" : server, saved.getPresenceTrust());
            }
        }
        Native.setPunchOnly(prefs.getBoolean(SettingsStore.KEY_PUNCH_ONLY, false));
        if (accountUdp != null) {
            Native.setAccountUdp(handle, Long.parseLong(accountUdp.getPreparedId()),
                    accountUdp.getSessionId(), accountUdp.getAnswer(),
                    accountUdp.getDeviceId(), accountUdp.getPeerKey(), accountUdp.getDirectAddr());
        }
        // 账号会话：每次 connect 前重下中继与短期 token；没有账号会话时不改设置页下发的中继。
        if (connRelayAddr != null && !connRelayAddr.isEmpty()
                && connRelayRoom != null && !connRelayRoom.isEmpty()
                && connRelayToken != null && !connRelayToken.isEmpty()) {
            String stun = prefs.getString(SettingsStore.KEY_STUN, "");
            int relayRc = RelayConfig.INSTANCE.applyForSession(
                    connRelayAddr, connRelayRoom, connRelayToken, stun, "");
            Log.i(TAG, "账号中继 addr=" + connRelayAddr + " room=" + connRelayRoom + " rc=" + relayRc);
        } else {
            Native.setRelayAuth("");
        }
        int rc = withLinkCode
                ? Native.connectCode(handle, connCode, connHint, connDir, connPair, connFps, connKbps, connTls)
                : Native.connect(handle, connAddr, connDir, connPair, connFps, connKbps, connTls);
        if (rc == -4) {
            // 码本身就坏：重连同一个码没有意义，让用户重新要一个。
            Log.w(TAG, "连接码不可用 rc=-4");
            String message = "连接码已过期或抄错了，请重新生成";
            statusView.setText(message);
            SessionUi.INSTANCE.setConnError(message);
            teardownSession();
            return;
        }
        if (rc != 0) {
            Log.w(TAG, "连接失败 rc=" + rc + " autoReconnect=" + autoReconnect);
            statusView.setText(autoReconnect
                    ? "连接 " + connAddr + " 失败（rc=" + rc + "），准备重连"
                    : "连接 " + connAddr + " 失败（rc=" + rc + "）；自动重连已关闭");
            scheduleReconnect();
            return;
        }
        // connect 返回 0 不代表真的连上；「重连成功」以状态机进入 STREAMING 为准，计数也只在那里清零。
        // 连上了才起前台服务，否则常驻通知是假的。
        SessionService.update(this, "串流 " + connAddr);
        requestNotificationPermission();
        if (pendingSend != null && !pendingSend.isEmpty()) {
            String path = pendingSend.startsWith("/")
                    ? pendingSend
                    : new File(getFilesDir(), pendingSend).getAbsolutePath();
            int sent = Native.sendFile(handle, path, "");
            Log.i(TAG, "自动上传 " + path + " rc=" + sent);
            if (sent == 0) {
                String name = new File(path).getName();
                noteTransferPending(PendingTransfer.KIND_FILE, path, "", name, new File(path).length());
                watchSingleUpload(name);
            }
            pendingSend = null;
        }
        if (pendingClipImage != null && !pendingClipImage.isEmpty()) {
            String path = pendingClipImage.startsWith("/")
                    ? pendingClipImage
                    : new File(getFilesDir(), pendingClipImage).getAbsolutePath();
            Log.i(TAG, "自动发送剪贴板图片 " + path);
            sendClipboardImageFromPath(path);
            pendingClipImage = null;
        }
        if (pendingTree != null && !pendingTree.isEmpty()) {
            File dir = pendingTree.startsWith("/")
                    ? new File(pendingTree)
                    : new File(getFilesDir(), pendingTree);
            Log.i(TAG, "自动上传目录 " + dir);
            startTreeUploadFromFile(dir);
            pendingTree = null;
        }
        // 连接时把本机剪贴板记为已同步基线，避免把旧内容（可能是密码）推给对端或回弹。
        clipBaselineReady = false;
        String baseline = readSystemClipboard();
        if (baseline != null) {
            lastClipSent = baseline;
            lastClipApplied = baseline;
            clipBaselineReady = true;
        }
        if (pendingClip != null && !pendingClip.isEmpty()) {
            int clipRc = Native.sendClipboard(handle, pendingClip);
            Log.i(TAG, "自动发送剪贴板 rc=" + clipRc + " len=" + pendingClip.length());
            lastClipSent = pendingClip;
            pendingClip = null;
        }
    }

    private final Runnable reconnectTask = new Runnable() {
        @Override
        public void run() {
            if (userClosed) {
                return;
            }
            reconnecting = false;
            teardownSession();
            startSession();
        }
    };

    private void handleAuthFailure(String reason) {
        int state = stats.state;
        String message = stats.stateText() + (reason == null || reason.isEmpty() ? "" : "：" + reason);
        Log.w(TAG, message);
        ui.removeCallbacks(reconnectTask);
        reconnecting = false;
        teardownSession();
        stopService(new Intent(this, SessionService.class));
        SessionUi.INSTANCE.clearTrust();
        statusView.setText(message);
        SessionUi.INSTANCE.setConnError(message);
        if (state == Stats.PAIR_CODE_REQUIRED || state == Stats.PAIR_CODE_REJECTED) {
            SessionUi.INSTANCE.setPairPrompt(new PairPrompt(state == Stats.PAIR_CODE_REJECTED, pair -> {
                if (handle != 0 || userClosed) return;
                connPair = pair;
                allowPresence = false;
                startSession();
            }));
        }
    }

    /** 丢掉当前会话；先置 0 再 stop/free，避免状态轮询拿到已释放的句柄。 */
    private void teardownSession() {
        offlineReturnDialog.dismiss();
        windowsSessionDialog.dismiss();
        releaseRemoteKeys();
        recOn = false;
        recPath = null;
        // 先停播放/录音线程再释放会话：它们还在 Native.audioPoll(h)/micWrite(h) 里用句柄。
        if (audioPlayer != null) {
            audioPlayer.stop();
            audioPlayer = null;
        }
        stopMic();
        // 采集器持有会话句柄：先解绑，避免下一拍触摸落到已释放的句柄上。
        if (touchCapture != null) touchCapture.cancel();
        touchCapture = null;
        penCapture = null;
        captureHandle = 0;
        long h = handle;
        handle = 0;
        // 解码线程还在 Native.pollFrame(h) 里轮询：必须先停下并 join 再释放句柄。
        stopDecoder();
        if (h != 0) {
            Native.stop(h);
            Native.free(h);
        }
    }

    /** 保证解码线程与当前句柄一致：没变复用，变了重建；重连时 Surface 不重建，只能靠状态轮询自愈。 */
    private void ensureDecoder() {
        if (handle == 0 || !surfaceReady || surfaceView == null) {
            return;
        }
        if (decoder != null && decoderHandle == handle) {
            return;
        }
        Surface surface = surfaceView.getHolder().getSurface();
        if (surface == null || !surface.isValid()) {
            return;
        }
        stopDecoder();
        decoder = new DecoderLoop(handle, surface, stats, connDecoder, this);
        decoderHandle = handle;
        decoder.start();
        Log.i(TAG, "解码线程启动 handle=" + handle);
        // 重连/重建的第一步是「尽快拿到一帧关键帧」：没有关键帧就没有画面。
        Native.requestKeyframe(handle);
    }

    /** 停解码线程并等它退出（轮询超时 300ms，join 上限留到 800ms 足够）。 */
    private void stopDecoder() {
        DecoderLoop old = decoder;
        decoder = null;
        decoderHandle = 0;
        if (old == null) {
            return;
        }
        old.shutdown();
        try {
            old.join(800);
        } catch (InterruptedException interrupted) {
            Thread.currentThread().interrupt();
        }
        Log.i(TAG, "解码线程已停止");
    }

    /** 按当前会话建/重建原始输入采集器：仅在 STREAMING 且 view/视频尺寸已知时接线，尺寸与句柄不变就复用。 */
    private void ensureInputCapture() {
        if (handle == 0 || surfaceView == null) {
            return;
        }
        int w = surfaceView.getWidth();
        int h = surfaceView.getHeight();
        if (w <= 0 || h <= 0 || videoWidth <= 0 || videoHeight <= 0) {
            // 尺寸没就绪是常态（视图首帧之前），只报一次，别每 500ms 刷一行。
            if (!loggedInputWait) {
                loggedInputWait = true;
                Log.i(TAG, "原始输入等待尺寸 handle=" + handle
                        + " 视图 " + w + "x" + h + " 视频 " + videoWidth + "x" + videoHeight);
            }
            return;
        }
        loggedInputWait = false;
        if (touchCapture != null && penCapture != null && captureHandle == handle
                && captureViewW == w && captureViewH == h
                && captureVideoW == videoWidth && captureVideoH == videoHeight) {
            return;
        }
        PenCapture pen = new PenCapture(
                handle, new ViewportGeometry(w, h, videoWidth, videoHeight), new PalmGuard(500L));
        // 掌压守卫必须两条流共用同一个实例：笔落下后 500ms 内手指按掌压丢弃。
        if (touchCapture != null) touchCapture.cancel();
        touchCapture = new TouchCapture(
                handle, new ViewportGeometry(w, h, videoWidth, videoHeight), pen.getPalm());
        penCapture = pen;
        SettingsStore store = new SettingsStore(new SharedPrefsStore(prefs));
        CaptureSwitches.INSTANCE.apply(store, touchCapture, penCapture);
        captureHandle = handle;
        captureViewW = w;
        captureViewH = h;
        captureVideoW = videoWidth;
        captureVideoH = videoHeight;
        Log.i(TAG, "原始输入接线 handle=" + handle + " 视图 " + w + "x" + h + " 视频 " + videoWidth + "x" + videoHeight
                + " 触摸=" + touchCapture.getEnabled() + " 笔=" + penCapture.getEnabled());
    }

    private DeviceStore deviceStore() {
        return new DeviceStore(new SharedPrefsStore(prefs));
    }

    private void setSessionFps(int value) {
        int fps = SessionDefaults.Companion.clampFps(value);
        if (handle == 0 || Native.setFps(handle, fps) != 0) {
            toast("帧率修改未发送，请恢复连接后重试");
            return;
        }
        connFps = fps;
        new SettingsStore(new SharedPrefsStore(prefs)).setFps(fps);
        deviceStore().recordQuality(connAddr, connFps, connKbps);
        updateToolLabels();
    }

    private void setSessionBitrate(int value) {
        int kbps = SessionDefaults.Companion.clampKbps(value);
        if (handle == 0 || Native.setBitrate(handle, kbps) != 0) {
            toast("码率修改未发送，请恢复连接后重试");
            return;
        }
        connKbps = kbps;
        new SettingsStore(new SharedPrefsStore(prefs)).setKbps(kbps);
        deviceStore().recordQuality(connAddr, connFps, connKbps);
        updateToolLabels();
    }

    /** 首次连接/指纹变化确认：返回 true 表示已信任；空串说明对端没给公钥，不猜不落盘，直接断开。 */
    private boolean ensureDeviceTrust() {
        if (trustConfirmed) {
            return true;
        }
        if (handle == 0) {
            return false;
        }
        String actual = Native.peerFingerprint(handle);
        actual = actual == null ? "" : actual.trim();
        String expectedAccount = getIntent().getStringExtra("accountFingerprint");
        if (expectedAccount != null && !expectedAccount.isEmpty()
                && !expectedAccount.equalsIgnoreCase(actual)) {
            trustPrompting = false;
            SessionUi.INSTANCE.clearTrust();
            statusView.setText("对端身份与账号记录不一致，已断开");
            teardownSession();
            SessionService.update(this, "已断开（账号设备身份不一致）");
            return false;
        }
        DeviceStore store = deviceStore();
        Device stored = store.findByAddr(connAddr);
        String storedFp = stored == null ? "" : stored.getFingerprint();
        TrustDecision decision = DeviceTrust.INSTANCE.decide(storedFp, actual);
        if (decision == TrustDecision.TRUSTED) {
            trustConfirmed = true;
            return true;
        }
        if (decision == TrustDecision.UNVERIFIABLE) {
            // 拿不到指纹就无法确认身份：断开，且不写任何信任记录。
            Log.w(TAG, "对端未提供设备指纹，断开 " + connAddr);
            trustPrompting = false;
            SessionUi.INSTANCE.clearTrust();
            statusView.setText("无法确认设备身份：对端没有提供设备指纹，已断开");
            teardownSession();
            SessionService.update(this, "已断开（无法确认设备身份）");
            return false;
        }
        if (autoTrust && decision == TrustDecision.FIRST_USE) {
            // 自动化钩子：没有历史信任时直接落盘，省掉弹框；退出进程即失效，不写设置。
            trustActual = actual;
            confirmDeviceTrust();
            Log.i(TAG, "自动化：首次连接直接信任 " + DeviceTrust.INSTANCE.shortHex(actual) + " " + connAddr);
            return true;
        }
        if (!trustPrompting) {
            trustPrompting = true;
            trustActual = actual;
            String name = stored != null && stored.getName() != null && !stored.getName().isEmpty()
                    ? stored.getName() : connAddr;
            SessionUi.INSTANCE.askTrust(new TrustPrompt(name, connAddr, storedFp, actual));
            // 首次连接没有「期望值」，日志里别写成「指纹不一致」，否则排查时容易误会。
            String note = storedFp.isEmpty()
                    ? "无历史信任"
                    : DeviceTrust.INSTANCE.mismatchText(storedFp, actual);
            Log.i(TAG, "等待指纹确认 " + decision + " " + note + "（实际 " + DeviceTrust.INSTANCE.shortHex(actual) + "）");
        }
        return false;
    }

    /** 用户点「信任并连接 / 仍要连接」：把本次实际指纹落盘，下一拍开始正常串流。 */
    private void confirmDeviceTrust() {
        if (trustActual == null || trustActual.isEmpty() || connAddr == null) {
            return;
        }
        DeviceStore store = deviceStore();
        Device d = store.findByAddr(connAddr);
        String name = d == null || d.getName() == null ? "" : d.getName();
        String hex = trustActual;
        store.trustAddr(connAddr, hex, System.currentTimeMillis(), name);
        trustConfirmed = true;
        trustPrompting = false;
        trustActual = "";
        SessionUi.INSTANCE.clearTrust();
        Log.i(TAG, "已信任设备指纹 " + DeviceTrust.INSTANCE.shortHex(hex) + " " + connAddr);
    }

    /** 把对端自报的设备名写进本地设备记录（按指纹匹配）；只在指纹确认通过后调用，无指纹背书不写。 */
    private void recordPeerDeviceName() {
        if (peerNameRecorded || handle == 0) {
            return;
        }
        String name = Native.peerDeviceName(handle);
        name = name == null ? "" : name.trim();
        String fp = Native.peerFingerprint(handle);
        fp = fp == null ? "" : fp.trim();
        String presenceTrust = Native.peerPresenceTrust(handle);
        if (presenceTrust != null && !presenceTrust.isEmpty()) {
            deviceStore().recordPresenceTrust(connAddr, fp, presenceTrust);
            String server = prefs.getString(SettingsStore.KEY_PRESENCE, "");
            if (server != null && !server.isEmpty()) {
                Native.setPresence(handle, server, presenceTrust);
            }
        }
        if (name.isEmpty()) {
            // 对端没给名字（旧版/未配置）：记一笔「问过了」，不必每拍再问一次。
            peerNameRecorded = true;
            Log.i(TAG, "对端没有提供设备名，标题回落地址 " + connAddr);
            return;
        }
        deviceStore().recordPeerName(connAddr, fp, name);
        peerNameRecorded = true;
        Log.i(TAG, "记录设备名「" + name + "」 " + DeviceTrust.INSTANCE.shortHex(fp) + " " + connAddr);
    }

    /** 用户点「取消」：断开且不落盘（不能把「拒绝」写成信任）。 */
    private void cancelDeviceTrust() {
        trustPrompting = false;
        trustActual = "";
        SessionUi.INSTANCE.clearTrust();
        finish();
    }

    /** 指数退避：0.8s、1.6s、3.2s、6.4s，之后固定 8s。计数在真正连上时清零。 */
    private void scheduleReconnect() {
        if (!ReconnectPolicy.INSTANCE.shouldRetry(autoReconnect, userClosed, reconnecting)) {
            if (!autoReconnect) {
                // 关掉自动重连不是错误，只在没有更具体的 rc 时给通用提示。
                if (!reconnectStopped) {
                    reconnectStopped = true;
                    Log.i(TAG, "自动重连已关闭，停在会话页");
                    CharSequence current = statusView.getText();
                    if (current == null || (!current.toString().contains("失败（rc=")
                            && !current.toString().contains("自动重连已关闭"))) {
                        statusView.setText(ReconnectPolicy.INSTANCE.disabledNotice());
                    }
                    SessionService.update(this, "已断开");
                }
                reconnecting = false;
            }
            return;
        }
        reconnecting = true;
        reconnectAttempt++;
        long delay = Math.min(800L << Math.min(reconnectAttempt - 1, 4), 8000L);
        SessionService.update(this, "重连中 " + connAddr);
        Log.i(TAG, "第 " + reconnectAttempt + " 次重连将在 " + delay + "ms 后开始");
        // 状态行是用户唯一能看到的进度：重连期间句柄为 0，statusTick 不会再覆盖这段文字。
        statusView.setText("连接中断，第 " + reconnectAttempt + " 次重连（"
                + String.format(java.util.Locale.US, "%.1f", delay / 1000.0) + " 秒后）");
        ui.removeCallbacks(reconnectTask);
        ui.postDelayed(reconnectTask, delay);
    }

    /** 命令行解码策略归一化；非法值退回 hardware（默认硬解），不让拼写错误悄悄变软解。 */
    private static String normalizeDecoder(String raw) {
        if (raw == null) {
            return DecoderLoop.MODE_HARDWARE;
        }
        String value = raw.trim().toLowerCase(java.util.Locale.ROOT);
        if (DecoderLoop.MODE_SOFTWARE.equals(value) || DecoderLoop.MODE_AUTO.equals(value)
                || DecoderLoop.MODE_HARDWARE.equals(value)) {
            return value;
        }
        if (!value.isEmpty()) {
            Log.w(TAG, "未知解码策略 " + raw + "，按 hardware 处理");
        }
        return DecoderLoop.MODE_HARDWARE;
    }

    private int intExtra(String key, int fallback) {
        try {
            return getIntent().getIntExtra(key, fallback);
        } catch (RuntimeException e) {
            return fallback;
        }
    }

    /** API 33+ 通知要用户授权；拒绝也不影响串流，只是看不到常驻通知。 */
    private void requestNotificationPermission() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            return;
        }
        // 已经有权限就别再弹：adb 预授权过的设备上，多余的弹窗会盖住画面。
        if (checkSelfPermission("android.permission.POST_NOTIFICATIONS")
                == android.content.pm.PackageManager.PERMISSION_GRANTED) {
            return;
        }
        try {
            requestPermissions(new String[]{"android.permission.POST_NOTIFICATIONS"}, 1);
        } catch (RuntimeException ignored) {
        }
    }

    @Override
    protected void onStart() {
        super.onStart();
        lifecycleRegistry.handleLifecycleEvent(androidx.lifecycle.Lifecycle.Event.ON_START);
        // 回到界面：画面在眼前，不需要 CPU 常亮。
        SessionService.setBackground(this, false);
    }

    @Override
    protected void onResume() {
        super.onResume();
        ui.post(remoteCursorTick);
        remoteKeysResumed = true;
        syncAccessibilityKeys();
        ((android.hardware.input.InputManager) getSystemService(INPUT_SERVICE))
                .registerInputDeviceListener(keyboardDevices, null);
        lifecycleRegistry.handleLifecycleEvent(androidx.lifecycle.Lifecycle.Event.ON_RESUME);
        // 用户可能刚改过「原始触摸/手写笔透传」：回前台重新灌开关，不重建采集器（会丢掌压窗口）。
        if (touchCapture != null && penCapture != null) {
            SettingsStore store = new SettingsStore(new SharedPrefsStore(prefs));
            CaptureSwitches.INSTANCE.apply(store, touchCapture, penCapture);
        }
    }

    @Override
    protected void onPause() {
        ui.removeCallbacks(remoteCursorTick);
        if (remoteCursorView != null) remoteCursorView.clear();
        if (touchCapture != null) touchCapture.cancel();
        remoteKeysResumed = false;
        RemoteInputService.clearKeyHandler(accessibilityKeys);
        releaseRemoteKeys();
        ((android.hardware.input.InputManager) getSystemService(INPUT_SERVICE))
                .unregisterInputDeviceListener(keyboardDevices);
        lifecycleRegistry.handleLifecycleEvent(androidx.lifecycle.Lifecycle.Event.ON_PAUSE);
        super.onPause();
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (!hasFocus) {
            releaseRemoteKeys();
            updateMouseButtons(0);
        }
        syncAccessibilityKeys();
    }

    private boolean remoteKeyContext() {
        return remoteKeysResumed && hasWindowFocus() && handle != 0 && trustConfirmed
                && SessionUi.INSTANCE.getConnState() == 2
                && SessionUi.INSTANCE.getPanel().isEmpty()
                && SessionUi.INSTANCE.getTrustPrompt() == null && SessionUi.INSTANCE.getPairPrompt() == null;
    }

    private void releaseRemoteKeys() {
        RemoteInputService.drainKeys(accessibilityKeys);
        remoteKeys.releaseAll();
        releaseMods(stickyPressed | stickyMods);
        stickyPressed = 0;
        stickyMods = 0;
        enterDownSent = false;
    }

    private void syncAccessibilityKeys() {
        if (keyboardCapture && !typingMode && remoteKeyContext()) {
            RemoteInputService.setKeyHandler(accessibilityKeys);
        } else {
            RemoteInputService.clearKeyHandler(accessibilityKeys);
        }
    }

    private void toggleKeyboardCapture() {
        boolean accessibilityConnected = RemoteInputService.Companion.getConnected();
        keyboardCapture = !accessibilityConnected || !keyboardCapture;
        releaseRemoteKeys();
        if (keyboardCapture && typingMode) setTypingMode(false);
        syncAccessibilityKeys();
        prefs.edit().putBoolean("keyboard.capture", keyboardCapture).apply();
        if (!accessibilityConnected) {
            RemoteInputService.Companion.openSettings(this);
        }
    }

    @Override
    protected void onStop() {
        lifecycleRegistry.handleLifecycleEvent(androidx.lifecycle.Lifecycle.Event.ON_STOP);
        super.onStop();
        // 切后台/熄屏：前台服务继续跑，并拿住 CPU 让会话别断。
        if (handle != 0) {
            SessionService.setBackground(this, true);
        }
    }

    /** 把 Rust 侧的英文传输错误翻成一句人话：原始信息只留日志。 */
    private static String friendlyError(String err) {
        String low = err.toLowerCase(java.util.Locale.ROOT);
        if (low.contains("peer closed connection") || low.contains("close_notify")) {
            return "对端已关闭连接（被控端退出或被网络中断）";
        }
        if (low.contains("connection refused")) {
            return "对端拒绝连接（被控端没启动，或端口不对）";
        }
        if (low.contains("timed out") || low.contains("timeout")) {
            return "连接超时（检查地址与网络）";
        }
        if (low.contains("certificate") || low.contains("handshake")) {
            return "TLS 握手失败，请检查被控端的证书与加密设置";
        }
        if (low.contains("permission") || low.contains("denied")) {
            return "对端拒绝：权限不足";
        }
        return err;
    }

    private void hideSystemBars() {
        View decor = getWindow().getDecorView();
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            getWindow().setDecorFitsSystemWindows(false);
            decor.post(() -> {
                android.view.WindowInsetsController controller = getWindow().getInsetsController();
                if (controller != null) {
                    controller.setSystemBarsBehavior(
                            android.view.WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
                    controller.hide(WindowInsets.Type.systemBars());
                }
            });
            return;
        }
        decor.setSystemUiVisibility(View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                | View.SYSTEM_UI_FLAG_FULLSCREEN
                | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                | View.SYSTEM_UI_FLAG_LAYOUT_STABLE);
    }

    private int managementRequestId;
    private int revokeRequestId;
    private int scaleQueryRequestId;
    private int saveScaleRequestId;
    private int saveScalePercent;
    private int deferredDisplayScale;
    private boolean savedDisplayPublished;
    private boolean automaticDisplayApplied;
    private boolean reapplyingDeviceDisplay;
    private String pendingDisplayMode;
    private long pendingDisplayDeadline;

    private void rememberDeviceDisplay(String mode, Integer scale) {
        if (!trustConfirmed || handle == 0 || reapplyingDeviceDisplay) return;
        String fingerprint = Native.peerFingerprint(handle);
        if (fingerprint != null) {
            deviceStore().recordDisplayPreferences(fingerprint, mode, scale);
            publishSavedDisplay();
        }
    }

    private Device savedDisplay() {
        if (!trustConfirmed || handle == 0) return null;
        String fingerprint = Native.peerFingerprint(handle);
        return fingerprint == null ? null : deviceStore().displayPreferences(fingerprint);
    }

    private void publishSavedDisplay() {
        Device saved = savedDisplay();
        SessionUi.INSTANCE.setSavedDisplaySettings(saved != null
                && (!saved.getDisplayMode().isEmpty() || saved.getDisplayScale() > 0));
        savedDisplayPublished = true;
    }

    private boolean applySavedDisplay() {
        Device saved = savedDisplay();
        if (saved == null || pendingDisplayMode != null || displayModeBlocked()) return false;
        publishOutputs();
        if (SessionUi.INSTANCE.getOutputs().isEmpty()) return false;
        modeSwitchFramesBase = -1;
        deferredDisplayScale = saved.getDisplayScale();
        reapplyingDeviceDisplay = true;
        try {
            String mode = saved.getDisplayMode();
            // Saved dimensions apply to the current output without entering follow-controller mode.
            String output = "mode:" + SessionUi.INSTANCE.getSelectedOutput() + ":";
            if (mode.startsWith("mode:")) {
                mode = output + mode.substring(mode.indexOf(':', 5) + 1);
            } else if (mode.startsWith("displaymode:")) {
                mode = output + mode.substring(12);
            }
            if (!mode.isEmpty()) {
                handleOverlayAction(mode);
            }
            // Wait for the new display to produce its first frame before applying DPI.
            if (pendingDisplayMode == null) applyDeferredDisplayScale();
        } finally {
            reapplyingDeviceDisplay = false;
        }
        return true;
    }

    private void applyDeferredDisplayScale() {
        int percent = deferredDisplayScale;
        deferredDisplayScale = 0;
        if (percent > 0) {
            publishOutputs();
            manageScale(SessionUi.INSTANCE.getSelectedOutput(), percent, false);
        }
    }

    private void manageScale(int output, int percent) {
        manageScale(output, percent, true);
    }

    private void manageScale(int output, int percent, boolean remember) {
        if (handle == 0) return;
        boolean query = percent == 0;
        boolean manualEdit = remember && !query;
        if (query || manualEdit) SessionUi.INSTANCE.setScaleError("");
        int id = ++managementRequestId;
        int rc = Native.manage(handle, id, output, percent);
        if (rc != 0) {
            if (query || manualEdit) {
                SessionUi.INSTANCE.setScaleError("缩放请求未发送，请重试");
            }
            return;
        }
        if (query) {
            scaleQueryRequestId = id;
            SessionUi.INSTANCE.setScaleChoices(java.util.Collections.emptyList());
            SessionUi.INSTANCE.setScaleLoading(true);
        } else if (manualEdit) {
            saveScaleRequestId = id;
            saveScalePercent = percent;
            deferredDisplayScale = 0;
            SessionUi.INSTANCE.setScaleSaving(true);
        }
        if (query || manualEdit) {
            ui.postDelayed(() -> {
                if (handle != 0) finishScaleRequest(id, "Windows 未确认缩放请求，请重试");
            }, 12_000);
        }
    }

    private boolean finishScaleRequest(int id, String error) {
        if (id == scaleQueryRequestId) {
            scaleQueryRequestId = 0;
            SessionUi.INSTANCE.setScaleLoading(false);
        } else if (id == saveScaleRequestId) {
            saveScaleRequestId = 0;
            SessionUi.INSTANCE.setScaleSaving(false);
        } else return false;
        SessionUi.INSTANCE.setScaleError(error);
        return true;
    }

    private void revokePairing() {
        if (handle == 0 || stats.state != 2 || !trustConfirmed) {
            toast("请连接设备后重试撤销配对"); return;
        }
        if (revokeRequestId != 0) return;
        int id = ++managementRequestId;
        if (Native.manage(handle, id, -1, 0) != 0) {
            toast("撤销请求未发送，配对仍然保留"); return;
        }
        revokeRequestId = id;
        ui.postDelayed(() -> {
            if (revokeRequestId == id) {
                revokeRequestId = 0;
                toast("尚未收到撤销确认，设备保留在列表中，可稍后重试");
            }
        }, 12000);
    }

    private void pollManagement() {
        String raw = Native.managementReply(handle);
        if (raw == null || raw.isEmpty()) return;
        try {
            org.json.JSONObject reply = new org.json.JSONObject(raw).getJSONObject("Reply");
            int id = reply.getInt("id");
            Object result = reply.get("result");
            if ("PairingRevoked".equals(result) && id == revokeRequestId) {
                revokeRequestId = 0;
                Device device = deviceStore().findByAddr(connAddr);
                if (device != null) deviceStore().delete(device.getId(), SessionDefaults.Companion.getDEFAULTS());
                toast("已撤销配对并移除设备");
                finish();
            } else if (result instanceof org.json.JSONObject) {
                org.json.JSONObject object = (org.json.JSONObject) result;
                if (object.has("DisplayScale")) {
                    org.json.JSONObject scale = object.getJSONObject("DisplayScale");
                    java.util.ArrayList<Integer> choices = new java.util.ArrayList<>();
                    org.json.JSONArray values = scale.getJSONArray("choices");
                    for (int i = 0; i < values.length(); i++) choices.add(values.getInt(i));
                    SessionUi.INSTANCE.setScaleOutput(scale.getInt("output"));
                    SessionUi.INSTANCE.setScaleCurrent(scale.getInt("current"));
                    SessionUi.INSTANCE.setScaleChoices(choices);
                    boolean edit = id == saveScaleRequestId;
                    boolean applied = scale.getInt("current") == saveScalePercent;
                    finishScaleRequest(id, edit && !applied ? "Windows 未应用所选缩放" : "");
                    if (edit && applied) rememberDeviceDisplay(null, saveScalePercent);
                } else if (object.has("Error")) {
                    if (id == revokeRequestId) revokeRequestId = 0;
                    String error = object.getString("Error");
                    if (!finishScaleRequest(id, error)) toast(error);
                }
            }
        } catch (org.json.JSONException error) {
            Log.w(TAG, "会话管理回复无效");
        }
    }

    private int statusTicks;

    /** 会话阶段（解析地址 → TCP → TLS → 握手 → 起流 → 首帧）：null 表示未连或原生层未注册，按 stats.state 降级。 */
    private ConnectStage linkStage;

    /** 本次连接开始的本机时钟（毫秒）：遮罩「已等待」用它实时算，不能用只在阶段变化时刷新的 stage_elapsed_ms。 */
    private long linkStartedMs;

    /** 解码器是否已经真的送过一帧上屏（决定遮罩该不该收）。 */
    private volatile boolean firstFrameSeen;

    /** 用户刚点了换编码：阶段重新回到 streaming 之前，遮罩只提示「正在切换编码」。 */
    private volatile boolean switchingCodec;

    /** 状态行是否多显示一行线路/时延（设置「界面 → 会话状态行」）。 */
    private boolean showStatusMetrics = true;

    /** 状态行兜底用的「是否配了中继」，与 showStatusMetrics 一起每 5 秒重读。 */
    private boolean statusRelayConfigured;

    /** 这次会话是否已经给设备卡片抓过缩略图（一次会话只抓一张，避免反复 PixelCopy）。 */
    private boolean thumbSaved;

    /** 「正在切分辨率」过渡态的基准帧数（-1 = 没在过渡）：这段约 8 秒无帧，必须提示用户会短暂中断。 */
    private long modeSwitchFramesBase = -1;
    private int modeSwitchWidth;
    private int modeSwitchHeight;
    /** 过渡态的兜底截止时刻：等到这个点还没有新帧也要把提示撤掉，不能一直挂着。 */
    private long modeSwitchDeadlineMs;
    /** 提示条出现的时刻：用来保证它至少露脸一段时间（一闪而过的提示等于没有）。 */

    /** 解码器**真正**输出的画面尺寸（0 = 还没有获得权威值），状态行分辨率优先用它。 */
    private volatile int decodedWidth;
    private volatile int decodedHeight;

    /** 这一拍的原生统计行（丢包/缺帧/码率/抖动/ABR/队列）：一拍只读一次，状态行与信息面板共用。 */
    private volatile StatsText netStats = StatsText.EMPTY;

    /** 链路指示灯的上一拍读数：用累计值相减算「这两秒到底有没有丢帧」。 */
    private long lastQualityDropped;
    private long lastQualityFrames;
    /** 平滑后的实际帧率，避免指示灯每 500 ms 闪一次黄。 */
    private double qualityFps = -1;
    private int peerHostTicks;

    private final Runnable statusTick = new Runnable() {
        @Override
        public void run() {
            if (handle != 0) {
                // 自愈：句柄换了（重连成功）但 Surface 没重建时，这里把解码线程接到新句柄上。
                ensureDecoder();
                stats.read(handle);
                offlineReturnDialog.update(MainActivity.this, stats.state == 2 ? "" : Native.offlineReturn(handle),
                        () -> { teardownSession(); finish(); });
                windowsSessionDialog.update(MainActivity.this, stats.state == 2 ? "" : Native.windowsSessions(handle),
                        (request, target) -> handle == 0 ? -1 : Native.selectWindowsSession(handle, request, target),
                        () -> { teardownSession(); finish(); });
                pollManagement();
                if (handle == 0 || isFinishing()) return;
                pollDisplayModeReply();
                // 统计行一拍读一次：只读 1 秒前的快照，不推进窗口；状态行与信息面板共用。
                netStats = StatsText.read(handle);
                updateSurfaceFrameRate();
                if (peerNameRecorded && netStats.peerHost != null && ++peerHostTicks % 2 == 0) {
                    deviceStore().recordPeerHost(connAddr, Native.peerFingerprint(handle), netStats.peerHost);
                }
                // 阶段每拍读一次：遮罩与状态行共用这一份，避免两处各读各的再对不上。
                linkStage = ConnectStage.read(handle);
                syncDisplayModeCapability();
                tickDisplayModeSwitch();
                if (linkStage != null && linkStage.code == ConnectStage.STREAMING) {
                    // 阶段回到稳态：换编码的过渡结束了，提示条收掉。
                    switchingCodec = false;
                }
                // 通知每秒刷一次太吵，5 秒一次足够让人知道还活着。
                if (++statusTicks % 10 == 0) {
                    // 设置可能在首页改过：每 5 秒重读一次，不在 500ms 循环里反序列化。
                    updateStatusPrefs();
                    SessionService.update(MainActivity.this,
                            String.format("%dx%d  %.1f fps  解码丢帧 %d",
                                    displayWidth(), displayHeight(), stats.fpsX10 / 10.0,
                                    stats.dropped));
                    // 声音只在日志里报进度：状态行只有一行，视频信息优先。
                    if (audioPlayer != null) {
                        Log.i(TAG, "声音 " + audioPlayer.stats());
                    }
                }
                String text = stats.stateText()
                        + "  " + displayWidth() + "x" + displayHeight()
                        + "  " + String.format("%.1f fps", stats.fpsX10 / 10.0)
                        + "  " + formatRate(stats.bytes)
                        // 这里是本机解码队列丢帧，与链路丢包（gaps_steady）是两回事，文案要分开。
                        + "  解码丢帧 " + stats.dropped
                        + "  队列 " + stats.queued;
                String err = Native.lastError(handle);
                if (stats.state == Stats.PAIR_CODE_REQUIRED || stats.state == Stats.PAIR_CODE_REJECTED
                        || stats.state == Stats.AUTH_FAILED) {
                    handleAuthFailure(err);
                    ui.postDelayed(this, 500);
                    return;
                }
                // 遮罩里也要显示错误：连着的时候用户只剩这块界面，错误只说在下面状态行等于没说。
                SessionUi.INSTANCE.setConnError(
                        err == null || err.isEmpty() ? "" : friendlyError(err));
                if (err != null && !err.isEmpty()) {
                    text = text + "\n" + friendlyError(err);
                    // 关掉自动重连时把「不会自己再试」说在错误旁边，别让用户等一个不会发生的重试。
                    if (!autoReconnect) text = text + "；自动重连已关闭";
                }
                String decodeErr = decodeErrorLine();
                if (decodeErr != null && !decodeErr.isEmpty()) {
                    text = text + "\n" + decodeErr;
                }
                // 一次性提示（「已下载到…」这类）：状态行挂几秒就自己撤，不长期占行、不新造控件。
                if (!noticeLine.isEmpty()) {
                    if (System.currentTimeMillis() < noticeUntilMs) {
                        text = text + "\n" + noticeLine;
                    } else {
                        noticeLine = "";
                    }
                }
                // 首帧稳定后给首页设备卡片留一张缩略图（见 DeviceThumbCache）。
                if (stats.state == 2 && !thumbSaved && stats.frames > 30) {
                    thumbSaved = true;
                    saveDeviceThumbnail();
                }
                if (stats.state == 2 && reconnectAttempt > 0) {
                    Log.i(TAG, "重连成功，共尝试 " + reconnectAttempt + " 次");
                    reconnectAttempt = 0;
                }
                // 进入串流后问一次显示器列表（被控端在 HelloAck 之后才发，这里晚了也来得及）。
                if (stats.state == 2 && !loggedOutputs) {
                    loggedOutputs = true;
                    logOutputs();
                }
                // 会话被对端关掉或出错时状态机停在 3/4；这时起一次重连，reconnecting 为真则不重复排。
                if (stats.state == 3 || stats.state == 4) {
                    // 连接已经掉了：确认框再留着只会让人点一个连不上的「信任」，先收掉。
                    if (trustPrompting) {
                        trustPrompting = false;
                        trustActual = "";
                        SessionUi.INSTANCE.clearTrust();
                    }
                }
                // The native worker owns transport retries and its retained UDP endpoint; never replace it here.
                // 目录上传：显示「目录 3/12」，单文件进度仍由下面那段负责。
                if (dirTotal > 0) {
                    // 队列计数：目录树和「发送文件」多选共用同一条队列，说明里就别写死「目录」了。
                    text = text + "  队列 " + dirDone + "/" + dirTotal;
                }
                // 文件传输：状态行留一行紧凑文案，浮层面板拿完整进度；结束也要推一次。
                String transfer = Native.transferState(handle);
                if (transfer != null && !transfer.isEmpty()) {
                    String[] p = transfer.split("\\|", -1);
                    // 第七段 resume_from 是续传起点（对端已有这些字节），否则进度一开就是 42% 会让人误解。
                    TransferStatus resumeStatus = TransferStatus.parse(transfer);
                    if (p.length >= 6) {
                        long sent = parseLong(p[3]);
                        long total = parseLong(p[4]);
                        boolean active = "1".equals(p[0]);
                        boolean ok = "1".equals(p[1]);
                        String name = p[2];
                        String transferErr = p[5];
                        if (!active) {
                            lastSentName = "";
                            lastSentAtMs = 0;
                            lastSentBytes = 0;
                        }
                        if (active && total > 0) {
                            // 新一次传输开始了：上一段的失败文案不再沿用，方向按这一次重判。
                            transferFailKey = "";
                            // 速率用一拍（500 ms）内的字节差算，不用平均值（大文件开头会虚低）。
                            long nowMs = System.currentTimeMillis();
                            double bps = 0;
                            if (name.equals(lastSentName) && lastSentAtMs > 0
                                    && nowMs > lastSentAtMs && sent >= lastSentBytes) {
                                bps = (sent - lastSentBytes) * 1000.0 / (nowMs - lastSentAtMs);
                            }
                            lastSentName = name;
                            lastSentBytes = sent;
                            lastSentAtMs = nowMs;
                            String speed = TransferSpeed.format(bps);
                            int percent = (int) Math.min(100L, sent >= total ? 100L : sent * 100 / total);
                            text = text + "  上传 " + name + " " + percent + "%" + speed;
                            if (resumeStatus != null && resumeStatus.getResumeFrom() > 0) {
                                text = text + resumeStatus.resumeLabel();
                            }
                            publishTransfer(true, name, percent, sent, total, bps, "");
                            transferWasActive = true;
                        } else if (active) {
                            // 还不知道总大小（对端刚接上）：进度条显示「不确定」，别画成 0%。
                            publishTransfer(true, name, -1, sent, total, 0, "");
                            transferWasActive = true;
                        } else {
                            publishTransfer(false, name, ok ? 100 : 0, sent, total, 0,
                                    ok ? "" : friendlyError(transferErr));
                            if (!ok && !transferErr.isEmpty()) {
                                // 方向要说对：被拒绝的下载回的是编号 0 的 FileResult，也走「传输」状态线。
                                String failKey = name + "|" + transferErr;
                                if (!failKey.equals(transferFailKey)) {
                                    transferFailKey = failKey;
                                    if (activePull != null) {
                                        transferFailText = "下载失败：" + friendlyError(transferErr);
                                        // 一个字节都没收到：记录留着只会在下次连上时问「要继续下载吗」。
                                        if (pendingStore != null) pendingStore.remove(activePull);
                                        activePull = null;
                                    } else {
                                        transferFailText = "上传失败：" + friendlyError(transferErr);
                                    }
                                }
                                text = text + "\n" + transferFailText;
                            }
                            if (transferWasActive) {
                                transferWasActive = false;
                                // 成功后自动收起「文件与剪贴板」面板：用户开它就是为了看这次传完了没。
                                if (ok && "files".equals(SessionUi.INSTANCE.getPanel())) {
                                    SessionUi.INSTANCE.setPanel("");
                                }
                            }
                        }
                    }
                }
                // 传输断点：把当前这次的进度写回记录，并在刚进入串流时问要不要继续上次的。
                if (stats.state != 2) {
                    // 掉线了：下一轮连上可以再问一次（用户上次可能点了「放弃」以外的操作）。
                    resumePrompted = false;
                    // 新句柄是新一轮握手：设备名要重新取，别拿上一段会话的名字冒充。
                    peerNameRecorded = false;
                    savedDisplayPublished = false;
                    automaticDisplayApplied = false;
                    SessionUi.INSTANCE.setSavedDisplaySettings(false);
                    pendingDisplayMode = null;
                    SessionUi.INSTANCE.setDisplayRequestPending(false);
                    SessionUi.INSTANCE.setDisplayModeIssue("");
                    modeSwitchFramesBase = -1;
                    deferredDisplayScale = 0;
                    saveScaleRequestId = 0;
                    scaleQueryRequestId = 0;
                    SessionUi.INSTANCE.setScaleLoading(false);
                    SessionUi.INSTANCE.setScaleSaving(false);
                    SessionUi.INSTANCE.setScaleError("");
                }
                // 断点数据继续写（供自动续传用），但状态行上不挂「上次未完成 N 个」。
                syncPendingProgress();
                // 身份未确认时不跑任何外发动作：剪贴板、麦克风、自动录制都等用户点了「信任」。
                if (stats.state == 2 && ensureDeviceTrust()) {
                    String target = Native.connectedTarget(handle);
                    if (target != null && !target.isEmpty() && !target.equals(connAddr)) {
                        if (deviceStore().recordResolvedAddress(connAddr, target, Native.peerFingerprint(handle))) {
                            connAddr = target;
                            getIntent().putExtra("addr", target);
                        } else {
                            Log.w(TAG, "Resolved route not saved: oldLength=" + connAddr.length() + " targetLength=" + target.length());
                        }
                    } else if (connCode != null && connCode.startsWith("ORP1-") && (target == null || target.isEmpty())) {
                        Log.w(TAG, "Offline connection has no resolved route metadata");
                    }
                    connCode = null;
                    connPair = null;
                    allowPresence = true;
                    // 指纹已核对：这时才允许把对端自报的设备名写进本地记录（标题会用它）。
                    recordPeerDeviceName();
                    if (!savedDisplayPublished) publishSavedDisplay();
                    if (!automaticDisplayApplied && stats.frames > 0
                            && SessionUi.INSTANCE.getSavedDisplaySettings()
                            && SessionUi.INSTANCE.getCanSetDisplayMode()) {
                        automaticDisplayApplied = applySavedDisplay();
                    }
                    // 握手成功且画面尺寸已知后才建采集器：几何换算要视图/视频两组尺寸。
                    ensureInputCapture();
                    pollClipboard();
                    refreshRecordState();
                    // 自动化录制：连上后开一段，到点自己停（走真实链路，不另写一套）。
                    if (autoRecordMs > 0 && !autoRecordStarted && !recOn) {
                        autoRecordStarted = true;
                        toggleRecord();
                        ui.postDelayed(new Runnable() {
                            @Override
                            public void run() {
                                if (recOn) {
                                    toggleRecord();
                                }
                            }
                        }, autoRecordMs);
                    }
                    maybeStartAudio();
                    // 麦克风：用户开了就一直上行，断线重连后自动恢复（录音句柄绑定旧会话，得重建）。
                    if (micOn) {
                        startMic();
                    }
                }
                statusView.setText(qualityLine(text));
                if (infoVisible) {
                    refreshInfoPanel();
                }
                // 浮层每拍都刷：状态文字、指示点、信息正文一起走，避免三处各刷各的。
                syncOverlayState(text);
            }
            ui.postDelayed(this, 500);
        }
    };

    // ---- 剪贴板同步 ----

    /** 一拍一次：先收对端再发本地变化；顺序反了会把刚写进来的内容当成新变化回弹。 */
    private void pollClipboard() {
        if (!clipboardSync || handle == 0) {
            return;
        }
        pollClipboardImage();
        String incoming = Native.takeClipboard(handle);
        if (incoming != null && !incoming.isEmpty()
                && !incoming.equals(lastClipApplied) && !incoming.equals(lastClipSent)) {
            if (setSystemClipboard(incoming)) {
                lastClipApplied = incoming;
                lastClipSent = incoming;
                Log.i(TAG, "剪贴板 <- 被控端 len=" + incoming.length());
            }
        }
        String local = readSystemClipboard();
        if (local != null && !clipBaselineReady) {
            // 第一次读到的真值只当基线，不发：那是连接之前就存在的内容。
            lastClipSent = local;
            lastClipApplied = local;
            clipBaselineReady = true;
            Log.i(TAG, "剪贴板基线已建立 len=" + local.length());
            return;
        }
        if (local != null && !local.isEmpty() && !local.equals(lastClipSent)
                && !local.equals(lastClipApplied)) {
            if (Native.sendClipboard(handle, local) == 0) {
                lastClipSent = local;
                Log.i(TAG, "剪贴板 -> 被控端 len=" + local.length());
            }
        }
    }


    /** 剪贴板图片：收一张落相册，本机复制了图就发一张出去；不走系统剪贴板——Android 剪贴板要 ContentProvider + 授予读权限，应用一退出授权就悬空，相册也没有「留着上一张」的歧义。 */
    private void pollClipboardImage() {
        if (!clipboardSync || handle == 0) {
            return;
        }
        int need = Native.clipboardImageSize(handle);
        if (need > 0) {
            if (clipImgBuf == null || clipImgBuf.capacity() < need) {
                clipImgBuf = java.nio.ByteBuffer.allocateDirect(need)
                        .order(java.nio.ByteOrder.nativeOrder());
            }
            int[] dims = new int[2];
            int n = Native.takeClipboardImage(handle, clipImgBuf, dims);
            if (n > 0 && dims[0] > 0 && dims[1] > 0) {
                saveClipboardImageToGallery(n, dims[0], dims[1]);
            } else if (n < 0) {
                Log.w(TAG, "剪贴板图片读取失败 rc=" + n + " need=" + need);
            }
        }
        Uri uri = readClipboardImageUri();
        if (uri != null && !uri.toString().equals(lastClipImgUri) && !clipImgBusy) {
            lastClipImgUri = uri.toString();
            sendClipboardImage(uri);
        }
    }

    /** 系统剪贴板里如果是一张图，返回它的 URI；纯文本返回 null。 */
    private Uri readClipboardImageUri() {
        try {
            android.content.ClipboardManager cm = clipboardManager();
            if (cm == null || !cm.hasPrimaryClip()) {
                return null;
            }
            ClipData clip = cm.getPrimaryClip();
            if (clip == null || clip.getItemCount() == 0) {
                return null;
            }
            Uri uri = clip.getItemAt(0).getUri();
            if (uri == null) {
                return null;
            }
            String type = getContentResolver().getType(uri);
            return type != null && type.startsWith("image/") ? uri : null;
        } catch (RuntimeException e) {
            return null;
        }
    }

    /** 解码 → 缩到 4 MP 以内 → 转 BGRA → 交给 Rust。全过程在后台线程。 */
    private void sendClipboardImage(Uri uri) {
        clipImgBusy = true;
        Thread t = new Thread(() -> {
            try {
                Bitmap src = decodeClipboardBitmap(uri);
                if (src == null) {
                    Log.w(TAG, "剪贴板图片解码失败 " + uri);
                    return;
                }
                sendClipboardBitmap(src);
            } finally {
                clipImgBusy = false;
            }
        }, "hrafnspan-clipimg");
        t.start();
    }

    /** 自动化入口：直接把某个文件当剪贴板图片发出去（真机脚本没法往系统剪贴板塞图）。 */
    private void sendClipboardImageFromPath(String path) {
        clipImgBusy = true;
        Thread t = new Thread(() -> {
            try {
                Bitmap src = android.graphics.BitmapFactory.decodeFile(path);
                if (src == null) {
                    Log.w(TAG, "剪贴板图片解码失败 " + path);
                    return;
                }
                sendClipboardBitmap(src);
            } finally {
                clipImgBusy = false;
            }
        }, "hrafnspan-clipimg-file");
        t.start();
    }

    /** 已经是 Bitmap 的情况（URI 解码与文件直读共用）：转 BGRA 交给 Rust。 */
    private void sendClipboardBitmap(Bitmap src) {
        try {
                Bitmap scaled = clampBitmap(src);
                int w = scaled.getWidth();
                int h = scaled.getHeight();
                int[] argb = new int[w * h];
                scaled.getPixels(argb, 0, w, 0, 0, w, h);
                java.nio.ByteBuffer bgra = java.nio.ByteBuffer.allocateDirect(w * h * 4)
                        .order(java.nio.ByteOrder.nativeOrder());
                for (int px : argb) {
                    bgra.put((byte) (px & 0xFF));          // B
                    bgra.put((byte) ((px >> 8) & 0xFF));   // G
                    bgra.put((byte) ((px >> 16) & 0xFF));  // R
                    bgra.put((byte) ((px >>> 24) & 0xFF)); // A
                }
                bgra.position(0);
                int rc = Native.sendClipboardImage(handle, w, h, bgra, w * h * 4);
                if (rc == 0) {
                    Log.i(TAG, "剪贴板图片 -> 被控端 " + w + "x" + h);
                } else {
                    Log.w(TAG, "剪贴板图片发送失败 rc=" + rc);
                }
                if (scaled != src) {
                    scaled.recycle();
                }
                src.recycle();
        } catch (RuntimeException | OutOfMemoryError e) {
            Log.w(TAG, "剪贴板图片处理失败：" + e);
        }
    }

    private Bitmap decodeClipboardBitmap(Uri uri) {
        try (InputStream in = getContentResolver().openInputStream(uri)) {
            if (in == null) {
                return null;
            }
            android.graphics.BitmapFactory.Options probe = new android.graphics.BitmapFactory.Options();
            probe.inJustDecodeBounds = true;
            android.graphics.BitmapFactory.decodeStream(in, null, probe);
            android.graphics.BitmapFactory.Options opts = new android.graphics.BitmapFactory.Options();
            opts.inSampleSize = sampleSizeFor(probe.outWidth, probe.outHeight);
            opts.inPreferredConfig = Bitmap.Config.ARGB_8888;
            try (InputStream again = getContentResolver().openInputStream(uri)) {
                return again == null ? null : android.graphics.BitmapFactory.decodeStream(again, null, opts);
            }
        } catch (java.io.IOException | RuntimeException | OutOfMemoryError e) {
            Log.w(TAG, "剪贴板图片解码失败：" + e);
            return null;
        }
    }

    /** 只按 2 的幂降采样，代价最小；上限 4 MP（约 16 MB BGRA，正好卡在协议与手机内存之间）。 */
    private static int sampleSizeFor(int w, int h) {
        int sample = 1;
        while ((long) (w / sample) * (h / sample) > 4_000_000L) {
            sample *= 2;
        }
        return sample;
    }

    private static Bitmap clampBitmap(Bitmap src) {
        int w = src.getWidth();
        int h = src.getHeight();
        if ((long) w * h <= 4_000_000L) {
            return src;
        }
        double scale = Math.sqrt(4_000_000.0 / ((double) w * h));
        return Bitmap.createScaledBitmap(src, (int) (w * scale), (int) (h * scale), true);
    }

    /** BGRA → ARGB → 相册（Pictures/Hrafnspan）。 */
    private void saveClipboardImageToGallery(int bytes, int w, int h) {
        try {
            int pixels = w * h;
            int[] argb = new int[pixels];
            clipImgBuf.position(0);
            for (int i = 0; i < pixels; i++) {
                int b = clipImgBuf.get() & 0xFF;
                int g = clipImgBuf.get() & 0xFF;
                int r = clipImgBuf.get() & 0xFF;
                int a = clipImgBuf.get() & 0xFF;
                argb[i] = (a << 24) | (r << 16) | (g << 8) | b;
            }
            Bitmap bmp = Bitmap.createBitmap(argb, w, h, Bitmap.Config.ARGB_8888);
            ContentValues values = new ContentValues();
            String name = "hrafnspan-" + System.currentTimeMillis() + ".png";
            values.put(MediaStore.Images.Media.DISPLAY_NAME, name);
            values.put(MediaStore.Images.Media.MIME_TYPE, "image/png");
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                values.put(MediaStore.Images.Media.RELATIVE_PATH, "Pictures/Hrafnspan");
                values.put(MediaStore.Images.Media.IS_PENDING, 1);
            }
            Uri target = getContentResolver().insert(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, values);
            if (target == null) {
                Log.w(TAG, "相册插入失败，剪贴板图片丢弃 " + w + "x" + h);
                bmp.recycle();
                return;
            }
            try (java.io.OutputStream out = getContentResolver().openOutputStream(target)) {
                if (out == null || !bmp.compress(Bitmap.CompressFormat.PNG, 100, out)) {
                    Log.w(TAG, "剪贴板图片写入失败");
                }
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                ContentValues done = new ContentValues();
                done.put(MediaStore.Images.Media.IS_PENDING, 0);
                getContentResolver().update(target, done, null, null);
            }
            bmp.recycle();
            Log.i(TAG, "剪贴板图片 -> 相册 " + w + "x" + h + " (" + bytes + " 字节)");
            runOnUiThread(() -> android.widget.Toast.makeText(this,
                    "已保存被控端剪贴板图片到相册（" + w + "x" + h + "）",
                    android.widget.Toast.LENGTH_SHORT).show());
        } catch (Exception | OutOfMemoryError e) {
            // 相册写入会抛 IOException（openOutputStream），比 RuntimeException 更宽。
            Log.w(TAG, "剪贴板图片落盘失败：" + e);
        }
    }

    private android.content.ClipboardManager clipboardManager() {
        return (android.content.ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
    }

    /** 后台时系统会直接返回 null/空（Android 10 起限制），这里吞掉异常按「没有内容」处理。 */
    private String readSystemClipboard() {
        try {
            android.content.ClipboardManager cm = clipboardManager();
            if (cm == null || !cm.hasPrimaryClip()) {
                return null;
            }
            ClipData clip = cm.getPrimaryClip();
            if (clip == null || clip.getItemCount() == 0) {
                return null;
            }
            CharSequence cs = clip.getItemAt(0).coerceToText(this);
            return cs == null ? null : cs.toString();
        } catch (RuntimeException e) {
            return null;
        }
    }

    private boolean setSystemClipboard(String text) {
        try {
            android.content.ClipboardManager cm = clipboardManager();
            if (cm == null) {
                return false;
            }
            cm.setPrimaryClip(ClipData.newPlainText("hrafnspan", text));
            return true;
        } catch (RuntimeException e) {
            Log.w(TAG, "写剪贴板失败：" + e);
            return false;
        }
    }

    private static String formatRate(long bytes) {
        // 累计字节 -> Mbps 只能算平均；要瞬时值得自己记时间，这里够判断通不通。
        double mbps = bytes * 8.0 / 1_000_000.0;
        return String.format("累计 %.1f Mb", mbps);
    }

    private static final long LONG_PRESS_MS = 500;

    private final Runnable longPressTask = new Runnable() {
        @Override
        public void run() {
            if (inputMapper != null) {
                inputMapper.onLongPress(SystemClock.uptimeMillis());
            }
        }
    };

    /** 惯性滚动的驱动：16ms 一次，没有惯性时 onTick 立即返回，开销可以忽略。 */
    private final Runnable tickTask = new Runnable() {
        @Override
        public void run() {
            if (inputMapper != null) {
                inputMapper.onTick(SystemClock.uptimeMillis());
            }
            ui.postDelayed(this, 16);
        }
    };

    /** 把一次触摸事件交给语义层：坐标一律用 View 像素，只在 Sink 里换算成桌面像素一次。 */
    private boolean forwardTouch(MotionEvent event) {
        // 原始流优先：被采集器消费的笔/手指不能再交给语义层，否则同一根手指会被注入两次。
        if (penCapture != null && penCapture.onTouchEvent(event)) {
            return true;
        }
        if (touchCapture != null && touchCapture.onTouchEvent(event)) {
            return true;
        }
        if (inputMapper == null) {
            return false;
        }
        long now = SystemClock.uptimeMillis();
        int action = event.getActionMasked();
        int pointers = event.getPointerCount();
        switch (action) {
            case MotionEvent.ACTION_DOWN:
                ui.removeCallbacks(longPressTask);
                inputMapper.onDown((int) event.getX(), (int) event.getY(), now);
                ui.postDelayed(longPressTask, LONG_PRESS_MS);
                break;
            case MotionEvent.ACTION_POINTER_DOWN:
                ui.removeCallbacks(longPressTask);
                if (pointers >= 2) {
                    inputMapper.onSecondDown((int) event.getX(0), (int) event.getY(0),
                            (int) event.getX(1), (int) event.getY(1), now);
                }
                break;
            case MotionEvent.ACTION_MOVE:
                if (pointers >= 2) {
                    inputMapper.onTwoMove((int) event.getX(0), (int) event.getY(0),
                            (int) event.getX(1), (int) event.getY(1));
                } else {
                    inputMapper.onMove((int) event.getX(), (int) event.getY(), now);
                }
                break;
            case MotionEvent.ACTION_POINTER_UP:
                ui.removeCallbacks(longPressTask);
                inputMapper.onSecondUp(now);
                break;
            case MotionEvent.ACTION_UP:
                ui.removeCallbacks(longPressTask);
                inputMapper.onUp((int) event.getX(), (int) event.getY(), now);
                break;
            case MotionEvent.ACTION_CANCEL:
                ui.removeCallbacks(longPressTask);
                inputMapper.onCancel();
                break;
            default:
                break;
        }
        return true;
    }

    private static boolean isExternalMouse(MotionEvent event) {
        return event.isFromSource(android.view.InputDevice.SOURCE_MOUSE)
                || event.getToolType(0) == MotionEvent.TOOL_TYPE_MOUSE;
    }

    /** All uncaptured mouse events use coordinates local to the video surface. */
    private boolean forwardAbsoluteMouse(MotionEvent event) {
        if (!remoteKeyContext() || videoWidth <= 0 || videoHeight <= 0) return false;
        int action = event.getActionMasked();
        if (action == MotionEvent.ACTION_HOVER_EXIT) return true;
        if (action == MotionEvent.ACTION_CANCEL) {
            updateMouseButtons(0);
            return true;
        }
        sendAbsolute((int) event.getX(), (int) event.getY());
        int state = event.getButtonState();
        if (action == MotionEvent.ACTION_BUTTON_PRESS) state |= event.getActionButton();
        if (action == MotionEvent.ACTION_BUTTON_RELEASE) state &= ~event.getActionButton();
        if (action == MotionEvent.ACTION_UP) state = 0;
        updateMouseButtons(state);
        if (action == MotionEvent.ACTION_SCROLL) forwardMouseWheel(event);
        return true;
    }

    @Override
    public boolean onGenericMotionEvent(MotionEvent event) {
        if (inputMapper == null || isExternalMouse(event)) {
            return super.onGenericMotionEvent(event);
        }
        int action = event.getActionMasked();
        if (action == MotionEvent.ACTION_SCROLL) {
            float v = event.getAxisValue(MotionEvent.AXIS_VSCROLL);
            float h = event.getAxisValue(MotionEvent.AXIS_HSCROLL);
            // Android 的滚轮轴正方向是“向上/向左”，Windows 的 +120 也是向上，符号直接对应。
            if (v != 0) {
                inputMapper.onWheelAxis(v > 0 ? 1 : -1, false);
            }
            if (h != 0) {
                inputMapper.onWheelAxis(h > 0 ? 1 : -1, true);
            }
            return true;
        }
        if (action == MotionEvent.ACTION_HOVER_MOVE) {
            inputMapper.onHoverMove((int) event.getX(), (int) event.getY());
            return true;
        }
        return super.onGenericMotionEvent(event);
    }

    // ---- 语义层到线上事件的桥接 ----

    private final TouchMapper.Sink inputSink = new TouchMapper.Sink() {
        @Override
        public void moveTo(int x, int y) {
            sendAbsolute(x, y);
        }

        @Override
        public void moveBy(int dx, int dy) {
            sendRelativePixels(dx, dy);
        }

        @Override
        public void button(int button, boolean down) {
            Native.sendInput(handle, down ? 1 : 2, button, remoteCursorX, remoteCursorY);
        }

        @Override
        public void wheel(int notches, boolean horizontal, boolean ctrl) {
            sendWheel(notches, horizontal, ctrl);
        }
    };

    private int toRemoteX(int viewX) {
        int w = surfaceView.getWidth();
        if (videoWidth <= 0 || w <= 0) return viewX;
        return clamp(viewX * videoWidth / w, 0, videoWidth - 1);
    }

    private int toRemoteY(int viewY) {
        int h = surfaceView.getHeight();
        if (videoHeight <= 0 || h <= 0) return viewY;
        return clamp(viewY * videoHeight / h, 0, videoHeight - 1);
    }

    private void sendAbsolute(int viewX, int viewY) {
        remoteCursorX = toRemoteX(viewX);
        remoteCursorY = toRemoteY(viewY);
        Native.sendInput(handle, 0, remoteCursorX, remoteCursorY, 0);
    }

    /** 相对移动：桌面像素的增量，kind=6（MouseMoveRelative）。 */
    private void sendRelativePixels(int dx, int dy) {
        if (videoWidth > 0) remoteCursorX = clamp(remoteCursorX + dx, 0, videoWidth - 1);
        if (videoHeight > 0) remoteCursorY = clamp(remoteCursorY + dy, 0, videoHeight - 1);
        Native.sendInput(handle, 6, dx, dy, 0);
    }

    private void sendWheel(int notches, boolean horizontal, boolean ctrl) {
        if (notches == 0) return;
        int mods = stickyMods;
        if (ctrl) mods |= MOD_CTRL;
        // 水平滚动没有单独的线上事件：Windows 生态的通用做法是 Shift+滚轮。
        if (horizontal) mods |= MOD_SHIFT;
        pressMods(mods);
        int step = notches > 0 ? 1 : -1;
        for (int i = 0; i < Math.abs(notches); i++) {
            Native.sendInput(handle, 3, step * 120, remoteCursorX, remoteCursorY);
        }
        releaseMods(mods);
        if (stickyMods != 0) {
            stickyMods = 0;
            updateToolLabels();
        }
    }

    // ---- 修饰键 ----

    private int stickyPressed;

    private static int modVk(int mask) {
        switch (mask) {
            case MOD_CTRL: return 0x11;
            case MOD_SHIFT: return 0x10;
            case MOD_ALT: return 0x12;
            case MOD_WIN: return 0x5B;
            default: return 0;
        }
    }

    private static int modScan(int mask) {
        switch (mask) {
            case MOD_CTRL: return 0x1D;
            case MOD_SHIFT: return 0x2A;
            case MOD_ALT: return 0x38;
            case MOD_WIN: return 0x5B;
            default: return 0;
        }
    }

    private void pressMods(int mods) {
        int[] all = {MOD_CTRL, MOD_SHIFT, MOD_ALT, MOD_WIN};
        for (int m : all) {
            if ((mods & m) != 0) {
                Native.sendInput(handle, 4, modVk(m), modScan(m), 0);
            }
        }
    }

    private void releaseMods(int mods) {
        int[] all = {MOD_CTRL, MOD_SHIFT, MOD_ALT, MOD_WIN};
        for (int m : all) {
            if ((mods & m) != 0) {
                Native.sendInput(handle, 5, modVk(m), modScan(m), 0);
            }
        }
    }

    // ---- 外接鼠标捕获 ----

    private int capturedButtons;

    private void setMouseCapture(boolean on) {
        mouseCapture = on;
        if (on) {
            surfaceView.requestFocus();
            try {
                surfaceView.requestPointerCapture();
                Log.i(TAG, "指针捕获开启");
            } catch (Exception e) {
                mouseCapture = false;
                Log.w(TAG, "指针捕获失败：" + e);
            }
        } else {
            try {
                surfaceView.releasePointerCapture();
            } catch (Exception ignored) {
            }
            updateMouseButtons(0);
            Log.i(TAG, "指针捕获关闭");
        }
        updateToolLabels();
        prefs.edit().putBoolean("mouse.capture", mouseCapture).apply();
    }

    /** 捕获状态下 MotionEvent 的坐标就是相对位移，直接按桌面像素转发。 */
    private boolean forwardCapturedPointer(MotionEvent event) {
        if (!remoteKeyContext()) {
            updateMouseButtons(0);
            return false;
        }
        int action = event.getActionMasked();
        if (action == MotionEvent.ACTION_MOVE) {
            float g = inputMapper.getGain();
            int dx = Math.round(event.getX() * g);
            int dy = Math.round(event.getY() * g);
            if (dx != 0 || dy != 0) sendRelativePixels(dx, dy);
            updateMouseButtons(event.getButtonState());
            return true;
        }
        if (action == MotionEvent.ACTION_SCROLL) {
            forwardMouseWheel(event);
            return true;
        }
        int state = event.getButtonState();
        if (action == MotionEvent.ACTION_BUTTON_PRESS) state |= event.getActionButton();
        if (action == MotionEvent.ACTION_BUTTON_RELEASE) state &= ~event.getActionButton();
        if (action == MotionEvent.ACTION_CANCEL || action == MotionEvent.ACTION_UP) state = 0;
        updateMouseButtons(state);
        return true;
    }

    private void forwardMouseWheel(MotionEvent event) {
        float v = event.getAxisValue(MotionEvent.AXIS_VSCROLL);
        float h = event.getAxisValue(MotionEvent.AXIS_HSCROLL);
        if (v != 0) sendWheel(v > 0 ? 1 : -1, false, false);
        if (h != 0) sendWheel(h > 0 ? 1 : -1, true, false);
    }

    private void updateMouseButtons(int state) {
        int diff = state ^ capturedButtons;
        if ((diff & MotionEvent.BUTTON_PRIMARY) != 0) {
            Native.sendInput(handle, (state & MotionEvent.BUTTON_PRIMARY) != 0 ? 1 : 2,
                    0, remoteCursorX, remoteCursorY);
        }
        if ((diff & MotionEvent.BUTTON_SECONDARY) != 0) {
            Native.sendInput(handle, (state & MotionEvent.BUTTON_SECONDARY) != 0 ? 1 : 2,
                    1, remoteCursorX, remoteCursorY);
        }
        if ((diff & MotionEvent.BUTTON_TERTIARY) != 0) {
            Native.sendInput(handle, (state & MotionEvent.BUTTON_TERTIARY) != 0 ? 1 : 2,
                    2, remoteCursorX, remoteCursorY);
        }
        capturedButtons = state;
    }

    // ---- 工具条 ----

    /** 工具条上的圆角胶囊：每个按钮自带底色，选中态用蓝色描边 + 深蓝底，不改字色。 */
    /** 拿到 AudioFormat 之后再建播放端：采样率/声道由被控端决定，提前建只能猜。 */
    private void maybeStartAudio() {
        if (audioPlayer != null || !soundOn || handle == 0) {
            return;
        }
        if (Native.audioFormat(handle, audioFmt) != 1) {
            return;
        }
        AudioPlayer p = new AudioPlayer(handle, audioFmt[0], audioFmt[1]);
        if (p.start()) {
            audioPlayer = p;
            Log.i(TAG, "音频参数 " + audioFmt[0] + " Hz " + audioFmt[1] + " 声道，开始播放");
        } else {
            // 设备没有 Opus 解码器（或声卡被占用）：记一次就够，别每 500ms 刷屏。
            soundOn = false;
            prefs.edit().putBoolean("sound.on", false).apply();
            updateToolLabels();
            Log.w(TAG, "声音不可用，已自动关闭");
        }
    }

    /** 链路指示灯：绿=稳定，黄=近 500 ms 有新丢帧或实际帧率低于目标 60%，红=没在串流；帧率做指数平滑防抖。 */
    private CharSequence qualityLine(String text) {
        int color;
        if (stats.state != 2) {
            color = 0xFFFF8A80;
            qualityFps = -1;
        } else {
            long dDrop = stats.dropped - lastQualityDropped;
            long dFrames = stats.frames - lastQualityFrames;
            double got = dFrames * 2.0; // 一拍 500 ms
            qualityFps = qualityFps < 0 ? got : qualityFps * 0.7 + got * 0.3;
            boolean slow = qualityFps < Math.max(1, connFps) * 0.6;
            color = (dDrop > 0 || slow) ? 0xFFFFC46B : 0xFF6EE7A8;
        }
        lastQualityDropped = stats.dropped;
        lastQualityFrames = stats.frames;
        lastQualityColor = color == 0xFF6EE7A8 ? 0 : (color == 0xFFFFC46B ? 1 : 2);

        android.text.SpannableString s = new android.text.SpannableString("● " + text);
        s.setSpan(new android.text.style.ForegroundColorSpan(color), 0, 1,
                android.text.Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
        return s;
    }

    /** 收起/展开整行工具条与状态行；收起后只留左上角把手，画面区域完全交还给远端。 */
    private void setUiHidden(boolean hidden) {
        uiHidden = hidden;
        toolBar.setVisibility(hidden ? View.GONE : View.VISIBLE);
        statusView.setVisibility(hidden ? View.GONE : View.VISIBLE);
        uiToggle.setVisibility(hidden ? View.VISIBLE : View.GONE);
        if (hidden) {
            infoVisible = false;
        }
        infoPanel.setVisibility(infoVisible && !hidden ? View.VISIBLE : View.GONE);
        SessionUi.INSTANCE.setHidden(hidden);
        Log.i(TAG, "工具条 -> " + (hidden ? "收起" : "展开"));
    }

    /** 信息面板里标签（「地址」「编码」…）的颜色：次要色，和值分开。 */
    private static final int INFO_LABEL_COLOR = 0xB8C3CCD9;
    /** 信息面板正文与标题的颜色。 */
    private static final int INFO_TEXT_COLOR = 0xFFE9EDF5;

    /** 重绘信息面板：标题加粗、标签染次要色，值保持正文色；buildInfoText 仍只返回纯 String。 */
    private void refreshInfoPanel() {
        android.text.SpannableStringBuilder sb = new android.text.SpannableStringBuilder();
        int titleStart = sb.length();
        sb.append("会话信息");
        sb.setSpan(new android.text.style.StyleSpan(android.graphics.Typeface.BOLD),
                titleStart, sb.length(), android.text.Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
        sb.setSpan(new android.text.style.ForegroundColorSpan(INFO_TEXT_COLOR),
                titleStart, sb.length(), android.text.Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
        for (String line : buildInfoText().split("\n", -1)) {
            sb.append('\n');
            int lineStart = sb.length();
            sb.append(line);
            // buildInfoText 用「标签 + 4 个空格」对齐，前两个空格就是标签边界。
            int labelEnd = line.indexOf("  ");
            if (labelEnd > 0) {
                sb.setSpan(new android.text.style.ForegroundColorSpan(INFO_LABEL_COLOR),
                        lineStart, lineStart + labelEnd, android.text.Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
            }
        }
        infoPanel.setText(sb);
    }

    /** 实际在跑的编码名：问原生层，不写死（H.265 会话写死会像被回退过）。 */
    private String liveCodecLabel() {
        int id = handle != 0 ? Native.getCodec(handle) : -1;
        String value = id == 0 ? SessionDefaults.CODEC_RAW
                : id == 2 ? SessionDefaults.CODEC_H265 : SessionDefaults.CODEC_H264;
        return SessionDefaults.Companion.codecLabel(value);
    }

    /** 状态行/通知/信息面板用的画面尺寸：HEVC 下 OrStats.width 恒为 0，只能取解码器 INFO_OUTPUT_FORMAT_CHANGED 记下的值。 */
    /** 把「被控端能不能改显示模式」同步给界面：只在值变化时写 Compose 状态；拿不到时保持现状。 */
    /** 进入「正在切分辨率」过渡态：只在收到目标尺寸画面或 25 秒超时时撤。 */
    private void beginDisplayModeSwitch(String label, int width, int height) {
        if (deferredDisplayScale <= 0) return;
        if (decodedWidth == width && decodedHeight == height) {
            applyDeferredDisplayScale();
            return;
        }
        modeSwitchFramesBase = stats.frames;
        modeSwitchWidth = width;
        modeSwitchHeight = height;
        modeSwitchDeadlineMs = android.os.SystemClock.elapsedRealtime() + 25_000;
        Log.i(TAG, "切换到 " + label + " 后应用已保存的缩放");
    }

    private void trackDisplayRequest(int result, String preference) {
        if (result != 0) {
            deferredDisplayScale = 0;
            SessionUi.INSTANCE.setDisplayModeIssue("未能发送显示设置");
            return;
        }
        pendingDisplayMode = reapplyingDeviceDisplay ? "applysaveddisplay" : preference;
        pendingDisplayDeadline = android.os.SystemClock.elapsedRealtime() + 30_000;
        SessionUi.INSTANCE.setDisplayRequestPending(true);
        SessionUi.INSTANCE.setDisplayModeIssue("");
    }

    private void pollDisplayModeReply() {
        String raw = Native.displayModeReply(handle);
        if (pendingDisplayMode == null) return;
        boolean missing = raw == null || raw.isEmpty();
        if (missing && android.os.SystemClock.elapsedRealtime() < pendingDisplayDeadline) return;
        String preference = pendingDisplayMode;
        pendingDisplayMode = null;
        SessionUi.INSTANCE.setDisplayRequestPending(false);
        try {
            if (missing) {
                SessionUi.INSTANCE.setDisplayModeIssue("被控端未确认显示设置");
            } else {
                org.json.JSONObject reply = new org.json.JSONObject(raw);
                if (reply.getBoolean("ok")) {
                    if (!"applysaveddisplay".equals(preference)) rememberDeviceDisplay(preference, null);
                    beginDisplayModeSwitch("保存的模式", reply.getInt("width"), reply.getInt("height"));
                    return;
                }
                String message = reply.optString("message", "被控端未能切换显示模式");
                Log.w(TAG, "显示模式切换失败 " + message);
                SessionUi.INSTANCE.setDisplayModeIssue(message);
            }
        } catch (org.json.JSONException error) {
            SessionUi.INSTANCE.setDisplayModeIssue("无法读取被控端的显示设置结果");
        }
        deferredDisplayScale = 0;
    }

    /** 每拍检查过渡态该不该撤：画面重新出帧就撤，超时也撤（不能让提示永远挂着）。 */
    private void tickDisplayModeSwitch() {
        if (modeSwitchFramesBase < 0) return;
        if (decodedWidth == modeSwitchWidth && decodedHeight == modeSwitchHeight
                && stats.frames > modeSwitchFramesBase) {
            modeSwitchFramesBase = -1;
            applyDeferredDisplayScale();
        } else if (android.os.SystemClock.elapsedRealtime() > modeSwitchDeadlineMs) {
            modeSwitchFramesBase = -1;
            deferredDisplayScale = 0;
        }
    }

    /** 面板「改分辨率」类动作的统一闸门：true 表示已拦下并提示，调用方直接收手。 */
    private boolean displayModeBlocked() {
        if (SessionUi.INSTANCE.getCanSetDisplayMode()) return false;
        Log.i(TAG, "忽略改分辨率请求：被控端未声明显示调整能力");
        SessionUi.INSTANCE.setDisplayModeIssue("被控端未允许调整显示设置");
        return true;
    }

    private void syncDisplayModeCapability() {
        if (handle == 0) return;
        int can;
        try {
            can = Native.canSetDisplayMode(handle);
        } catch (UnsatisfiedLinkError e) {
            return;
        }
        if (can < 0) return;
        boolean allowed = can == 1;
        if (SessionUi.INSTANCE.getCanSetDisplayMode() != allowed) {
            SessionUi.INSTANCE.setCanSetDisplayMode(allowed);
            Log.i(TAG, "显示模式能力 " + (allowed ? "可用" : "不可用"));
        }
    }

    private int displayWidth() {
        // 优先级：解码器输出尺寸 > 原生层报的尺寸 > 布局尺寸（原生层宽高来自握手，改分辨率不会变）。
        if (decodedWidth > 0) return decodedWidth;
        return stats.width > 0 ? stats.width : videoWidth;
    }

    private int displayHeight() {
        if (decodedHeight > 0) return decodedHeight;
        return stats.height > 0 ? stats.height : videoHeight;
    }

    /** 信息面板正文的码率/网络/质量三行：目标+实测码率、RTT+帧间隔+抖动、丢包+FEC+队列；数据全来自原生快照。 */
    private String buildInfoText() {
        long upSec = sessionStartMs == 0 ? 0
                : Math.max(0, (System.currentTimeMillis() - sessionStartMs) / 1000);
        StatsText net = netStats;
        // 目标码率只在 ABR 报了值时才写；target=0 表示没有自适应目标，不能拿握手时的 connKbps 冒充。
        String target = net.targetLabel();
        if (target == null) {
            target = connKbps <= 0 ? "不限制（用户设定）" : "未上报（等待自适应首拍）";
        }
        String measured = net.hasMbps && net.mbps > 0
                ? String.format(java.util.Locale.US, "%.2f Mbps", net.mbps)
                : "—";
        int rtt = rttMs(handle);
        String rttText = rtt <= 0 ? "测量中" : rtt + " ms";
        String frameGap = linkStage != null && linkStage.frameMs > 0
                ? linkStage.frameMs + " ms" : "—";
        String jitter = net.jitterUs > 0
                ? String.format(java.util.Locale.US, "%.1f ms", StatsText.jitterMs(net.jitterUs))
                : "—";
        String actualTarget = handle == 0 ? "" : Native.connectedTarget(handle);
        return "地址    " + (actualTarget == null || actualTarget.isEmpty() ? connAddr : actualTarget)
                + "\n编码    " + liveCodecLabel()
                + "\n解码    " + decodeInfoLine()
                + "\n画面    " + displayWidth() + "x" + displayHeight()
                + "  " + String.format(java.util.Locale.US, "%.1f fps", stats.fpsX10 / 10.0)
                + "\n码率    " + target + "  实测 " + measured
                + "\n网络    RTT " + rttText + "  · 帧间隔 " + frameGap + "  · 抖动 " + jitter
                + "\n质量    丢包 " + String.format(java.util.Locale.US, "%.1f%%", net.lossPct)
                + "  · FEC 恢复 " + net.fec
                + "  · 接收队列 " + net.queue
                + "\n累计    " + String.format(java.util.Locale.US, "%.1f MB", stats.bytes / 1048576.0)
                + "  本地解码丢帧 " + stats.dropped
                + "\n会话    " + formatUptime(upSec)
                + "  重连尝试 " + reconnectAttempt + " 次"
                + (audioPlayer == null
                    ? "\n声音    关闭"
                    : "\n声音    " + audioPlayer.stats())
                + (micCapture == null
                    ? "\n麦克风  关闭"
                    : "\n麦克风  " + micCapture.stats());
    }

    /** 信息面板「解码」行：实际 codec 名 + 硬解/软解 + 均值/P95 耗时，用来确认真走了硬解。 */
    private String decodeInfoLine() {
        DecoderLoop active = decoder;
        String requested = decoderModeLabel(connDecoder);
        if (active == null) {
            return "未开始（" + requested + "）";
        }
        DecoderLoop.DecodeStats ds = active.decodeStats();
        if (ds.error != null) {
            return ds.error;
        }
        if (ds.codecName == null) {
            return "等待关键帧（" + requested + "）";
        }
        return ds.codecName
                + (ds.hardware ? " 硬解 " : " 软解 ")
                + String.format(java.util.Locale.US, "%.1f ms", ds.avgUs / 1000.0)
                + String.format(java.util.Locale.US, "  P95 %.1f ms", ds.p95Us / 1000.0)
                + "  " + ds.frames + " 帧";
    }

    private static String decoderModeLabel(String mode) {
        if (DecoderLoop.MODE_SOFTWARE.equals(mode)) {
            return "强制软解";
        }
        if (DecoderLoop.MODE_AUTO.equals(mode)) {
            return "自动";
        }
        return "硬解优先";
    }

    /** 解码器致命错误（如 software 模式找不到软解）；状态行常驻，不能被统计每拍覆盖掉。 */
    private String decodeErrorLine() {
        DecoderLoop active = decoder;
        if (active == null) {
            return null;
        }
        return active.decodeStats().error;
    }

    /** 往返时延；-1（空会话）或 0（还没测到）都当作「测量中」。 */
    private static int rttMs(long handle) {
        if (handle == 0) return -1;
        try {
            return Native.rttMs(handle);
        } catch (Throwable t) {
            return -1;
        }
    }

    /** 把传输快照推给浮层文件面板（文件名/百分比/字节/速率/剩余/失败原因）；percent=-1 表示总大小未知。 */
    private void publishTransfer(boolean active, String name, int percent, long sent, long total,
                                 double bps, String error) {
        SessionUi.INSTANCE.setTransferActive(active);
        SessionUi.INSTANCE.setTransferName(name == null ? "" : name);
        SessionUi.INSTANCE.setTransferPercent(percent);
        if (total > 0) {
            SessionUi.INSTANCE.setTransferBytes(
                    TransferStatus.formatBytes(sent) + " / " + TransferStatus.formatBytes(total));
        } else {
            SessionUi.INSTANCE.setTransferBytes(sent > 0 ? TransferStatus.formatBytes(sent) : "");
        }
        SessionUi.INSTANCE.setTransferSpeed(active ? TransferSpeed.format(bps).trim() : "");
        SessionUi.INSTANCE.setTransferEta(active ? transferEtaText(sent, total, bps) : "");
        SessionUi.INSTANCE.setTransferError(error == null ? "" : error);
        // 只有批量队列才有「取消排队」：单文件点取消没有实现（协议层没有中途掐断）。
        SessionUi.INSTANCE.setTransferCanCancel(active && sendQueueActive);
    }

    /** 剩余时间：只在速率可信时给，宁可空着也不编一个数字。 */
    private static String transferEtaText(long sent, long total, double bps) {
        if (bps <= 0 || total <= 0 || sent >= total) {
            return "";
        }
        long sec = Math.max(1L, Math.round((total - sent) / bps));
        if (sec < 60) {
            return "还剩 " + sec + " 秒";
        }
        return "还剩 " + (sec / 60) + " 分 " + (sec % 60) + " 秒";
    }

    /** 状态行第二行：线路 · RTT · 帧间隔 · 实测码率 · 丢包/FEC/抖动；0 与缺样本不显示，老 .so 缺字段只显示能确认的部分。 */
    private String metricsLine() {
        StringBuilder sb = new StringBuilder();
        String route = linkStage == null ? "" : ConnectStage.routeLabel(linkStage.route);
        if (route.isEmpty() && linkStage != null && linkStage.code == ConnectStage.STREAMING) {
            // 没配中继就只可能是直连；配了中继则直连/中继/打洞三种都可能，如实说不知道。
            route = statusRelayConfigured ? "中继/打洞" : "直连";
        }
        appendSegment(sb, route);
        int rtt = rttMs(handle);
        if (rtt > 0) {
            appendSegment(sb, "RTT " + rtt + " ms");
        }
        if (linkStage != null && linkStage.frameMs > 0) {
            appendSegment(sb, "帧间隔 " + linkStage.frameMs + " ms");
        } else {
            // 没有帧间隔样本时退回解码耗时，并明确标成「解码」而不是延迟。
            DecoderLoop active = decoder;
            DecoderLoop.DecodeStats ds = active == null ? null : active.decodeStats();
            if (ds != null && ds.codecName != null && ds.avgUs > 0) {
                appendSegment(sb, String.format(java.util.Locale.US, "解码 %.1f ms", ds.avgUs / 1000.0));
            }
        }
        // 实测码率是「这一秒真收到多少」，与面板里的 ABR 目标码率是两件事。
        StatsText net = netStats;
        appendSegment(sb, net.mbpsLabel());
        appendSegment(sb, net.lossLabel());
        appendSegment(sb, net.fecLabel());
        appendSegment(sb, net.jitterLabel());
        return sb.toString();
    }

    /** 往「 · 」分隔的一行里追加一段；null/空串不占位置（0 不显示的规则在 StatsText 里）。 */
    private static void appendSegment(StringBuilder sb, String segment) {
        if (segment == null || segment.isEmpty()) {
            return;
        }
        if (sb.length() > 0) {
            sb.append(" · ");
        }
        sb.append(segment);
    }



    /** 重读与状态行相关的设置（启动时一次，之后每 5 秒一次）。 */
    private void updateStatusPrefs() {
        try {
            SessionDefaults d = new SettingsStore(new SharedPrefsStore(prefs)).load();
            showStatusMetrics = d.getStatusMetrics();
            String relay = d.getRelayAddr();
            statusRelayConfigured = relay != null && !relay.isEmpty();
        } catch (Throwable t) {
            Log.w(TAG, "读状态行设置失败：" + t);
        }
    }

    private static String formatUptime(long sec) {
        long h = sec / 3600;
        long m = (sec % 3600) / 60;
        long s = sec % 60;
        return h > 0 ? String.format("%d:%02d:%02d", h, m, s) : String.format("%02d:%02d", m, s);
    }

    /** 把当前画面存成 PNG 进相册：SurfaceView 在独立合成层，View.draw 拿不到，只能用 PixelCopy；letterbox 黑边会一并进图。 */
    /** 抓一张桌面缩略图给首页设备卡片：同样走 PixelCopy，先缩到 360 宽；失败只打日志。 */
    private void saveDeviceThumbnail() {
        if (connAddr == null || connAddr.isEmpty() || surfaceView == null) return;
        int w = surfaceView.getWidth();
        int h = surfaceView.getHeight();
        if (w <= 0 || h <= 0) return;
        final int targetW = 360;
        final int targetH = Math.max(1, Math.round(targetW * (float) h / w));
        final Bitmap bmp = Bitmap.createBitmap(targetW, targetH, Bitmap.Config.ARGB_8888);
        try {
            PixelCopy.request(surfaceView, bmp, result -> {
                if (result == PixelCopy.SUCCESS) {
                    DeviceThumbCache.INSTANCE.save(this, connAddr, bmp);
                    Log.i(TAG, "设备缩略图已缓存 addr=" + connAddr);
                } else {
                    Log.w(TAG, "设备缩略图抓取失败 result=" + result);
                }
                bmp.recycle();
            }, new android.os.Handler(getMainLooper()));
        } catch (Throwable t) {
            Log.w(TAG, "设备缩略图抓取异常：" + t);
        }
    }

    private void saveScreenshot() {
        int w = surfaceView.getWidth();
        int h = surfaceView.getHeight();
        if (w <= 0 || h <= 0 || videoWidth <= 0) {
            toast("还没有画面可截");
            return;
        }
        final Bitmap bmp = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
        try {
            PixelCopy.request(surfaceView, bmp, new PixelCopy.OnPixelCopyFinishedListener() {
                @Override
                public void onPixelCopyFinished(int result) {
                    if (result != PixelCopy.SUCCESS) {
                        Log.w(TAG, "截图失败 result=" + result);
                        toast("截图失败（" + result + "）");
                        return;
                    }
                    String where = writeScreenshot(bmp);
                    if (where == null) {
                        toast("截图保存失败");
                    } else {
                        Log.i(TAG, "截图已保存 " + where);
                        toast("已保存到相册：" + where);
                    }
                }
            }, new Handler(Looper.getMainLooper()));
        } catch (IllegalArgumentException e) {
            // 某些设备在 surface 尺寸为 0 的瞬间会抛这个（刚断开/正在重建）。
            Log.w(TAG, "截图异常: " + e);
            toast("截图失败，画面正在重建");
        }
    }

    /** 写进 MediaStore（不用 WRITE_EXTERNAL_STORAGE：Android 10+ 走相册沙盒不需要权限）。 */
    private String writeScreenshot(Bitmap bmp) {
        String name = "hrafnspan-" + new java.text.SimpleDateFormat("yyyyMMdd-HHmmss", java.util.Locale.US)
                .format(new java.util.Date()) + ".png";
        ContentValues cv = new ContentValues();
        cv.put(MediaStore.Images.Media.DISPLAY_NAME, name);
        cv.put(MediaStore.Images.Media.MIME_TYPE, "image/png");
        cv.put(MediaStore.Images.Media.RELATIVE_PATH, "Pictures/Hrafnspan");
        cv.put(MediaStore.Images.Media.IS_PENDING, 1);
        Uri uri = null;
        try {
            uri = getContentResolver().insert(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, cv);
            if (uri == null) return null;
            try (java.io.OutputStream os = getContentResolver().openOutputStream(uri)) {
                if (os == null) return null;
                if (!bmp.compress(Bitmap.CompressFormat.PNG, 100, os)) return null;
            }
            cv.clear();
            cv.put(MediaStore.Images.Media.IS_PENDING, 0);
            getContentResolver().update(uri, cv, null, null);
            return "Pictures/Hrafnspan/" + name;
        } catch (Throwable t) {
            Log.w(TAG, "写相册失败: " + t);
            if (uri != null) {
                try { getContentResolver().delete(uri, null, null); } catch (Throwable ignored) { }
            }
            return null;
        }
    }

    private TextView toolButton() {
        TextView v = new TextView(this);
        v.setTextSize(12);
        v.setTextColor(0xEEFFFFFF);
        v.setGravity(Gravity.CENTER);
        v.setPadding(dp(12), dp(8), dp(12), dp(8));
        v.setBackground(pill(0x99101216, 0x22FFFFFF));
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        lp.leftMargin = dp(2);
        lp.rightMargin = dp(2);
        v.setLayoutParams(lp);
        return v;
    }

    private GradientDrawable pill(int color, int strokeColor) {
        GradientDrawable bg = new GradientDrawable();
        bg.setShape(GradientDrawable.RECTANGLE);
        bg.setColor(color);
        bg.setCornerRadius(dp(9));
        if (strokeColor != 0) {
            bg.setStroke(dp(1), strokeColor);
        }
        return bg;
    }

    private void setChipActive(TextView v, boolean on) {
        if (v == null) return;
        v.setBackground(on ? pill(0xCC1E3355, 0x996EA8FF) : pill(0x99101216, 0x22FFFFFF));
        v.setTextColor(on ? 0xFFFFFFFF : 0xEEFFFFFF);
    }

    private TextView stickyButton(final int mask, final String label) {
        TextView v = toolButton();
        v.setText(label);
        v.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View view) {
                stickyMods ^= mask;
                updateToolLabels();
            }
        });
        return v;
    }

    private void updateToolLabels() {
        if (modeToggle != null) modeToggle.setText(touchpadMode ? "触控板" : "触摸");
        if (keyboardCaptureToggle != null) {
            keyboardCaptureToggle.setText(keyboardCapture ? "键盘:独占" : "键盘:跟随");
        }
        if (mouseCaptureToggle != null) {
            mouseCaptureToggle.setText(mouseCapture ? "鼠标:捕获" : "鼠标:跟随");
        }
        if (stickyCtrl != null) {
            stickyCtrl.setText((stickyMods & MOD_CTRL) != 0 ? "[Ctrl]" : "Ctrl");
            stickyShift.setText((stickyMods & MOD_SHIFT) != 0 ? "[Shift]" : "Shift");
            stickyAlt.setText((stickyMods & MOD_ALT) != 0 ? "[Alt]" : "Alt");
            stickyWin.setText((stickyMods & MOD_WIN) != 0 ? "[Win]" : "Win");
        }
        // 选中态只靠底色/描边区分，文字保持原样，避免字宽跳动导致整条工具条重排。
        setChipActive(modeToggle, touchpadMode);
        setChipActive(keyboardCaptureToggle, keyboardCapture);
        setChipActive(mouseCaptureToggle, mouseCapture);
        setChipActive(stickyCtrl, (stickyMods & MOD_CTRL) != 0);
        setChipActive(stickyShift, (stickyMods & MOD_SHIFT) != 0);
        setChipActive(stickyAlt, (stickyMods & MOD_ALT) != 0);
        setChipActive(stickyWin, (stickyMods & MOD_WIN) != 0);
        if (micToggle != null) {
            micToggle.setText(micOn ? "麦克风:开" : "麦克风");
            setChipActive(micToggle, micOn);
        }
        if (soundToggle != null) {
            soundToggle.setText(soundOn ? "声音" : "声音:关");
        }
        setChipActive(soundToggle, soundOn);
        if (clipToggle != null) {
            clipToggle.setText(clipboardSync ? "剪贴板" : "剪贴板:关");
            setChipActive(clipToggle, clipboardSync);
        }
        syncOverlayFlags();
    }

    /** 把开关类状态同步给浮层；每拍都调，Compose 只在值真的变化时重组。 */
    private void syncOverlayFlags() {
        SessionUi.INSTANCE.setTouchpad(touchpadMode);
        SessionUi.INSTANCE.setKbd(keyboardCapture && RemoteInputService.Companion.getConnected());
        SessionUi.INSTANCE.setMouse(mouseCapture);
        SessionUi.INSTANCE.setMods(stickyMods);
        SessionUi.INSTANCE.setMicOn(micOn);
        SessionUi.INSTANCE.setSoundOn(soundOn);
        SessionUi.INSTANCE.setClipOn(clipboardSync);
        SessionUi.INSTANCE.setTyping(typingMode);
        SessionUi.INSTANCE.setFps(connFps);
        SessionUi.INSTANCE.setKbps(connKbps);
        SessionUi.INSTANCE.setEncoderText(netStats.encoderLabel());
        SessionUi.INSTANCE.setCodec(connCodec);
        // 实际在跑的编码要问原生层：切换中/回落时与用户选择不一致，面板两行都显示。
        int liveCodec = handle != 0 ? Native.getCodec(handle) : -1;
        SessionUi.INSTANCE.setCodecActual(liveCodec < 0 ? ""
                : (liveCodec == 0 ? SessionDefaults.CODEC_RAW
                : liveCodec == 2 ? SessionDefaults.CODEC_H265 : SessionDefaults.CODEC_H264));
        // 能力位图决定 H.265 能不能点：被控端没声明 CAP_CODEC_HEVC 就只能是 3（h264|raw）。
        int codecCaps = handle != 0 ? Native.codecCaps(handle) : 3;
        SessionUi.INSTANCE.setCodecCaps(codecCaps < 0 ? 3 : codecCaps);
    }

    private void syncOverlayState(String text) {
        if (handle != 0 && !SessionUi.INSTANCE.getPanel().isEmpty()) {
            publishOutputs();
            publishModes();
        }
        SessionUi.INSTANCE.setStatusText(text);
        SessionUi.INSTANCE.setStateColor(lastQualityColor);
        SessionUi.INSTANCE.setInfoText(buildInfoText());
        SessionUi.INSTANCE.setRecOn(recOn);
        if (recOn && recStartedMs > 0) {
            long sec = (System.currentTimeMillis() - recStartedMs) / 1000;
            SessionUi.INSTANCE.setRecText(RecordStatus.caption(sec, recHasAudio));
        } else {
            SessionUi.INSTANCE.setRecText("");
        }
        SessionUi.INSTANCE.setCanPlay(lastRecUri != null && !lastRecUri.isEmpty());
        // 连接进度：阶段、耗时、错误一起推给遮罩，只在值真的变化时重组成。
        SessionUi.INSTANCE.setStageCode(linkStage == null ? -1 : linkStage.code);
        SessionUi.INSTANCE.setStageDetail(linkStage == null ? "" : linkStage.detail);
        SessionUi.INSTANCE.setStageElapsedMs(linkStage == null ? 0L : linkStage.elapsedMs);
        SessionUi.INSTANCE.setConnState(stats.state);
        SessionUi.INSTANCE.setWorkerActive(handle != 0 && Native.sessionActive(handle) == 1);
        if (stats.state != 2) releaseRemoteKeys();
        syncAccessibilityKeys();
        SessionUi.INSTANCE.setSwitchingCodec(switchingCodec);
        SessionUi.INSTANCE.setMetricsText(showStatusMetrics ? metricsLine() : "");
        syncOverlayFlags();
    }

    /** 浮层按钮的唯一入口：一个 id 一个动作，便于对照、日志与冒烟断言。 */
    /** 把被控端的显示器列表打到日志（每行「序号<TAB>描述」）；空串表示列表还没到。 */
    private void logOutputs() {
        if (handle == 0) {
            return;
        }
        String list = Native.outputs(handle);
        if (list == null || list.isEmpty()) {
            Log.i(TAG, "显示器列表 还没到");
            return;
        }
        String[] lines = list.split("\n");
        int shown = 0;
        for (String line : lines) {
            if (!line.isEmpty()) {
                Log.i(TAG, "显示器 " + line.replace('\t', ' '));
                shown++;
            }
        }
        // 末尾补一行带 ASCII 计数，方便脚本断言（中文日志在不同终端编码下不好匹配）。
        Log.i(TAG, "outputs lines=" + shown);
    }

    /** 把模式表打到日志：每行「屏号 宽x高@刷新率」，当前模式标 *，供自动化断言。 */
    /** 轮询模式表直到拿到或放弃（最多 12 次 × 600 ms ≈ 7 秒）。 */
    private void pollModes() {
        if (handle == 0) {
            return;
        }
        String table = Native.displayModes(handle);
        if (table == null || table.isEmpty()) {
            if (++modesPolls < 12) {
                ui.postDelayed(this::pollModes, 600);
            } else {
                Log.w(TAG, "模式表 7 秒内没到");
            }
            return;
        }
        logModes();
    }

    private void logModes() {
        if (handle == 0) {
            return;
        }
        String table = Native.displayModes(handle);
        if (table == null || table.isEmpty()) {
            Log.i(TAG, "模式表 还没到");
            return;
        }
        int count = 0;
        for (String line : table.split("\n")) {
            if (line.isEmpty()) {
                continue;
            }
            String[] p = line.split("\t");
            if (p.length < 5) {
                continue;
            }
            count++;
            Log.i(TAG, "模式 " + p[0] + " " + p[1] + "x" + p[2] + "@" + p[3]
                    + ("1".equals(p[4]) ? " 当前" : ""));
        }
        Log.i(TAG, "modes lines=" + count);
    }


    /** 把显示器列表推给浮层（紧凑标签：屏号 + 主/副 + 分辨率），不把原生长设备名铺到界面。 */
    private void publishOutputs() {
        if (handle == 0) {
            return;
        }
        String list = Native.outputs(handle);
        java.util.ArrayList<String> outs = new java.util.ArrayList<>();
        boolean virtualDisplayActive = false;
        if (list != null) {
            for (String line : list.split("\n")) {
                if (line.isEmpty()) {
                    continue;
                }
                String[] p = line.split("\t");
                String index = p[0];
                String desc = p.length > 1 ? p[1] : line;
                virtualDisplayActive |= desc.contains("MTT VDD");
                String size = "";
                java.util.regex.Matcher m =
                        java.util.regex.Pattern.compile("(\\d{3,5})x(\\d{3,5})").matcher(desc);
                if (m.find()) {
                    size = " · " + m.group(1) + "x" + m.group(2);
                }
                String main = desc.contains("主屏") ? "主" : "副";
                outs.add(index + "\t屏" + index + " " + main + size);
            }
        }
        int selected = SessionUi.INSTANCE.getSelectedOutput();
        if (!outs.isEmpty() && outs.stream().noneMatch(line -> line.startsWith(selected + "\t"))) {
            SessionUi.INSTANCE.setSelectedOutput(Integer.parseInt(outs.get(0).split("\t", 2)[0]));
        }
        SessionUi.INSTANCE.setOutputs(outs);
        SessionUi.INSTANCE.setVirtualDisplayActive(virtualDisplayActive);
    }

    /** 把模式表原样推给浮层（屏号<TAB>宽<TAB>高<TAB>刷新率<TAB>是否当前）。 */
    private void publishModes() {
        if (handle == 0) {
            return;
        }
        String table = Native.displayModes(handle);
        java.util.ArrayList<String> modes = new java.util.ArrayList<>();
        if (table != null) {
            for (String line : table.split("\n")) {
                if (!line.isEmpty()) {
                    modes.add(line);
                }
            }
        }
        if (!modes.isEmpty() && SessionUi.INSTANCE.getOriginalModes().isEmpty()) {
            SessionUi.INSTANCE.setOriginalModes(modes);
        }
        SessionUi.INSTANCE.setModes(modes);
    }

    /** 取显示器列表 + 模式表给浮层：模式表异步枚举（4K 屏 2–3 秒），先发布已知的，再补两次后放弃。 */
    private void requestDisplays() {
        if (handle == 0) {
            return;
        }
        publishOutputs();
        Native.requestModes(handle);
        ui.postDelayed(() -> {
            publishModes();
            if (SessionUi.INSTANCE.getModes().isEmpty()) {
                ui.postDelayed(this::publishModes, 1500);
            }
        }, 1200);
    }
    private void handleOverlayAction(String id) {
        Log.i(TAG, "浮层动作 " + (id != null && id.startsWith("sendtext:") ? "sendtext" : id));
        if ("disconnect".equals(id)) {
            finish();
            return;
        }
        // 首连/指纹变化确认框的两个按钮（SessionOverlay 的 TrustDialog 发出）。
        if ("trustok".equals(id)) {
            confirmDeviceTrust();
            return;
        }
        if ("trustno".equals(id)) {
            cancelDeviceTrust();
            return;
        }
        if ("typing".equals(id)) {
            setTypingMode(!typingMode);
            return;
        }
        if ("metrics".equals(id)) {
            showStatusMetrics = !showStatusMetrics;
            prefs.edit().putBoolean(SettingsStore.KEY_STATUS_METRICS, showStatusMetrics).apply();
            return;
        }
        if (id != null && id.startsWith("scale:")) {
            String[] parts = id.split(":");
            if (parts.length == 3) {
                try { manageScale(Integer.parseInt(parts[1]), Integer.parseInt(parts[2])); }
                catch (NumberFormatException ignored) { }
            }
            return;
        }
        if ("revokepairing".equals(id)) {
            new android.app.AlertDialog.Builder(this).setTitle("撤销配对？")
                .setMessage("这台控制端将失去免码连接权限。重新连接需要再次配对。")
                .setNegativeButton("取消", null)
                .setPositiveButton("撤销并断开", (dialog, which) -> revokePairing()).show();
            return;
        }
        if (id != null && id.startsWith("shortcut:")) {
            sendKeyboardShortcut(id.substring(9));
            return;
        }
        if ("hide".equals(id)) {
            setUiHidden(true);
            return;
        }
        if ("touchpad".equals(id)) {
            touchpadMode = !touchpadMode;
            inputMapper.setMode(touchpadMode ? TouchMapper.Mode.TOUCHPAD : TouchMapper.Mode.DIRECT);
            prefs.edit().putBoolean("touchpad", touchpadMode).apply();
            // 立刻把新模式推给浮层，不等下一拍 statusTick（落后半秒会让人以为点了没反应）。
            SessionUi.INSTANCE.setTouchpad(touchpadMode);
            Log.i(TAG, "输入模式 -> " + (touchpadMode ? "触控板" : "触摸"));
        } else if ("kbd".equals(id)) {
            toggleKeyboardCapture();
        } else if ("mouse".equals(id)) {
            setMouseCapture(!mouseCapture);
        } else if ("remotecursor".equals(id)) {
            showRemoteCursor = !showRemoteCursor;
            prefs.edit().putBoolean("session.showRemoteCursor", showRemoteCursor).apply();
            SessionUi.INSTANCE.setShowRemoteCursor(showRemoteCursor);
            updateVideoPointerIcon();
            if (!showRemoteCursor && remoteCursorView != null) remoteCursorView.clear();
        } else if (id != null && id.startsWith("mod:")) {
            stickyMods ^= Integer.parseInt(id.substring(4));
        } else if ("file".equals(id)) {
            pickFilesForSend();
            // 打开系统选择器时把面板收起来：接下来是文件列表，不是会话菜单。
            SessionUi.INSTANCE.setPanel("");
        } else if ("transfercancel".equals(id)) {
            // 只取消还在排队的：正在传的那一份协议层没有中断入口，硬停会让对端留半截文件。
            if (sendQueueActive) {
                sendCancel = true;
                toast("已取消排队，正在传的这个会传完");
            } else {
                toast("现在没有排队的传输");
            }
        } else if ("dir".equals(id)) {
            pickTree();
            SessionUi.INSTANCE.setPanel("");
        } else if ("pull".equals(id)) {
            promptPull();
            SessionUi.INSTANCE.setPanel("");
        } else if ("shot".equals(id)) {
            saveScreenshot();
        } else if ("record".equals(id)) {
            toggleRecord();
        } else if ("playrec".equals(id)) {
            openLastRecording();
            SessionUi.INSTANCE.setPanel("");
        } else if ("mic".equals(id)) {
            if (!micOn) {
                if (!ensureRecordPermission()) {
                    return;
                }
                micOn = true;
            } else {
                micOn = false;
            }
            prefs.edit().putBoolean("mic.on", micOn).apply();
            if (micOn) startMic(); else stopMic();
        } else if ("sound".equals(id)) {
            soundOn = !soundOn;
            prefs.edit().putBoolean("sound.on", soundOn).apply();
            if (!soundOn && audioPlayer != null) {
                audioPlayer.stop();
                audioPlayer = null;
            }
        } else if ("clip".equals(id)) {
            clipboardSync = !clipboardSync;
            prefs.edit().putBoolean("clipboard.sync", clipboardSync).apply();
        } else if (id != null && id.startsWith("sendtext:")) {
            // 浮层里的「发送一段文本」：中文/emoji 走不了虚拟键码，只能整段输入。
            String text = id.substring("sendtext:".length());
            if (!text.isEmpty() && handle != 0) {
                Native.sendText(handle, text);
                Log.i(TAG, "浮层发送文本 len=" + text.length());
            }
        } else if (id != null && id.startsWith("fps:")) {
            setSessionFps(Integer.parseInt(id.substring(4)));
        } else if (id != null && id.startsWith("kbps:")) {
            setSessionBitrate(Integer.parseInt(id.substring(5)));
        } else if (id != null && id.startsWith("codec:")) {
            // 编码选择：写 prefs（重连沿用）+ 通知原生层；过渡由 Rust 侧负责，这里不重开 Activity。
            connCodec = SessionDefaults.Companion.normalizeCodec(id.substring(6));
            prefs.edit().putString(SettingsStore.KEY_CODEC, connCodec).apply();
            // 过渡期间遮罩只提示「正在切换编码」，不重播六步、不盖住最后一帧。
            switchingCodec = handle != 0;
            int rc = handle != 0 ? Native.setCodec(handle, SessionDefaults.Companion.codecId(connCodec)) : -1;
            Log.i(TAG, "切换编码 codec=" + connCodec + " rc=" + rc);
            SessionUi.INSTANCE.setCodec(connCodec);
            android.widget.Toast.makeText(this,
                    "已切换到 " + SessionDefaults.Companion.codecLabel(connCodec) + "（会重连一次）",
                    android.widget.Toast.LENGTH_SHORT).show();
        } else if (id != null && id.startsWith("output:")) {
            // 多屏机器上换一块屏采集：被控端重建采集器，画面会短暂黑一下。
            int index = Integer.parseInt(id.substring(7));
            if (handle != 0) {
                int rc = Native.setOutput(handle, index);
                Log.i(TAG, "切换显示器 index=" + index + " rc=" + rc);
                if (rc == 0) {
                    // 静默成功最坑人：副屏可能本来就没开，换过去就是一片黑，要明确说切到了哪块屏。
                    android.widget.Toast.makeText(this,
                            "已切换到显示器 " + index + "；若一直黑屏，请在菜单里切回主屏",
                            android.widget.Toast.LENGTH_LONG).show();
                }
            }
        } else if (id != null && id.startsWith("display:")) {
            // 浮层显示器面板里点了某块屏：换采集屏 + 重新要模式表，面板留着继续选分辨率。
            if (id != null && id.startsWith("display:")) {
                int index = Integer.parseInt(id.substring(8));
                if (handle != 0) {
                    int rc = Native.setOutput(handle, index);
                    Log.i(TAG, "切换显示器 index=" + index + " rc=" + rc);
                    SessionUi.INSTANCE.setSelectedOutput(index);
                    requestDisplays();
                }
            }
            updateToolLabels();
            return;
        } else if ("displays".equals(id)) {
            requestDisplays();
            updateToolLabels();
            return;
        } else if ("outputs".equals(id)) {
            logOutputs();
        } else if ("modes".equals(id)) {
            // 模式表是异步来的：先请求，稍后再读（界面会定时刷新）。
            if (handle != 0) {
                Native.requestModes(handle);
                Log.i(TAG, "已请求显示器模式表");
                // 表是异步回来的（被控端逐屏枚举，实测约 3 秒）；600 ms 读会稳定读到空表。
                modesPolls = 0;
                ui.postDelayed(this::pollModes, 600);
            }
        } else if ("applysaveddisplay".equals(id)) {
            applySavedDisplay();
        } else if (id != null && id.startsWith("mode:")) {
            // mode:屏号:宽:高:刷新率
            String[] p = id.substring(5).split(":");
            // 能力位缺失就别发：发出去被控端也不认，用户只会看到"点了没反应"。
            if (p.length == 4 && handle != 0 && pendingDisplayMode == null && !displayModeBlocked()) {
                int rc = Native.setDisplayMode(handle, Integer.parseInt(p[0]),
                        Integer.parseInt(p[1]), Integer.parseInt(p[2]), Integer.parseInt(p[3]));
                Log.i(TAG, "切换显示模式 " + id.substring(5) + " rc=" + rc);
                trackDisplayRequest(rc, id);
            }
        } else if (id != null && id.startsWith("displaymode:")) {
            // displaymode:宽:高:刷新率 —— 被控端枚举表里没有这一档时走虚拟屏（省带宽的常用手段）。
            String[] p = id.substring(12).split(":");
            // 同上：没有 CAP_DISPLAY_MODE 的连"建虚拟屏"都没谈成，直接拦在本地。
            if (p.length == 3 && handle != 0 && pendingDisplayMode == null && !displayModeBlocked()) {
                int w = Integer.parseInt(p[0]);
                int h = Integer.parseInt(p[1]);
                int hz = Integer.parseInt(p[2]);
                int output = SessionUi.INSTANCE.getSelectedOutput();
                int rc;
                try {
                    rc = Native.requestDisplayMode(handle, output, w, h, hz);
                } catch (UnsatisfiedLinkError e) {
                    // 被控端这一版还没有虚拟屏入口：退回到「在已有模式里切」，能切就切。
                    rc = Native.setDisplayMode(handle, output, w, h, hz);
                    Log.i(TAG, "requestDisplayMode 未注册，回落 setDisplayMode rc=" + rc);
                }
                Log.i(TAG, "请求分辨率 " + w + "x" + h + "@" + hz + " 屏" + output + " rc=" + rc);
                trackDisplayRequest(rc, "");
            }
        } else if ("followhost".equals(id)) {
            ResolutionChoice original = ResolutionChoice.Companion.originalMode(
                    SessionUi.INSTANCE.getOriginalModes(), SessionUi.INSTANCE.getSelectedOutput());
            if (original != null && pendingDisplayMode == null) {
                handleOverlayAction("mode:" + SessionUi.INSTANCE.getSelectedOutput() + ":" +
                        original.getWidth() + ":" + original.getHeight() + ":" + original.getRefresh());
                if (pendingDisplayMode != null) pendingDisplayMode = "";
            }
        }
        updateToolLabels();
        // 面板里的控件是连续调节，只在转场到系统界面的动作里收面板。
    }

    private long shortcutSequence;

    private void sendKeyboardShortcut(String action) {
        if (handle == 0 || !trustConfirmed || SessionUi.INSTANCE.getConnState() != 2) return;
        String spec;
        switch (action) {
            case "alttab": spec = "Alt+Tab"; break;
            case "desktop": spec = "Win+D"; break;
            case "copy": spec = "Ctrl+C"; break;
            case "paste": spec = "Ctrl+V"; break;
            case "undo": spec = "Ctrl+Z"; break;
            case "escape": spec = "Esc"; break;
            default:
                if (!action.startsWith("custom:")) return;
                spec = action.substring(7);
        }
        RemoteShortcut shortcut = RemoteShortcut.parse(spec);
        if (shortcut == null) return;
        int[] keys = shortcut.virtualKeys();
        // A synthetic source shares ownership with physical keyboards, so releasing
        // a quick action cannot release a modifier still held on another keyboard.
        long time = ++shortcutSequence;
        int sent = 0;
        for (int key : keys) {
            if (!remoteKeys.forward(-1000, key, 0, key, RemoteShortcut.isExtended(key), true, time, 0)) break;
            sent++;
        }
        for (int i = sent - 1; i >= 0; i--)
            remoteKeys.forward(-1000, keys[i], 0, keys[i], RemoteShortcut.isExtended(keys[i]), false, time, 0);
    }

    private static int clamp(int v, int lo, int hi) {
        return v < lo ? lo : (v > hi ? hi : v);
    }

    private static long parseLong(String s) {
        try {
            return Long.parseLong(s);
        } catch (RuntimeException e) {
            return 0;
        }
    }

    // ---- 麦克风上行 ----

    /** 确保有录音权限：没有就申请，返回 false（这一轮先别开麦）。 */
    private boolean ensureRecordPermission() {
        if (checkSelfPermission(android.Manifest.permission.RECORD_AUDIO)
                == android.content.pm.PackageManager.PERMISSION_GRANTED) {
            return true;
        }
        requestPermissions(new String[]{android.Manifest.permission.RECORD_AUDIO}, 0x0F13);
        return false;
    }

    /** 拉起录音。会话没连上时先记下意图，连上后 statusTick 会自动拉起。 */
    private void startMic() {
        if (handle == 0) {
            return;
        }
        if (micCapture != null) {
            return;
        }
        AudioCapture c = new AudioCapture(handle);
        if (c.start()) {
            micCapture = c;
        } else {
            micOn = false;
            prefs.edit().putBoolean("mic.on", false).apply();
            updateToolLabels();
            Log.w(TAG, "麦克风启动失败");
        }
    }

    private void stopMic() {
        AudioCapture c = micCapture;
        micCapture = null;
        if (c != null) {
            c.stop();
        }
    }


    // ---- 会话录制（控制端本机录下收到的画面，停止后导 MP4 并存相册） ----

    /** 点「录制」：没在录就开始，在录就停。真正的状态由会话线程通过 recordState 回传。 */
    private void toggleRecord() {
        if (handle == 0) {
            return;
        }
        if (recOn) {
            int rc = Native.stopRecord(handle);
            Log.i(TAG, "停止录制 rc=" + rc);
            return;
        }
        java.io.File dir = new java.io.File(getFilesDir(), "records");
        if (!dir.isDirectory() && !dir.mkdirs()) {
            Log.w(TAG, "创建录制目录失败 " + dir);
            android.widget.Toast.makeText(this, "创建录制目录失败", android.widget.Toast.LENGTH_SHORT).show();
            return;
        }
        String stamp = new java.text.SimpleDateFormat("yyyyMMdd-HHmmss", java.util.Locale.US)
                .format(new java.util.Date());
        java.io.File file = new java.io.File(dir, "rec-" + stamp + ".h264");
        recPath = file.getAbsolutePath();
        recHasAudio = false;
        recNote = "";
        int rc = Native.startRecord(handle, recPath);
        Log.i(TAG, "开始录制 path=" + recPath + " rc=" + rc);
        if (rc != 0) {
            recPath = null;
            android.widget.Toast.makeText(this, "录制启动失败（" + rc + "）", android.widget.Toast.LENGTH_SHORT).show();
        }
    }

    /** 每拍读一次录制状态：从「在录」变「不在录」且拿到 .mp4 时搬进相册（私有目录里用户翻不到）。 */
    private void refreshRecordState() {
        if (handle == 0) {
            return;
        }
        String state = Native.recordState(handle);
        if (state == null || state.isEmpty()) {
            return;
        }
        String[] p = state.split("\\|", -1);
        if (p.length < 4) {
            return;
        }
        boolean active = "1".equals(p[0]);
        String path = p[1];
        long bytes = parseLong(p[2]);
        String err = p[3];
        // 后四段是带声音后追加的；老版本只有四段时按「无声音」处理。
        boolean audioEnabled = p.length >= 5 && "1".equals(p[4]);
        long audioPackets = p.length >= 6 ? parseLong(p[5]) : 0;
        String note = p.length >= 8 ? p[7] : "";
        recHasAudio = audioEnabled && audioPackets > 0;
        recNote = note;
        if (active && !recOn) {
            recOn = true;
            recStartedMs = System.currentTimeMillis();
            Log.i(TAG, "录制已开始 " + path + " audio=" + recHasAudio + " packets=" + audioPackets);
        } else if (!active && recOn) {
            recOn = false;
            // 有 MP4 就先救视频：音频封装失败时 err 非空，但画面仍然可用。
            boolean hasMp4 = path.endsWith(".mp4");
            boolean saved = hasMp4 && saveRecordingToGallery(path, bytes);
            if (!err.isEmpty()) {
                Log.w(TAG, "录制收尾有错误：" + err + " saved=" + saved);
                String msg = saved ? "录像已保存，但" + err : "录制失败：" + err;
                android.widget.Toast.makeText(this, msg, android.widget.Toast.LENGTH_LONG).show();
            } else if (!hasMp4) {
                Log.w(TAG, "录制结束但没有可保存的 MP4：" + path);
                android.widget.Toast.makeText(this, "录制失败：没有生成 MP4",
                        android.widget.Toast.LENGTH_LONG).show();
            }
            if (!recNote.isEmpty()) {
                Log.i(TAG, "音频提示：" + recNote);
                android.widget.Toast.makeText(this, recNote, android.widget.Toast.LENGTH_LONG).show();
            }
        }
    }

    /** 把导出好的 MP4 拷进相册（Movies/Hrafnspan），成功后就删私有目录里的裸流与索引。 */
    private boolean saveRecordingToGallery(String path, long bytes) {
        java.io.File src = new java.io.File(path);
        if (!src.isFile()) {
            Log.w(TAG, "录像文件不见了 " + path);
            return false;
        }
        String name = "hrafnspan-" + src.getName().replace("rec-", "");
        try {
            ContentValues values = new ContentValues();
            values.put(MediaStore.Video.Media.DISPLAY_NAME, name);
            values.put(MediaStore.Video.Media.MIME_TYPE, "video/mp4");
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                values.put(MediaStore.Video.Media.RELATIVE_PATH, "Movies/Hrafnspan");
                values.put(MediaStore.Video.Media.IS_PENDING, 1);
            }
            Uri target = getContentResolver().insert(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, values);
            if (target == null) {
                Log.w(TAG, "相册插入失败，录像留在 " + path);
                return false;
            }
            try (java.io.InputStream in = new java.io.FileInputStream(src);
                 java.io.OutputStream out = getContentResolver().openOutputStream(target)) {
                if (out == null) {
                    throw new java.io.IOException("相册输出流为空");
                }
                byte[] buf = new byte[64 * 1024];
                int n;
                while ((n = in.read(buf)) > 0) {
                    out.write(buf, 0, n);
                }
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                ContentValues done = new ContentValues();
                done.put(MediaStore.Video.Media.IS_PENDING, 0);
                getContentResolver().update(target, done, null, null);
            }
            lastRecUri = target.toString();
            lastRecPath = path;
            prefs.edit().putString("rec.uri", lastRecUri).putString("rec.path", lastRecPath).apply();
            // 私有目录里的拷贝全部清掉：MP4 已在相册，裸流/索引/光标轨迹留着只白占空间。
            String stem = path.substring(0, path.length() - ".mp4".length());
            for (String leftover : new String[]{stem + ".h264", stem + ".json",
                    stem + ".cursor.jsonl", path}) {
                java.io.File f = new java.io.File(leftover);
                if (f.isFile() && !f.delete()) {
                    Log.w(TAG, "删除临时录制文件失败 " + leftover);
                }
            }
            Log.i(TAG, "录像 -> 相册 " + name + " (" + bytes + " 字节)");
            String sizeText = bytes > 0
                    ? String.format(java.util.Locale.US, "%.1f MB", bytes / 1048576.0)
                    : "大小未知";
            android.widget.Toast.makeText(this, "录像已存入相册（" + sizeText + "）",
                    android.widget.Toast.LENGTH_LONG).show();
            SessionUi.INSTANCE.setCanPlay(true);
            return true;
        } catch (Exception e) {
            Log.w(TAG, "录像落相册失败：" + e);
            android.widget.Toast.makeText(this, "录像留在应用私有目录：" + name,
                    android.widget.Toast.LENGTH_LONG).show();
            return false;
        }
    }

    /** 「回放录像」：用系统播放器打开上一次保存的相册 Uri。 */
    private void openLastRecording() {
        if (lastRecUri == null || lastRecUri.isEmpty()) {
            android.widget.Toast.makeText(this, "还没有录像", android.widget.Toast.LENGTH_SHORT).show();
            return;
        }
        try {
            android.content.Intent it = new android.content.Intent(android.content.Intent.ACTION_VIEW);
            it.setDataAndType(Uri.parse(lastRecUri), "video/mp4");
            it.addFlags(android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION);
            startActivity(it);
        } catch (RuntimeException e) {
            Log.w(TAG, "没有能播 MP4 的应用：" + e);
            android.widget.Toast.makeText(this, "没有找到能播放录像的应用（文件在 " + lastRecPath + "）",
                    android.widget.Toast.LENGTH_LONG).show();
        }
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(requestCode, permissions, results);
        if (requestCode == REQ_WRITE_DOWNLOADS) {
            boolean granted = results.length > 0
                    && results[0] == android.content.pm.PackageManager.PERMISSION_GRANTED;
            Log.i(TAG, "写入「下载」权限 -> " + granted);
            final File retry = pendingLegacyPublish;
            final String retryName = pendingLegacyPublishName;
            pendingLegacyPublish = null;
            pendingLegacyPublishName = null;
            if (granted && retry != null) {
                // 权限给了：同一份文件再落一次，用户不用重新下载。
                publishReceivedFile(retry, retryName);
            } else if (!granted) {
                noticeStatus("没有存储权限，文件留在应用私有目录", 8000L);
            }
            return;
        }
        if (requestCode != 0x0F13) {
            return;
        }
        boolean granted = results.length > 0
                && results[0] == android.content.pm.PackageManager.PERMISSION_GRANTED;
        Log.i(TAG, "录音权限 -> " + granted);
        if (granted) {
            micOn = true;
            prefs.edit().putBoolean("mic.on", true).apply();
            updateToolLabels();
            startMic();
        }
    }

    // ---- 文件传输 ----

    private void pickFile() {
        if (handle == 0) return;
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        intent.setType("*/*");
        try {
            startActivityForResult(intent, REQ_PICK_FILE);
        } catch (RuntimeException e) {
            Log.w(TAG, "打开文件选择器失败：" + e);
        }
    }

    /** 「发送文件」：系统文件选择器可多选；用 ACTION_OPEN_DOCUMENT，授权能活到本次进程结束。 */
    private void pickFilesForSend() {
        if (handle == 0) {
            toast("还没连上被控端，连上再发文件");
            return;
        }
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        intent.setType("*/*");
        intent.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        try {
            startActivityForResult(intent, REQ_PICK_FILES);
        } catch (RuntimeException e) {
            Log.w(TAG, "打开文件选择器失败：" + e);
            toast("这台机器上没有可用的文件选择器");
        }
    }

    /** 从真实路径发起目录上传（自动化入口 --es sendTree）：java.io.File 递归拷进 cache 后走同一队列。 */
    private void startTreeUploadFromFile(File root) {
        if (!root.isDirectory()) {
            Log.w(TAG, "sendTree 不是目录：" + root);
            return;
        }
        String base = root.getName().isEmpty() ? "tree" : root.getName();
        base = base.replace('/', '_');
        uploadQueue.clear();
        dirTotal = 0;
        dirDone = 0;
        long bytes = collectTreeFromFile(root, "", base);
        if (uploadQueue.isEmpty()) {
            Log.w(TAG, "目录里没有文件：" + root);
            return;
        }
        final int count = uploadQueue.size();
        dirTotal = count;
        dirBytesTotal = bytes;
        dirBytesDone = 0;
        // 整棵树记一条：续传时重新枚举 cache 里的树根，已收的文件由对端按摘要跳过。
        noteTransferPending(PendingTransfer.KIND_DIR,
                new File(getCacheDir(), "tree/" + base).getAbsolutePath(), "", base, bytes);
        Log.i(TAG, "目录上传（路径）：待发 " + count + " 个文件，共 " + bytes + " 字节");
        Thread t = new Thread(new Runnable() {
            @Override
            public void run() {
                runUploadQueue(count);
            }
        }, "hrafnspan-tree-upload");
        t.setDaemon(true);
        uploadThread = t;
        t.start();
    }

    /** java.io.File 版的递归枚举：拷进 cache/tree/<base>/<rel>/，返回总字节数。 */
    private long collectTreeFromFile(File dir, String rel, String base) {
        long bytes = 0;
        File[] children = dir.listFiles();
        if (children == null) return 0;
        for (File child : children) {
            if (child.isDirectory()) {
                String sub = rel.isEmpty() ? child.getName() : rel + "/" + child.getName();
                bytes += collectTreeFromFile(child, sub, base);
                continue;
            }
            String relDir = rel.isEmpty() ? base : base + "/" + rel;
            try {
                File local = copyFileToCache(child, base, rel);
                uploadQueue.add(new String[]{local.getAbsolutePath(), relDir});
                bytes += local.length();
            } catch (Exception e) {
                Log.w(TAG, "跳过 " + child.getName() + "：" + e);
            }
        }
        return bytes;
    }

    /** 把本地文件拷进 cache/tree/<base>/<rel>/，保持相对层级。 */
    private File copyFileToCache(File src, String base, String rel) throws Exception {
        File dir = new File(getCacheDir(), "tree/" + base + (rel.isEmpty() ? "" : "/" + rel));
        if (!dir.isDirectory() && !dir.mkdirs()) {
            throw new java.io.IOException("建不了 cache 目录：" + dir);
        }
        File dst = new File(dir, src.getName());
        InputStream in = new java.io.FileInputStream(src);
        try (FileOutputStream out = new FileOutputStream(dst)) {
            byte[] buf = new byte[64 * 1024];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
            }
        } finally {
            in.close();
        }
        return dst;
    }

    /** 选一个目录：整棵树按相对路径上传到被控端的接收目录下。 */
    private void pickTree() {
        if (handle == 0) return;
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION
                | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
        try {
            startActivityForResult(intent, REQ_PICK_TREE);
        } catch (RuntimeException e) {
            Log.w(TAG, "打开目录选择器失败：" + e);
        }
    }

    /** 把选中目录整棵树拷进 cache 并排队上传：Rust 只认真实路径，且 URI 授权可能在传输中被回收。 */
    private void startTreeUpload(Uri treeUri) {
        androidx.documentfile.provider.DocumentFile root =
                androidx.documentfile.provider.DocumentFile.fromTreeUri(this, treeUri);
        if (root == null || !root.isDirectory()) {
            toast("这个位置不是一个目录");
            return;
        }
        String base = root.getName() == null ? "tree" : root.getName();
        base = base.replace('/', '_');
        uploadQueue.clear();
        dirTotal = 0;
        dirDone = 0;
        long bytes = collectTree(root, "", base);
        if (uploadQueue.isEmpty()) {
            toast("目录里没有文件");
            return;
        }
        final int count = uploadQueue.size();
        dirTotal = count;
        dirBytesTotal = bytes;
        dirBytesDone = 0;
        noteTransferPending(PendingTransfer.KIND_DIR,
                new File(getCacheDir(), "tree/" + base).getAbsolutePath(), "", base, bytes);
        Log.i(TAG, "目录上传：待发 " + count + " 个文件，共 " + bytes + " 字节");
        toast("开始上传 " + count + " 个文件");
        Thread t = new Thread(new Runnable() {
            @Override
            public void run() {
                runUploadQueue(count);
            }
        }, "hrafnspan-tree-upload");
        t.setDaemon(true);
        uploadThread = t;
        t.start();
    }

    /** 递归枚举目录，逐个拷进 cache 并记下相对目录（正斜杠，空串表示树根）；返回总字节数。 */
    private long collectTree(androidx.documentfile.provider.DocumentFile dir,
                             String rel, String base) {
        long bytes = 0;
        androidx.documentfile.provider.DocumentFile[] children = dir.listFiles();
        if (children == null) return 0;
        for (androidx.documentfile.provider.DocumentFile child : children) {
            String name = child.getName();
            if (name == null || name.isEmpty()) continue;
            if (child.isDirectory()) {
                String sub = rel.isEmpty() ? name : rel + "/" + name;
                bytes += collectTree(child, sub, base);
                continue;
            }
            String relDir = rel.isEmpty() ? base : base + "/" + rel;
            try {
                File local = copyDocToCache(child, base, rel);
                uploadQueue.add(new String[]{local.getAbsolutePath(), relDir});
                bytes += local.length();
            } catch (Exception e) {
                Log.w(TAG, "跳过 " + name + "：" + e);
            }
        }
        return bytes;
    }

    /** 把 SAF 里的一个文件拷到 cache/tree/<base>/<rel>/，目录层级与源一致。 */
    private File copyDocToCache(androidx.documentfile.provider.DocumentFile doc,
                                String base, String rel) throws Exception {
        File dir = new File(getCacheDir(), "tree/" + base + (rel.isEmpty() ? "" : "/" + rel));
        if (!dir.isDirectory() && !dir.mkdirs()) {
            throw new java.io.IOException("建不了 cache 目录：" + dir);
        }
        String name = doc.getName();
        if (name == null || name.isEmpty()) name = "file.bin";
        File dst = new File(dir, name);
        InputStream in = getContentResolver().openInputStream(doc.getUri());
        if (in == null) throw new java.io.IOException("打不开输入流");
        try (FileOutputStream out = new FileOutputStream(dst)) {
            byte[] buf = new byte[64 * 1024];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
            }
        } finally {
            in.close();
        }
        return dst;
    }

    /** 串行发队列：发一个、等它真结束（active 由 1 变 0）再发下一个；只看 active=0 会把上一份的陈旧结果当成本次结论。 */
    private void runUploadQueue(int count) {
        int okCount = 0;
        dirBytesDone = 0;
        for (int i = 0; i < uploadQueue.size(); i++) {
            long h = handle;
            if (h == 0) {
                Log.i(TAG, "会话已关闭，目录上传中止于 " + i + "/" + count);
                break;
            }
            if (sendCancel) {
                Log.i(TAG, "用户取消排队，停在 " + i + "/" + count);
                break;
            }
            // 队列位置推给浮层；这段跑在队列线程上，Compose 状态统一 post 回主线程写。
            final String queueLabel = "第 " + (i + 1) + "/" + count + " 个";
            ui.post(new Runnable() {
                @Override
                public void run() {
                    SessionUi.INSTANCE.setTransferQueue(queueLabel);
                }
            });
            String[] item = uploadQueue.get(i);
            String name = new File(item[0]).getName();
            long fileLen = new File(item[0]).length();
            boolean ok = uploadOne(item[0], item[1], name);
            if (ok) {
                okCount++;
                dirBytesDone += fileLen;
            }
            dirDone = i + 1;
            Log.i(TAG, "目录上传 " + dirDone + "/" + count + (ok ? " 完成 " : " 失败 ")
                    + item[1] + "/" + name);
        }
        dirTotal = 0;
        dirDone = 0;
        uploadQueue.clear();
        ui.post(new Runnable() {
            @Override
            public void run() {
                SessionUi.INSTANCE.setTransferQueue("");
            }
        });
        boolean cancelled = sendCancel;
        sendCancel = false;
        sendQueueActive = false;
        Log.i(TAG, "目录上传结束：成功 " + okCount + "/" + count + (cancelled ? "（用户取消剩余）" : ""));
        if (cancelled) {
            // 这里在队列线程上：Toast 必须在有 Looper 的线程弹，统一 post 回主线程。
            final String doneMsg = "已取消排队，发了 " + okCount + " 个，剩下的没有发";
            ui.post(new Runnable() {
                @Override
                public void run() {
                    toast(doneMsg);
                }
            });
        }
        // 只有整棵树都发完才清记录：中途断掉/有文件失败时，那条记录还得留着问用户。
        if (okCount == count) clearTransferPending();
    }

    /** 发一个文件，遇到「上一份还没发完 / 会话刚连上」时重试，最多约 10 秒（这类可等的情况不算失败）。 */
    private boolean uploadOne(String local, String dir, String name) {
        for (int attempt = 0; attempt < 40; attempt++) {
            long h = handle;
            if (h == 0) return false;
            // dir 为空 = 散文件：别走 FileStartTree，否则对端会多还原一层以文件名为名的目录。
            int rc = dir.isEmpty() ? Native.sendFile(h, local, "") : Native.sendFileTree(h, local, dir);
            if (rc != 0) {
                Log.w(TAG, "排队失败 rc=" + rc + " " + dir + "/" + name + "（第 " + (attempt + 1) + " 次）");
                if (!sleepQuiet(250)) return false;
                continue;
            }
            // 入队成功才记：rc != 0 说明这份根本没开始，不该留下「未完成」。
            if (dirTotal == 0) {
                noteTransferPending(PendingTransfer.KIND_FILE, local, dir, name, new File(local).length());
            }
            int r = awaitTransfer(name);
            if (r > 0) {
                if (dirTotal == 0) clearTransferPending();
                return true;
            }
            if (r < 0) return false;
            // r == 0：还没真正开始（上一份在发或会话未就绪），歇一下重发。
            if (!sleepQuiet(250)) return false;
        }
        Log.w(TAG, "放弃：" + dir + "/" + name);
        return false;
    }

    /** 等这一份传完：1=成功、-1=确定失败、0=还没开始（可重试）。 */
    private int awaitTransfer(String name) {
        boolean started = false;
        long deadline = System.currentTimeMillis() + 10 * 60 * 1000L;
        while (System.currentTimeMillis() < deadline) {
            long h = handle;
            if (h == 0) return -1;
            String s = Native.transferState(h);
            if (s != null) {
                String[] p = s.split("\\|", -1);
                if (p.length >= 6 && p[2].equals(name)) {
                    if ("1".equals(p[0])) {
                        started = true;
                    } else if (started) {
                        if ("1".equals(p[1])) return 1;
                        Log.w(TAG, "传输失败：" + p[5]);
                        return -1;
                    } else if (!p[5].isEmpty()) {
                        // 还没开始就报错，多半是通道没就绪或上一份未收尾：交给上层重试。
                        Log.i(TAG, "传输未开始：" + p[5]);
                        return 0;
                    }
                }
            }
            if (!sleepQuiet(60)) return -1;
        }
        Log.w(TAG, "等待传输结束超时：" + name);
        return -1;
    }

    /** 睡一小会儿；线程被打断时返回 false，让调用方体面退出。 */
    private boolean sleepQuiet(long ms) {
        try {
            Thread.sleep(ms);
            return true;
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            return false;
        }
    }

    /** 轻提示：这个 Activity 是沉浸式全屏，Toast 是唯一不打断画面的反馈。 */
    private void toast(String msg) {
        android.widget.Toast.makeText(this, msg, android.widget.Toast.LENGTH_SHORT).show();
    }

    // ---- 传输断点恢复 ----

    /** 进度写盘的节流间隔：500 ms 一拍，但没必要每拍都写一次 SharedPreferences。 */
    private static final long PENDING_SYNC_MS = 1000L;

    /** 记一条「这份还在传」：只在单文件时用，目录队列由整棵树的记录统一记账。 */
    private void noteTransferPending(String kind, String localPath, String remoteDir, String name, long total) {
        if (pendingStore == null) return;
        activePending = pendingStore.begin(kind, localPath, remoteDir, name, total);
        Log.i(TAG, "记录未完成传输 " + kind + " " + name + " 总 " + total + " 字节");
    }

    /** 这次传输成功了：删掉记录。 */
    private void clearTransferPending() {
        if (activePending != null && pendingStore != null) {
            Log.i(TAG, "传输完成，清掉记录 " + activePending.getName());
            pendingStore.remove(activePending);
        }
        activePending = null;
    }

    /** 盯住一次单文件直传的结局，成功了就清记录：这类传输不进 uploadQueue，没有线程等结果。 */
    private void watchSingleUpload(final String name) {
        Thread th = new Thread(new Runnable() {
            @Override
            public void run() {
                // 最多等 2 分钟：大文件在慢网下也不至于超时，超时就留着记录问用户。
                for (int i = 0; i < 600; i++) {
                    if (!sleepQuiet(200)) return;
                    long h = handle;
                    if (h == 0) return;
                    TransferStatus st = TransferStatus.parse(Native.transferState(h));
                    if (st == null || !st.getName().equals(name)) continue;
                    if (st.getActive()) continue;
                    if (st.getOk()) {
                        if (activePending != null && activePending.getName().equals(name)) {
                            clearTransferPending();
                        }
                    }
                    // 失败也收工：记录要留着，让用户自己决定继续还是放弃。
                    return;
                }
            }
        }, "hrafnspan-pending-watch");
        th.setDaemon(true);
        th.start();
    }

    /** 把当前这次传输的进度写回记录（每秒最多一次），只更新 activePending 指向的那一条。 */
    private void syncPendingProgress() {
        long h = handle;
        if (h == 0 || pendingStore == null) return;
        long now = System.currentTimeMillis();
        boolean write = now - lastPendingSyncMs >= PENDING_SYNC_MS;

        if (activePending != null && !activePending.isPull()) {
            TransferStatus st = TransferStatus.parse(Native.transferState(h));
            boolean dir = PendingTransfer.KIND_DIR.equals(activePending.getKind());
            if (st != null && st.getActive()) {
                long sent = st.getSent();
                long total = st.getTotal();
                if (dir) {
                    // 目录上传：已完成文件的字节 + 当前这一份已发；总大小用整棵树。
                    sent += dirBytesDone;
                    if (dirBytesTotal > 0) total = dirBytesTotal;
                }
                if (write) {
                    activePending = pendingStore.update(activePending, sent, total);
                    lastPendingSyncMs = now;
                }
            } else if (!dir && st != null && st.getOk() && st.getName().equals(activePending.getName())) {
                // 单文件直传不进 uploadQueue，靠 Rust 的 ok 位收尾：对端回了 FileResult(ok) 才算送达。
                Log.i(TAG, "单文件已送达，清掉记录 " + activePending.getName());
                clearTransferPending();
            } else if (dir && write && dirBytesDone > 0) {
                // 两份文件之间的间隙：进度停在这一刻的已完成字节上，别退回 0。
                activePending = pendingStore.update(activePending, dirBytesDone, dirBytesTotal);
                lastPendingSyncMs = now;
            }
        }

        // 拉取方向：文件多大、叫什么、收到多少只有 Rust 侧的接收器知道。
        String rs = Native.recvState(h);
        if (rs == null || rs.isEmpty()) return;
        String[] p = rs.split("\\|", -1);
        if (p.length < 6) return;
        boolean active = "1".equals(p[0]);
        String name = p[1];
        long written = parseLong(p[2]);
        long total = parseLong(p[3]);
        boolean lastOk = "1".equals(p[4]);
        String lastPath = p[5];
        if (active && activePull != null && write) {
            activePull = pendingStore.updatePull(activePull, name, recvLocalPath(name), written, total);
            lastPendingSyncMs = now;
        }
        if (!active && lastOk && !lastPath.isEmpty()) {
            // 收完一份：删掉对应的「上次没下完」，按落盘文件名后缀对回；只有用户点过「下载」才落盘。
            final boolean fromPull = activePull != null;
            // 用用户请求的文件名：接收端为不覆盖会改成「g6-test (1).bin」，但「下载」里该出现原名。
            final String pullName = activePull != null ? activePull.getName() : null;
            if (activePull != null) {
                Log.i(TAG, "下载完成，清掉记录 " + activePull.getName());
                pendingStore.remove(activePull);
                activePull = null;
            }
            String doneName = new File(lastPath).getName();
            for (PendingTransfer t : pendingStore.list()) {
                if (t.isPull() && (t.getName().equals(doneName) || doneName.endsWith(t.getName()))) {
                    Log.i(TAG, "下载完成，清掉记录 " + t.getName());
                    pendingStore.remove(t);
                }
            }
            // 接收端写在私有目录 recv/，用户看不到：拷进系统「下载」集合并给一次明确反馈。
            if (fromPull) {
                publishReceivedFile(new File(lastPath), pullName);
            }
        }
    }

    /** 拉取落地目录里某个文件的名字（dataDir/recv，和 Rust 侧 orm_connect 用的是同一个）。 */
    private String recvLocalPath(String name) {
        if (name == null || name.isEmpty()) return new File(getFilesDir(), "recv").getAbsolutePath();
        return new File(new File(getFilesDir(), "recv"), name).getAbsolutePath();
    }

    /** 把刚收到的文件落进系统「下载」并反馈：接收端写在私有目录用户看不到；MediaStore 拷贝是顺序 IO，起一次性线程做。 */
    private void publishReceivedFile(final File src, final String displayName) {
        if (src == null || !src.isFile()) {
            Log.w(TAG, "收到的文件不见了，跳过落「下载」：" + (src == null ? "null" : src.getAbsolutePath()));
            return;
        }
        Log.i(TAG, "收到文件 " + src.getAbsolutePath() + "（" + src.length() + " 字节），开始落「下载」");
        new Thread(new Runnable() {
            @Override
            public void run() {
                final ReceivedFileResult r =
                        ReceivedFileSink.INSTANCE.publish(MainActivity.this, src, displayName);
                ui.post(new Runnable() {
                    @Override
                    public void run() {
                        if (r.getNeedsPermission()) {
                            // API 28 及以下：先要「存储」权限，拿到后 onRequestPermissionsResult 再落一次。
                            pendingLegacyPublish = src;
                            pendingLegacyPublishName = displayName;
                            noticeStatus(r.getMessage(), 8000L);
                            requestPermissions(
                                    new String[]{android.Manifest.permission.WRITE_EXTERNAL_STORAGE},
                                    REQ_WRITE_DOWNLOADS);
                            return;
                        }
                        if (r.getOk()) {
                            Log.i(TAG, "已落「下载」 " + r.getFileName() + " " + r.getBytes() + " 字节");
                        } else {
                            Log.w(TAG, "落「下载」失败：" + r.getMessage());
                        }
                        // 成功失败都给一次反馈：成功后用户才知道去哪儿找，失败后才知道文件还在私有目录。
                        toast(r.getMessage());
                        noticeStatus(r.getMessage(), 8000L);
                    }
                });
            }
        }, "hrafnspan-recv-publish").start();
    }

    /** 状态行挂一条一次性提示：[keepMs] 毫秒后自己消失（不新造控件，也不打断画面）。 */
    private void noticeStatus(String msg, long keepMs) {
        noticeLine = msg == null ? "" : msg;
        noticeUntilMs = System.currentTimeMillis() + keepMs;
    }

    /** 连上之后问一次「上次没传完的要不要继续」：每轮串流只问一次，正在传时不问。 */
    private void maybePromptPendingResume() {
        if (pendingStore == null || resumePrompted || resumeDialogOpen) return;
        if (stats.state != 2 || handle == 0) return;
        if (pendingStore.count() == 0) return;
        TransferStatus st = TransferStatus.parse(Native.transferState(handle));
        if (st != null && st.getActive()) return;
        resumePrompted = true;
        showPendingResumePrompt();
    }

    /** 自绘的「继续上次传输」卡片：沉浸式全屏下系统 AlertDialog 会白底白字，标题/正文/按钮全自己画。 */
    private void showPendingResumePrompt() {
        if (pendingStore == null) return;
        final java.util.List<PendingTransfer> all = pendingStore.list();
        if (all.isEmpty()) return;
        final PendingTransfer t = all.get(0);
        final boolean usable = t.localStillValid();

        final Dialog dialog = new Dialog(this);
        resumeDialogOpen = true;
        dialog.setOnDismissListener(new Dialog.OnDismissListener() {
            @Override
            public void onDismiss(android.content.DialogInterface d) {
                resumeDialogOpen = false;
            }
        });

        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        GradientDrawable bg = new GradientDrawable();
        bg.setColor(0xFF1C1C20);
        bg.setCornerRadius(dp(14));
        box.setBackground(bg);
        box.setPadding(dp(20), dp(18), dp(20), dp(10));

        TextView title = new TextView(this);
        title.setText("上次传输未完成：" + t.getName());
        title.setTextColor(0xFFF3F3F6);
        title.setTextSize(18);
        box.addView(title);

        TextView body = new TextView(this);
        body.setText(t.kindLabel() + "  " + t.progressText());
        body.setTextColor(0xFFB0B0B8);
        body.setTextSize(14);
        LinearLayout.LayoutParams bodyLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        bodyLp.topMargin = dp(8);
        box.addView(body, bodyLp);

        TextView hint = new TextView(this);
        hint.setText(pendingHint(t, usable));
        hint.setTextColor(usable ? 0xFF8B8B94 : 0xFFFF8A80);
        hint.setTextSize(12);
        LinearLayout.LayoutParams hintLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        hintLp.topMargin = dp(6);
        box.addView(hint, hintLp);

        LinearLayout row = new LinearLayout(this);
        row.setGravity(Gravity.END);
        row.setPadding(0, dp(10), 0, 0);
        TextView abandon = dialogButton("放弃", 0xFFB0B0B8);
        abandon.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                dialog.dismiss();
                abandonPending(t);
            }
        });
        row.addView(abandon);
        TextView go = dialogButton(usable ? "继续" : "不可继续", usable ? 0xFF6EA8FF : 0xFF6A6A72);
        go.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                if (!usable) {
                    toast("本地文件已不在了，只能放弃这条记录");
                    return;
                }
                dialog.dismiss();
                continuePending(t);
            }
        });
        row.addView(go);
        box.addView(row);

        dialog.setContentView(box);
        Window w = dialog.getWindow();
        if (w != null) {
            w.setBackgroundDrawable(new ColorDrawable(Color.TRANSPARENT));
            w.setLayout((int) (getResources().getDisplayMetrics().widthPixels * 0.72),
                    ViewGroup.LayoutParams.WRAP_CONTENT);
        }
        dialog.show();
        Log.i(TAG, "弹出未完成传输提示 " + t.getKind() + " " + t.getName()
                + " 已发 " + t.getSent() + "/" + t.getTotal() + " 共 " + all.size() + " 条");

        // 自动化入口：真机上串流中没法可靠点坐标，走和按钮完全相同的那条路。
        if (autoResume && usable) {
            ui.postDelayed(new Runnable() {
                @Override
                public void run() {
                    Log.i(TAG, "autoResume：自动继续 " + t.getName());
                    dialog.dismiss();
                    continuePending(t);
                }
            }, 1500);
        }
    }

    /** 卡片第三行：说清「继续」到底会发生什么，别让人以为是魔法。 */
    private String pendingHint(PendingTransfer t, boolean usable) {
        if (!usable) {
            return "本地的这份文件已删除或大小变了，续传会写坏对端，只能放弃。";
        }
        if (t.isPull()) {
            // 接收端在会话结束时会把半成品删掉（FileReceiver 的 Drop），所以拉取只能是重来一遍。
            return "继续：重新发起下载；本端不保留半成品，会从文件开头重来。";
        }
        if (t.getSent() <= 0) {
            return "继续：从头开始传。";
        }
        return "继续：从对端已有的位置接着传；对端没有半成品时会从头开始。";
    }

    /** 点「放弃」：清掉这一条，不再打扰。 */
    private void abandonPending(PendingTransfer t) {
        if (pendingStore != null) {
            Log.i(TAG, "放弃未完成传输 " + t.getKind() + " " + t.getName());
            pendingStore.remove(t);
        }
        if (t.equals(activePending)) activePending = null;
        if (t.equals(activePull)) activePull = null;
    }

    /** 点「继续」：按记录里的类型重发同一次传输；FileStart 带的摘要让接收端报出已有字节，发送端据此 seek。 */
    private void continuePending(final PendingTransfer t) {
        final long h = handle;
        if (h == 0) {
            toast("还没连上，先连上再继续");
            return;
        }
        Log.i(TAG, "继续未完成传输 " + t.getKind() + " " + t.getName()
                + " 已发 " + t.getSent() + "/" + t.getTotal() + " 远端 " + t.getRemoteDir());
        if (t.isPull()) {
            activePull = t;
            int rc = Native.requestPull(h, t.getRemoteDir());
            Log.i(TAG, "继续下载 " + t.getRemoteDir() + " rc=" + rc);
            if (rc != 0) toast("继续失败 rc=" + rc);
            return;
        }
        File local = new File(t.getLocalPath());
        if (!local.exists()) {
            toast("本地文件已不在了，只能放弃这条记录");
            return;
        }
        if (PendingTransfer.KIND_DIR.equals(t.getKind())) {
            startTreeUploadFromCache(local, t.getName());
            return;
        }
        // 单文件：和手动选文件走同一条串行队列，进度/收尾行为完全一致。
        activePending = t;
        uploadQueue.clear();
        uploadQueue.add(new String[]{t.getLocalPath(), t.getRemoteDir()});
        Thread th = new Thread(new Runnable() {
            @Override
            public void run() {
                runUploadQueue(1);
            }
        }, "hrafnspan-resume-upload");
        th.setDaemon(true);
        uploadThread = th;
        th.start();
    }

    /** 从 cache 里已有的树根重新入队（不再拷一次：源头就是 cache，同路径读写会截断未发出的文件）。 */
    private void startTreeUploadFromCache(File root, String base) {
        if (!root.isDirectory()) {
            toast("本地的目录副本已不在了，只能放弃这条记录");
            return;
        }
        String name = (base == null || base.isEmpty()) ? root.getName() : base;
        uploadQueue.clear();
        dirTotal = 0;
        dirDone = 0;
        long bytes = collectTreeFromCache(root, name, "");
        if (uploadQueue.isEmpty()) {
            toast("目录里没有文件");
            return;
        }
        final int count = uploadQueue.size();
        dirTotal = count;
        dirBytesTotal = bytes;
        dirBytesDone = 0;
        noteTransferPending(PendingTransfer.KIND_DIR, root.getAbsolutePath(), "", name, bytes);
        Log.i(TAG, "继续目录上传：待发 " + count + " 个文件，共 " + bytes + " 字节（已收的由对端跳过）");
        Thread th = new Thread(new Runnable() {
            @Override
            public void run() {
                runUploadQueue(count);
            }
        }, "hrafnspan-resume-tree");
        th.setDaemon(true);
        uploadThread = th;
        th.start();
    }

    /** 递归枚举 cache 里已有的树，直接入队（相对目录的算法与 [collectTreeFromFile] 一致）。 */
    private long collectTreeFromCache(File dir, String base, String rel) {
        long bytes = 0;
        File[] children = dir.listFiles();
        if (children == null) return 0;
        for (File child : children) {
            if (child.isDirectory()) {
                String sub = rel.isEmpty() ? child.getName() : rel + "/" + child.getName();
                bytes += collectTreeFromCache(child, base, sub);
                continue;
            }
            String relDir = rel.isEmpty() ? base : base + "/" + rel;
            uploadQueue.add(new String[]{child.getAbsolutePath(), relDir});
            bytes += child.length();
        }
        return bytes;
    }

    /** 自绘的下载框：系统 AlertDialog 在沉浸式全屏下白底白字，配色/圆角/宽度全自己定。 */
    private void promptPull() {
        if (handle == 0) return;
        final Dialog dialog = new Dialog(this);
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        GradientDrawable bg = new GradientDrawable();
        bg.setColor(0xFF1C1C20);
        bg.setCornerRadius(dp(14));
        box.setBackground(bg);
        box.setPadding(dp(20), dp(18), dp(20), dp(10));

        TextView title = new TextView(this);
        title.setText("从被控端下载");
        title.setTextColor(0xFFF3F3F6);
        title.setTextSize(18);
        box.addView(title);

        final EditText input = new EditText(this);
        input.setSingleLine(true);
        input.setHint("被控端上的绝对路径");
        input.setHintTextColor(0xFF8B8B94);
        input.setTextColor(0xFFF3F3F6);
        input.setTextSize(15);
        LinearLayout.LayoutParams inputLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        inputLp.topMargin = dp(12);
        box.addView(input, inputLp);

        LinearLayout row = new LinearLayout(this);
        row.setGravity(Gravity.END);
        row.setPadding(0, dp(10), 0, 0);
        TextView cancel = dialogButton("取消", 0xFFB0B0B8);
        cancel.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                dialog.dismiss();
            }
        });
        row.addView(cancel);
        TextView ok = dialogButton("下载", 0xFF6EA8FF);
        ok.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                String path = input.getText().toString().trim();
                if (!path.isEmpty()) {
                    int rc = Native.requestPull(handle, path);
                    Log.i(TAG, "请求下载 " + path + " rc=" + rc);
                    if (rc == 0) {
                        // 文件多大、叫什么要等对端 FileStart 才知道；先记远端路径与占位名，进度由接收器补。
                        String guess = path.substring(path.lastIndexOf('/') + 1);
                        activePull = pendingStore.begin(PendingTransfer.KIND_PULL,
                                recvLocalPath(guess), path, guess, 0L);
                    }
                }
                dialog.dismiss();
            }
        });
        row.addView(ok);
        box.addView(row);

        dialog.setContentView(box);
        Window w = dialog.getWindow();
        if (w != null) {
            w.setBackgroundDrawable(new ColorDrawable(Color.TRANSPARENT));
            w.setLayout((int) (getResources().getDisplayMetrics().widthPixels * 0.62),
                    ViewGroup.LayoutParams.WRAP_CONTENT);
        }
        dialog.show();
        // 只有一个输入框的对话框：直接弹键盘，少一次点击。
        if (w != null) {
            w.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_VISIBLE);
        }
        input.requestFocus();
    }

    /** 会话中调画质：帧率与目标码率走两条控制消息即时生效，不重连、不黑屏。 */
    private void openQualityDialog() {
        if (handle == 0) return;
        final Dialog dialog = new Dialog(this);
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        GradientDrawable bg = new GradientDrawable();
        bg.setColor(0xFF1C1C20);
        bg.setCornerRadius(dp(18));
        box.setBackground(bg);
        box.setPadding(dp(20), dp(20), dp(20), dp(6));

        TextView title = new TextView(this);
        title.setText("会话画质");
        title.setTextColor(0xFFF3F3F6);
        title.setTextSize(17);
        title.setTypeface(android.graphics.Typeface.DEFAULT_BOLD);
        box.addView(title);

        // 副标题直接给当前值：打开面板第一眼就知道「现在是多少」，不用去对照哪个胶囊亮着。
        TextView hint = new TextView(this);
        hint.setText("当前 " + connFps + " fps · " + (connKbps / 1000) + " Mbps；点一下立即生效，不重连");
        hint.setTextColor(0xFF9AA3B2);
        hint.setTextSize(12);
        LinearLayout.LayoutParams hintLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        hintLp.topMargin = dp(6);
        box.addView(hint, hintLp);

        box.addView(qualityRow(dialog, "帧率", new String[]{"30", "60", "90"},
                new int[]{30, 60, 90}, connFps, true));
        box.addView(qualityRow(dialog, "码率", new String[]{"4", "8", "12", "20"},
                new int[]{4000, 8000, 12000, 20000}, connKbps, false));

        // 选项区与「关闭」之间加一条细线：上面是即时生效的选择，下面是退出。
        View divider = new View(this);
        divider.setBackgroundColor(0x1FFFFFFF);
        LinearLayout.LayoutParams divLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, dp(1));
        divLp.topMargin = dp(16);
        box.addView(divider, divLp);

        TextView close = new TextView(this);
        close.setText("关闭");
        close.setTextSize(15);
        close.setTextColor(0xFFC9D2E0);
        close.setGravity(Gravity.CENTER);
        close.setPadding(0, dp(14), 0, dp(14));
        close.setClickable(true);
        close.setFocusable(true);
        close.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                dialog.dismiss();
            }
        });
        box.addView(close);

        dialog.setContentView(box);
        Window w = dialog.getWindow();
        if (w != null) {
            w.setBackgroundDrawable(new ColorDrawable(Color.TRANSPARENT));
            // 0.86 屏宽但最多 420dp：窄屏上不贴边，平板上不会摊成一条过长的按钮排。
            int width = Math.min((int) (getResources().getDisplayMetrics().widthPixels * 0.86), dp(420));
            w.setLayout(width, ViewGroup.LayoutParams.WRAP_CONTENT);
        }
        dialog.show();
    }

    /** 画质对话框里的一组：小标签在上、等分选项按钮在下（竖排，360dp 屏上点按面积才够）。 */
    private LinearLayout qualityRow(final Dialog dialog, String label,
                                    final String[] texts, final int[] values,
                                    int current, final boolean isFps) {
        LinearLayout block = new LinearLayout(this);
        block.setOrientation(LinearLayout.VERTICAL);
        LinearLayout.LayoutParams blockLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        blockLp.topMargin = dp(16);
        block.setLayoutParams(blockLp);

        TextView name = new TextView(this);
        name.setText(label);
        name.setTextColor(0xFF9AA3B2);
        name.setTextSize(12);
        block.addView(name);

        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setWeightSum(texts.length);
        LinearLayout.LayoutParams rowLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        rowLp.topMargin = dp(8);
        block.addView(row, rowLp);

        for (int i = 0; i < texts.length; i++) {
            final int value = values[i];
            TextView chip = qualityChip(texts[i]);
            if (value == current) {
                setQualityChipActive(chip, true);
            }
            chip.setOnClickListener(new View.OnClickListener() {
                @Override
                public void onClick(View v) {
                    if (isFps) {
                        setSessionFps(value);
                    } else {
                        setSessionBitrate(value);
                    }
                    dialog.dismiss();
                }
            });
            LinearLayout.LayoutParams chipLp = new LinearLayout.LayoutParams(
                    0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f);
            if (i > 0) {
                chipLp.leftMargin = dp(8);
            }
            row.addView(chip, chipLp);
        }
        return block;
    }

    /** 画质选项的胶囊：等宽等高、居中，靠选中态区分当前值。 */
    private TextView qualityChip(String text) {
        TextView v = new TextView(this);
        v.setText(text);
        v.setTextSize(14);
        v.setGravity(Gravity.CENTER);
        v.setPadding(0, dp(9), 0, dp(9));
        setQualityChipActive(v, false);
        return v;
    }

    /** 选中态：强调色 20% 填充 + 80% 描边 + 白色粗体；未选中：8% 白底 + 15% 白描边。 */
    private void setQualityChipActive(TextView v, boolean on) {
        if (v == null) return;
        GradientDrawable bg = new GradientDrawable();
        bg.setShape(GradientDrawable.RECTANGLE);
        bg.setCornerRadius(dp(11));
        bg.setColor(on ? 0x336D7CFF : 0x14FFFFFF);
        bg.setStroke(dp(1), on ? 0xCC6D7CFF : 0x26FFFFFF);
        v.setBackground(bg);
        v.setTextColor(on ? 0xFFFFFFFF : 0xD8E6EAF0);
        v.setTypeface(android.graphics.Typeface.DEFAULT, on
                ? android.graphics.Typeface.BOLD : android.graphics.Typeface.NORMAL);
    }

    private TextView dialogButton(String text, int color) {
        TextView b = new TextView(this);
        b.setText(text);
        b.setTextColor(color);
        b.setTextSize(16);
        b.setPadding(dp(16), dp(10), dp(16), dp(10));
        b.setClickable(true);
        b.setFocusable(true);
        return b;
    }

    private int dp(int v) {
        return (int) (v * getResources().getDisplayMetrics().density + 0.5f);
    }

    // ---- 「发送文件」：多选 / 大小确认 / 排队 ----

    /** 选完文件的入口：先看大小（超 200 MB 要确认）再拷进 cache 排队——先拷再问等于让用户白等。 */
    private void sendPickedUris(java.util.List<Uri> uris) {
        if (handle == 0) {
            toast("连接已断开，文件没有发出去");
            return;
        }
        if (uris == null || uris.isEmpty()) {
            return;
        }
        java.util.ArrayList<Uri> picked = new java.util.ArrayList<>(uris);
        if (picked.size() > MAX_SEND_FILES) {
            toast("一次最多发 " + MAX_SEND_FILES + " 个，多选的没有发");
            picked = new java.util.ArrayList<>(picked.subList(0, MAX_SEND_FILES));
        }
        long bigBytes = 0;
        String bigName = "";
        for (Uri u : picked) {
            long sz = queryUriSize(u);
            if (sz > LARGE_FILE_BYTES) {
                bigBytes += sz;
                if (bigName.isEmpty()) bigName = queryUriName(u);
            }
        }
        if (bigBytes > 0) {
            confirmLargeSend(picked, bigName, bigBytes);
            return;
        }
        startSendQueue(picked);
    }

    /** 大文件确认：说清多大、走移动网络时提示流量，再决定发不发。 */
    private void confirmLargeSend(final java.util.ArrayList<Uri> picked, String name,
                                  long bigBytes) {
        StringBuilder sb = new StringBuilder();
        sb.append("「").append(name.isEmpty() ? "选中的文件" : name).append("」");
        if (bigBytes > LARGE_FILE_BYTES && picked.size() > 1) {
            sb.append("等 ").append(picked.size()).append(" 个文件里最大的那份");
        }
        sb.append("超过 200 MB，要传一会儿。");
        if (onMobileNetwork()) {
            sb.append("\n\n当前是移动网络，这次传输会消耗流量。");
        }
        new android.app.AlertDialog.Builder(this)
                .setTitle("要发送大文件吗？")
                .setMessage(sb.toString())
                .setNegativeButton("取消", null)
                .setPositiveButton("发送", new android.content.DialogInterface.OnClickListener() {
                    @Override
                    public void onClick(android.content.DialogInterface d, int which) {
                        startSendQueue(picked);
                    }
                })
                .show();
    }

    /** 当前活动网络是不是移动数据：用来决定要不要提醒流量。 */
    private boolean onMobileNetwork() {
        try {
            android.net.ConnectivityManager cm =
                    (android.net.ConnectivityManager) getSystemService(CONNECTIVITY_SERVICE);
            if (cm == null) return false;
            android.net.Network n = cm.getActiveNetwork();
            if (n == null) return false;
            android.net.NetworkCapabilities caps = cm.getNetworkCapabilities(n);
            if (caps == null) return false;
            if (caps.hasTransport(android.net.NetworkCapabilities.TRANSPORT_WIFI)
                    || caps.hasTransport(android.net.NetworkCapabilities.TRANSPORT_ETHERNET)) {
                return false;
            }
            return caps.hasTransport(android.net.NetworkCapabilities.TRANSPORT_CELLULAR);
        } catch (RuntimeException e) {
            return false;
        }
    }

    /** 后台把选中的 URI 逐个拷进 cache（cache/send/<序号>/<原名>，避免同名覆盖）然后串行发。 */
    private void startSendQueue(java.util.ArrayList<Uri> picked) {
        sendCancel = false;
        sendQueueActive = true;
        final java.util.ArrayList<Uri> list = new java.util.ArrayList<>(picked);
        toast("正在准备 " + list.size() + " 个文件…");
        Thread t = new Thread(new Runnable() {
            @Override
            public void run() {
                final java.util.ArrayList<String[]> items = new java.util.ArrayList<>();
                final java.util.ArrayList<String> unreadable = new java.util.ArrayList<>();
                for (int i = 0; i < list.size(); i++) {
                    if (sendCancel) break;
                    Uri u = list.get(i);
                    try {
                        File f = copySendUriToCache(u, i);
                        items.add(new String[]{f.getAbsolutePath(), ""});
                    } catch (SecurityException se) {
                        Log.w(TAG, "读不到选中的文件 " + u + "：" + se);
                        unreadable.add(queryUriName(u));
                    } catch (Exception e) {
                        Log.w(TAG, "准备文件失败 " + u + "：" + e);
                        unreadable.add(queryUriName(u));
                    }
                }
                final int okSize = items.size();
                ui.post(new Runnable() {
                    @Override
                    public void run() {
                        if (!unreadable.isEmpty()) {
                            String first = unreadable.get(0);
                            toast("有 " + unreadable.size() + " 个文件读不到（"
                                    + (first.isEmpty() ? "权限可能已被撤销" : first + "，权限可能已被撤销")
                                    + "），请重新选择");
                        }
                        if (okSize == 0) {
                            sendQueueActive = false;
                            return;
                        }
                        uploadQueue.clear();
                        uploadQueue.addAll(items);
                        dirTotal = okSize;
                        dirDone = 0;
                        dirBytesTotal = 0;
                        dirBytesDone = 0;
                        for (String[] it : items) {
                            dirBytesTotal += new File(it[0]).length();
                        }
                        Log.i(TAG, "发送队列：待发 " + okSize + " 个文件，共 " + dirBytesTotal + " 字节");
                        Thread th = new Thread(new Runnable() {
                            @Override
                            public void run() {
                                runUploadQueue(okSize);
                            }
                        }, "hrafnspan-send-queue");
                        th.setDaemon(true);
                        uploadThread = th;
                        th.start();
                    }
                });
            }
        }, "hrafnspan-send-prep");
        t.setDaemon(true);
        t.start();
    }

    /** 把一个 URI 拷到 cache/send/<序号>/<原名>；读不到（撤权/文件被删）会抛异常给调用方提示。 */
    private File copySendUriToCache(Uri uri, int index) throws Exception {
        String name = queryUriName(uri);
        if (name.isEmpty()) name = "file-" + (index + 1) + ".bin";
        name = name.replace('/', '_').replace('\\', '_');
        File dir = new File(getCacheDir(), "send/" + index);
        if (!dir.isDirectory() && !dir.mkdirs()) {
            throw new java.io.IOException("建不了 cache 目录：" + dir);
        }
        File dst = new File(dir, name);
        InputStream in = getContentResolver().openInputStream(uri);
        if (in == null) {
            throw new java.io.IOException("打不开输入流：权限可能已被撤销");
        }
        try (FileOutputStream out = new FileOutputStream(dst)) {
            byte[] buf = new byte[64 * 1024];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
            }
        } finally {
            in.close();
        }
        if (dst.length() == 0) {
            // 0 字节多半不是真文件（云盘占位、被撤销的授权），别让它假装传成功。
            throw new java.io.IOException("文件是空的或读不到内容");
        }
        return dst;
    }

    /** 从 SAF 里问文件名；问不到就给空串（调用方自己兜底）。 */
    private String queryUriName(Uri uri) {
        try (Cursor c = getContentResolver().query(uri, null, null, null, null)) {
            if (c != null && c.moveToFirst()) {
                int idx = c.getColumnIndex(OpenableColumns.DISPLAY_NAME);
                if (idx >= 0) {
                    String n = c.getString(idx);
                    if (n != null && !n.isEmpty()) return n;
                }
            }
        } catch (RuntimeException e) {
            Log.w(TAG, "取文件名失败 " + uri + "：" + e);
        }
        String last = uri.getLastPathSegment();
        if (last == null) return "";
        int slash = last.lastIndexOf('/');
        return slash >= 0 ? last.substring(slash + 1) : last;
    }

    /** 从 SAF 里问文件大小；问不到返回 -1（调用方按「不知道」处理，不误判成大文件）。 */
    private long queryUriSize(Uri uri) {
        try (Cursor c = getContentResolver().query(uri, null, null, null, null)) {
            if (c != null && c.moveToFirst()) {
                int idx = c.getColumnIndex(OpenableColumns.SIZE);
                if (idx >= 0 && !c.isNull(idx)) return c.getLong(idx);
            }
        } catch (RuntimeException e) {
            Log.w(TAG, "取文件大小失败 " + uri + "：" + e);
        }
        return -1L;
    }

    /** SAF 给的是 content:// URI，Rust 只认真实路径：拷进 cache 再发（同名覆盖，传完不清）。 */
    private File copyUriToCache(Uri uri) throws Exception {
        String name = "upload.bin";
        Cursor c = getContentResolver().query(uri, null, null, null, null);
        if (c != null) {
            try {
                int idx = c.getColumnIndex(OpenableColumns.DISPLAY_NAME);
                if (idx >= 0 && c.moveToFirst()) {
                    String n = c.getString(idx);
                    if (n != null && !n.isEmpty()) name = n;
                }
            } finally {
                c.close();
            }
        }
        File dst = new File(getCacheDir(), name);
        InputStream in = getContentResolver().openInputStream(uri);
        if (in == null) throw new java.io.IOException("打不开输入流");
        try (FileOutputStream out = new FileOutputStream(dst)) {
            byte[] buf = new byte[64 * 1024];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
            }
        } finally {
            in.close();
        }
        return dst;
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQ_PICK_FILES) {
            // 多选时系统只填 ClipData，data.getData() 往往为 null，所以这段必须排在早退之前。
            if (resultCode != RESULT_OK || data == null) {
                return;
            }
            java.util.ArrayList<Uri> uris = new java.util.ArrayList<>();
            android.content.ClipData clip = data.getClipData();
            if (clip != null) {
                for (int i = 0; i < clip.getItemCount(); i++) {
                    Uri u = clip.getItemAt(i).getUri();
                    if (u != null) uris.add(u);
                }
            } else if (data.getData() != null) {
                uris.add(data.getData());
            }
            sendPickedUris(uris);
            return;
        }
        if (resultCode != RESULT_OK || data == null || data.getData() == null) {
            return;
        }
        if (requestCode == REQ_PICK_TREE) {
            startTreeUpload(data.getData());
            return;
        }
        if (requestCode != REQ_PICK_FILE) {
            return;
        }
        try {
            File f = copyUriToCache(data.getData());
            int rc = Native.sendFile(handle, f.getAbsolutePath(), "");
            Log.i(TAG, "上传 " + f.getName() + " (" + f.length() + "B) rc=" + rc);
            if (rc == 0) {
                noteTransferPending(PendingTransfer.KIND_FILE, f.getAbsolutePath(), "",
                        f.getName(), f.length());
                watchSingleUpload(f.getName());
            }
        } catch (Exception e) {
            Log.w(TAG, "上传失败：" + e);
        }
    }

    /** 打字模式：输入框可见时为 true，此时字母/退格留在本地走 InputText，只发回车/Esc；判据用可见性而非 hasFocus()。 */
    private boolean typingMode;

    /** 回车是否已经发过按下：输入法把回车吞成 editor action 时只到 ACTION_UP，要补发一次按下。 */
    private boolean enterDownSent;

    /** 切换输入法通道：打开时聚焦并弹键盘，关闭时收键盘并让出焦点。 */
    private void setTypingMode(boolean on) {
        android.util.Log.i("Hrafnspan", "打字模式 -> " + on);
        typingMode = on;
        syncAccessibilityKeys();
        keyboardToggle.setText(on ? "⌨ 输入" : "⌨");
        if (on) {
            if (!imeHintShown) {
                imeHintShown = true;
                android.widget.Toast.makeText(this, "键盘输入直接发到对方，手机上不留文字",
                        android.widget.Toast.LENGTH_SHORT).show();
            }
            if (textInput.getParent() == null) {
                rootLayout.addView(textInput, inputParams);
            }
            textInput.setVisibility(android.view.View.VISIBLE);
            textInput.requestFocus();
            InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
            if (imm != null) {
                imm.showSoftInput(textInput, InputMethodManager.SHOW_IMPLICIT);
            }
        } else {
            enterDownSent = false;
            hideIme();
            textInput.clearFocus();
            textInput.resetText();
            // 从视图树摘掉：输入连接随之关闭，第三方输入法不再截获物理按键。
            if (textInput.getParent() != null) {
                rootLayout.removeView(textInput);
            }
            // 摘掉之后把焦点交回根布局，并延迟补收一次输入法（第三方输入法会吞掉这一下的按键）。
            rootLayout.setFocusableInTouchMode(true);
            rootLayout.requestFocus();
            rootLayout.postDelayed(new Runnable() {
                @Override
                public void run() {
                    if (!typingMode) {
                        hideIme();
                        rootLayout.requestFocus();
                    }
                }
            }, 200);
        }
    }

    /** 按键统一在 dispatchKeyEvent 里转发：放到 onKeyDown/onKeyUp 会被输入框消费掉 ACTION_DOWN。 */
    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        if (!remoteKeyContext()) {
            releaseRemoteKeys();
            return super.dispatchKeyEvent(event);
        }
        if (forwardRemoteKey(event)) return true;
        return super.dispatchKeyEvent(event);
    }

    private boolean forwardRemoteKey(KeyEvent event) {
        if (event.getAction() != KeyEvent.ACTION_DOWN && event.getAction() != KeyEvent.ACTION_UP) return false;
        boolean down = event.getAction() == KeyEvent.ACTION_DOWN;
        int keyCode = RemoteKeyMap.resolveKeyCode(event.getKeyCode(), event.getScanCode());
        int scan = windowsScanCode(keyCode, event.getScanCode());
        if (remoteKeys.alreadyForwarded(event.getDeviceId(), keyCode, scan, down,
                event.getEventTime(), event.getRepeatCount())) return true;
        // 打字模式下物理键照常转发，Back 例外：先收键盘，而不是退出会话。
        if (typingMode && keyCode == KeyEvent.KEYCODE_BACK) {
            if (!down) setTypingMode(false);
            return true;
        }
        {
            int vk = mapKey(keyCode);
            if (vk != 0) {
                if (down && event.getRepeatCount() == 0 && stickyMods != 0) {
                    stickyPressed = stickyMods;
                    pressMods(stickyPressed);
                    stickyMods = 0;
                    updateToolLabels();
                }
                boolean enter = keyCode == KeyEvent.KEYCODE_ENTER
                        || keyCode == KeyEvent.KEYCODE_NUMPAD_ENTER;
                if (typingMode && enter && !down && !enterDownSent) {
                    // 输入法吞掉了 ACTION_DOWN，只把抬起送到这里：补一次按下，否则回车等于没按。
                    remoteKeys.forward(event.getDeviceId(), keyCode, scan, vk, isExtended(keyCode),
                            true, event.getEventTime() - 1, 0);
                }
                boolean sent = remoteKeys.forward(event.getDeviceId(), keyCode, scan, vk,
                        isExtended(keyCode), down, event.getEventTime(), event.getRepeatCount());
                if (enter) {
                    enterDownSent = down;
                }
                if (!down && stickyPressed != 0) {
                    releaseMods(stickyPressed);
                    stickyPressed = 0;
                }
                return sent;
            }
        }
        return false;
    }

    /** 收起输入法。清空焦点后系统不一定会自己收，显式要一次更稳。 */
    private void hideIme() {
        InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
        if (imm != null && textInput != null) {
            imm.hideSoftInputFromWindow(textInput.getWindowToken(), 0);
        }
    }

    /** 打字模式下仍要送到远端的键：回车与 Esc；字母/退格/方向键留在本地编辑输入框。 */
    private static boolean isForwardWhileTyping(int keyCode) {
        return keyCode == KeyEvent.KEYCODE_ENTER
                || keyCode == KeyEvent.KEYCODE_NUMPAD_ENTER
                || keyCode == KeyEvent.KEYCODE_ESCAPE;
    }

    /** Android KeyCode -> Windows 虚拟键码，只映射远程桌面有意义的键；返回 0 表示不拦截（返回/音量/电源必须留给系统）。 */
    private static int mapKey(int keyCode) { return RemoteKeyMap.virtualKey(keyCode); }
    private static int windowsScanCode(int keyCode, int raw) { return RemoteKeyMap.scanCode(keyCode, raw); }
    private static boolean isExtended(int keyCode) { return RemoteKeyMap.extended(keyCode); }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {
        surfaceReady = true;
        hintedStreamFps = 0;
        updateSurfaceFrameRate();
        ensureDecoder();
    }

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {
        surfaceReady = false;
        hintedStreamFps = 0;
        stopDecoder();
    }

    private void updateSurfaceFrameRate() {
        if (android.os.Build.VERSION.SDK_INT < 30 || !surfaceReady) return;
        int fps = netStats.appliedFps;
        if (fps <= 0 || fps == hintedStreamFps) return;
        android.view.Surface surface = surfaceView.getHolder().getSurface();
        if (!surface.isValid()) return;
        try {
            surface.setFrameRate(fps, android.view.Surface.FRAME_RATE_COMPATIBILITY_DEFAULT);
            Log.i(TAG, "串流画面刷新率请求 " + fps + " Hz");
        } catch (IllegalArgumentException | IllegalStateException ignored) {
            // A vendor compositor can reject the hint. Existing presentation can continue.
        }
        hintedStreamFps = fps;
    }

    private void updateVideoPointerIcon() {
        surfaceView.setPointerIcon(showRemoteCursor
                ? PointerIcon.getSystemIcon(this, PointerIcon.TYPE_NULL) : null);
    }

    @Override
    public void onDecodedSize(int width, int height) {
        // 只有 INFO_OUTPUT_FORMAT_CHANGED 会走到这里：这是「现在到底在解多大」的唯一权威值，状态行尺寸跟着变。
        onSize(width, height);
        if (width == decodedWidth && height == decodedHeight) return;
        decodedWidth = width;
        decodedHeight = height;
        Log.i(TAG, "解码输出尺寸 " + width + "x" + height);
    }

    @Override
    public void onFrameRendered() {
        if (firstFrameSeen) {
            return;
        }
        firstFrameSeen = true;
        final long now = System.currentTimeMillis();
        Log.i(TAG, "首帧出画，撤连接遮罩（连接耗时 " + (now - linkStartedMs) + " ms）");
        ui.post(new Runnable() {
            @Override
            public void run() {
                SessionUi.INSTANCE.setFirstFrameAtMs(now);
            }
        });
    }

    @Override
    public void onSize(int width, int height) {
        // 这个回调来自解码线程，改布局必须回 UI 线程。
        ui.post(() -> {
            if (videoWidth == width && videoHeight == height) return;
            videoWidth = width;
            videoHeight = height;
            Log.i(TAG, "画面尺寸 " + width + "x" + height);
            applyVideoLayout();
        });
    }

    /** 按画面比例把 Surface 缩放到屏幕内并居中（letterbox），拉伸会让画面变形。 */
    private void applyVideoLayout() {
        if (videoWidth <= 0 || videoHeight <= 0 || rootLayout == null) {
            return;
        }
        // Measure the immersive viewport itself: display metrics may exclude system bar insets.
        int availW = rootLayout.getWidth();
        int availH = rootLayout.getHeight();
        if (availW <= 0 || availH <= 0) return;
        float scale = Math.min((float) availW / videoWidth, (float) availH / videoHeight);
        int targetW = Math.max(1, Math.round(videoWidth * scale));
        int targetH = Math.max(1, Math.round(videoHeight * scale));
        FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) surfaceView.getLayoutParams();
        if (lp.width != targetW || lp.height != targetH) {
            lp.width = targetW;
            lp.height = targetH;
            lp.gravity = Gravity.CENTER;
            surfaceView.setLayoutParams(lp);
            if (remoteCursorView != null) remoteCursorView.invalidate();
            Log.i(TAG, "画面布局 " + targetW + "x" + targetH + "（视频 " + videoWidth + "x" + videoHeight + "）");
        }
    }

    @Override
    public void onError(String message) {
        Log.w(TAG, message);
        final String text = message;
        ui.post(new Runnable() {
            @Override
            public void run() {
                statusView.setText(text);
            }
        });
    }

    /** 返回键：回主界面；必须先停解码线程并 join 再 stop/free 句柄，否则是「用后释放」。 */
    @Override
    public void onBackPressed() {
        if (userClosed) {
            super.onBackPressed();
            return;
        }
        Log.i(TAG, "返回键：结束本次串流回主界面");
        finish();
    }

    /** 离开会话时把输入模式复位成触摸并写回设置：触控板模式残留会让下一次会话触摸失灵。 */
    private void resetInputModeOnExit() {
        if (!touchpadMode) {
            SessionUi.INSTANCE.setTouchpad(false);
            return;
        }
        touchpadMode = false;
        inputMapper.setMode(TouchMapper.Mode.DIRECT);
        prefs.edit().putBoolean("touchpad", false).apply();
        SessionUi.INSTANCE.setTouchpad(false);
        Log.i(TAG, "离开会话：输入模式复位为触摸");
    }

    @Override
    protected void onDestroy() {
        userClosed = true;
        SessionUi.INSTANCE.setPairPrompt(null);
        ui.removeCallbacks(statusTick);
        ui.removeCallbacks(reconnectTask);
        // 目录上传线程靠 handle 归零自然退出（teardownSession 里会置 0），这里只等它让开工位。
        uploadThread = null;
        uploadQueue.clear();
        resetInputModeOnExit();
        // stopDecoder 里 join 过线程，顺序不能反：先停线程，再 free 会话。
        stopDecoder();
        teardownSession();
        stopService(new Intent(this, SessionService.class));
        lifecycleRegistry.handleLifecycleEvent(androidx.lifecycle.Lifecycle.Event.ON_DESTROY);
        super.onDestroy();
    }
}
