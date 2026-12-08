package com.hrafnspan.mobile;

import android.app.Activity;
import android.app.Dialog;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.graphics.Bitmap;
import android.graphics.Color;
import android.graphics.drawable.GradientDrawable;
import android.view.Gravity;
import android.view.Window;
import android.widget.Button;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.TextView;
import com.google.zxing.BarcodeFormat;
import com.google.zxing.EncodeHintType;
import com.google.zxing.qrcode.QRCodeWriter;
import com.google.zxing.qrcode.decoder.ErrorCorrectionLevel;
import java.util.EnumMap;

/** A pending serverless exchange stays in memory and disappears on connect/exit. */
final class OfflineReturnDialog {
    private Dialog dialog;
    private String shown = "";

    void update(Activity activity, String code, Runnable cancel) {
        if (code == null || code.isEmpty()) { dismiss(); return; }
        if (code.equals(shown)) return;
        dismiss();
        shown = code;
        Dialog next = new Dialog(activity);
        next.requestWindowFeature(Window.FEATURE_NO_TITLE);
        LinearLayout content = new LinearLayout(activity);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setGravity(Gravity.CENTER_HORIZONTAL);
        int padding = dp(activity, 24);
        content.setPadding(padding, padding, padding, padding);
        GradientDrawable background = new GradientDrawable();
        background.setColor(Color.rgb(248, 249, 251));
        background.setCornerRadius(dp(activity, 22));
        content.setBackground(background);
        TextView title = new TextView(activity);
        title.setText("扫码回传"); title.setTextSize(22); title.setTextColor(Color.rgb(25, 30, 40));
        content.addView(title);
        TextView message = new TextView(activity);
        message.setText("在被控电脑扫描此码，或复制回传码。");
        message.setTextSize(16); message.setTextColor(Color.rgb(65, 70, 80));
        message.setGravity(Gravity.CENTER); message.setPadding(0, dp(activity, 12), 0, dp(activity, 16));
        content.addView(message);
        ImageView image = new ImageView(activity);
        image.setContentDescription("离线配对回传二维码");
        try {
            EnumMap<EncodeHintType, Object> hints = new EnumMap<>(EncodeHintType.class);
            hints.put(EncodeHintType.ERROR_CORRECTION, ErrorCorrectionLevel.M);
            hints.put(EncodeHintType.MARGIN, 4);
            com.google.zxing.common.BitMatrix matrix = new QRCodeWriter().encode(code, BarcodeFormat.QR_CODE, 720, 720, hints);
            int[] pixels = new int[720 * 720];
            for (int y = 0; y < 720; y++) for (int x = 0; x < 720; x++)
                pixels[y * 720 + x] = matrix.get(x, y) ? Color.BLACK : Color.WHITE;
            image.setImageBitmap(Bitmap.createBitmap(pixels, 720, 720, Bitmap.Config.ARGB_8888));
            int heightDp = Math.round(activity.getResources().getDisplayMetrics().heightPixels /
                    activity.getResources().getDisplayMetrics().density);
            int qrDp = Math.max(128, Math.min(264, heightDp - 270));
            content.addView(image, new LinearLayout.LayoutParams(dp(activity, qrDp), dp(activity, qrDp)));
        } catch (Exception ignored) {
            message.setText("请复制回传码，在被控电脑中粘贴。");
        }
        Button copy = new Button(activity);
        copy.setText("复制回传码"); copy.setAllCaps(false);
        copy.setOnClickListener(view -> {
            ClipboardManager clipboard = activity.getSystemService(ClipboardManager.class);
            if (clipboard != null) {
                clipboard.setPrimaryClip(ClipData.newPlainText("Hrafnspan 回传码", code));
                copy.setText("已复制");
            }
        });
        content.addView(copy);
        Button stop = new Button(activity);
        stop.setText("取消连接"); stop.setAllCaps(false);
        stop.setOnClickListener(view -> cancel.run());
        content.addView(stop);
        next.setContentView(content);
        next.setCanceledOnTouchOutside(false);
        next.setOnCancelListener(ignored -> cancel.run());
        next.show();
        if (next.getWindow() != null) {
            next.getWindow().setBackgroundDrawableResource(android.R.color.transparent);
            int width = Math.min(dp(activity, 390), activity.getResources().getDisplayMetrics().widthPixels - dp(activity, 32));
            next.getWindow().setLayout(width, -2);
        }
        dialog = next;
    }

    void dismiss() {
        if (dialog != null) { dialog.dismiss(); dialog = null; }
        shown = "";
    }

    private static int dp(Activity activity, int value) {
        return Math.round(value * activity.getResources().getDisplayMetrics().density);
    }
}
