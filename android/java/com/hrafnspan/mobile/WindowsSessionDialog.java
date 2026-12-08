package com.hrafnspan.mobile;

import android.app.Activity;
import android.app.Dialog;
import android.content.res.Configuration;
import android.graphics.Color;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.view.Gravity;
import android.view.View;
import android.view.Window;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import org.json.JSONArray;
import org.json.JSONObject;

/** Shows only the catalog from the authenticated machine broker. */
final class WindowsSessionDialog {
    interface Select { int run(long request, String target); }
    private Dialog dialog;
    private String shown = "";

    void update(Activity activity, String raw, Select select, Runnable cancel) {
        if (raw == null || raw.isEmpty()) { dismiss(); return; }
        if (raw.equals(shown)) return;
        final JSONObject prompt;
        final JSONArray rows;
        final long request;
        try {
            prompt = new JSONObject(raw);
            rows = prompt.getJSONArray("sessions");
            request = prompt.getLong("request");
            if (request <= 0 || request > 4294967295L || rows.length() > 64) return;
        } catch (Exception ignored) { dismiss(); return; }
        dismiss();
        shown = raw;
        boolean dark = (activity.getResources().getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES;
        int primary = dark ? Color.rgb(243, 245, 250) : Color.rgb(25, 30, 40);
        int secondary = dark ? Color.rgb(180, 187, 201) : Color.rgb(85, 95, 110);
        Dialog next = new Dialog(activity);
        next.requestWindowFeature(Window.FEATURE_NO_TITLE);
        LinearLayout content = new LinearLayout(activity);
        content.setOrientation(LinearLayout.VERTICAL);
        int padding = dp(activity, 22);
        content.setPadding(padding, padding, padding, padding);
        content.setBackground(background(activity, dark ? Color.rgb(32, 33, 38) : Color.rgb(248, 249, 251), 22));
        TextView title = new TextView(activity);
        title.setText("选择 Windows 会话");
        title.setTextSize(22); title.setTextColor(primary); title.setTypeface(null, Typeface.BOLD);
        title.setPadding(0, 0, 0, dp(activity, 16));
        content.addView(title);
        LinearLayout list = new LinearLayout(activity);
        list.setOrientation(LinearLayout.VERTICAL);
        for (int i = 0; i < rows.length(); i++) {
            JSONObject row = rows.optJSONObject(i);
            if (row == null) continue;
            JSONObject target = row.optJSONObject("target");
            if (target == null) continue;
            boolean available = row.optBoolean("selectable", false);
            String name = row.optString("name", "");
            if (name.equalsIgnoreCase("Console")) name = "控制台";
            String subtitle = name + " · 会话 " + target.optLong("id");
            String reason = reason(row.optString("unavailable", ""));
            LinearLayout item = new LinearLayout(activity);
            item.setOrientation(LinearLayout.HORIZONTAL);
            item.setGravity(Gravity.CENTER_VERTICAL);
            item.setMinimumHeight(dp(activity, 76));
            item.setPadding(dp(activity, 14), dp(activity, 10), dp(activity, 14), dp(activity, 10));
            item.setBackground(background(activity, dark ? Color.rgb(43, 45, 53) : Color.rgb(235, 239, 245), 12));
            LinearLayout text = new LinearLayout(activity);
            text.setOrientation(LinearLayout.VERTICAL);
            TextView username = new TextView(activity);
            username.setText(row.optString("username", "Windows")); username.setTextSize(18);
            username.setTextColor(available ? primary : secondary); username.setSingleLine(true);
            username.setEllipsize(android.text.TextUtils.TruncateAt.END);
            text.addView(username);
            TextView detail = new TextView(activity);
            detail.setText(subtitle); detail.setTextSize(14); detail.setTextColor(secondary);
            detail.setSingleLine(true); detail.setEllipsize(android.text.TextUtils.TruncateAt.END);
            detail.setPadding(0, dp(activity, 5), 0, 0);
            text.addView(detail);
            item.addView(text, new LinearLayout.LayoutParams(0, -2, 1));
            TextView state = new TextView(activity);
            state.setText(available ? "›" : reason);
            state.setTextSize(available ? 28 : 14);
            state.setTextColor(available ? Color.rgb(52, 120, 246) : secondary);
            state.setPadding(dp(activity, 10), 0, 0, 0);
            item.addView(state);
            item.setContentDescription(username.getText() + "，" + subtitle + (available ? "，连接" : "，" + reason));
            item.setEnabled(available); item.setFocusable(available);
            if (available) item.setOnClickListener(view -> {
                if (select.run(request, target.toString()) == 0) dismiss();
            });
            LinearLayout.LayoutParams itemParams = new LinearLayout.LayoutParams(-1, -2);
            itemParams.bottomMargin = dp(activity, 8);
            list.addView(item, itemParams);
        }
        if (rows.length() == 0) {
            TextView empty = new TextView(activity);
            empty.setText("暂无可连接的会话"); empty.setTextSize(16); empty.setTextColor(secondary);
            list.addView(empty);
        }
        ScrollView scroll = new ScrollView(activity);
        scroll.setFillViewport(false); scroll.addView(list);
        int limit = Math.max(dp(activity, 96), activity.getResources().getDisplayMetrics().heightPixels - dp(activity, 210));
        content.addView(scroll, new LinearLayout.LayoutParams(-1, Math.min(dp(activity, Math.max(1, rows.length()) * 84), limit)));
        Button stop = new Button(activity);
        stop.setText("取消连接"); stop.setAllCaps(false); stop.setTextSize(16);
        stop.setOnClickListener(view -> cancel.run());
        LinearLayout.LayoutParams stopParams = new LinearLayout.LayoutParams(-2, dp(activity, 48));
        stopParams.gravity = Gravity.END; stopParams.topMargin = dp(activity, 10);
        content.addView(stop, stopParams);
        next.setContentView(content);
        next.setCanceledOnTouchOutside(false);
        next.setOnCancelListener(ignored -> cancel.run());
        next.show();
        if (next.getWindow() != null) {
            next.getWindow().setBackgroundDrawableResource(android.R.color.transparent);
            next.getWindow().setLayout(Math.min(dp(activity, 440), activity.getResources().getDisplayMetrics().widthPixels - dp(activity, 32)), -2);
        }
        dialog = next;
    }

    void dismiss() { if (dialog != null) { dialog.dismiss(); dialog = null; } shown = ""; }
    private static String reason(String value) {
        switch (value) {
            case "Locked": return "已锁定";
            case "Busy": return "正在使用";
            case "Starting": return "正在准备";
            case "Inactive": return "已断开";
            default: return "暂不可用";
        }
    }
    private static GradientDrawable background(Activity activity, int color, int radius) {
        GradientDrawable result = new GradientDrawable(); result.setColor(color); result.setCornerRadius(dp(activity, radius)); return result;
    }
    private static int dp(Activity activity, int value) { return Math.round(value * activity.getResources().getDisplayMetrics().density); }
}
